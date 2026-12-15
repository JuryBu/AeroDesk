use crate::identity::{owned, raw, UserAcl};
use aerodesk_protocol::GLOBAL_ACTIVE_MUTEX_NAME;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use windows::core::HSTRING;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject, MUTEX_MODIFY_STATE,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};

fn acquire_handle(name: &HSTRING) -> windows::core::Result<std::os::windows::io::OwnedHandle> {
    let acl = UserAcl::current()?;
    let attributes = acl.attributes();
    let result = unsafe { CreateMutexW(Some(&attributes), false, name) };
    match result {
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            let access = MUTEX_MODIFY_STATE | SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000);
            unsafe { OpenMutexW(access, false, name) }.and_then(owned)
        }
        other => other.and_then(owned),
    }
}

pub struct DesktopMutex {
    release: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl DesktopMutex {
    pub fn try_acquire() -> Result<Self, String> {
        Self::named(GLOBAL_ACTIVE_MUTEX_NAME)
    }

    fn named(name: &str) -> Result<Self, String> {
        let (ready, acquired) = mpsc::sync_channel(1);
        let (release, released) = mpsc::channel();
        let name = HSTRING::from(name);
        let worker = thread::Builder::new()
            .name("desktop-lock".into())
            .spawn(move || {
                let handle = match acquire_handle(&name) {
                    Ok(handle) => handle,
                    Err(error) => {
                        let _ = ready.send(Err(error.to_string()));
                        return;
                    }
                };
                match unsafe { WaitForSingleObject(raw(&handle), 0) } {
                    WAIT_OBJECT_0 | WAIT_ABANDONED => {
                        if ready.send(Ok(())).is_ok() {
                            let _ = released.recv();
                        }
                        unsafe {
                            let _ = ReleaseMutex(raw(&handle));
                        }
                    }
                    WAIT_TIMEOUT => {
                        let _ = ready.send(Err("busy".into()));
                    }
                    _ => {
                        let _ = ready.send(Err("mutex_unavailable".into()));
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        let guard = Self {
            release: Some(release),
            worker: Some(worker),
        };
        acquired.recv().map_err(|err| err.to_string())??;
        Ok(guard)
    }
}

impl Drop for DesktopMutex {
    fn drop(&mut self) {
        self.release.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_process_can_take_over_an_abandoned_test_lock() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        const OWNER: &str = "AERODESK_TEST_MUTEX_PARENT";
        let parent = std::env::var(OWNER)
            .ok()
            .and_then(|id| id.parse::<u32>().ok());
        let name = format!(
            r"Local\AeroDesk.Test.Child.{}",
            parent.unwrap_or_else(std::process::id)
        );
        if parent.is_some() {
            let _held = DesktopMutex::named(&name).unwrap();
            println!("mutex-ready");
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            std::process::exit(0);
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "desktop_lock::tests::another_process_can_take_over_an_abandoned_test_lock",
                "--nocapture",
            ])
            .env(OWNER, std::process::id().to_string())
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("mutex-ready") {
            assert!(output.read_line(&mut line).unwrap() > 0);
        }
        let _handle = acquire_handle(&HSTRING::from(&name)).unwrap();
        let busy = DesktopMutex::named(&name).is_err();
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(busy);
        let _next = DesktopMutex::named(&name).unwrap();
    }

    #[test]
    fn exclusive_even_when_invoked_twice_from_one_thread() {
        let name = format!(r"Local\AeroDesk.Test.{}", std::process::id());
        let held = DesktopMutex::named(&name).unwrap();
        assert_eq!(DesktopMutex::named(&name).err().as_deref(), Some("busy"));
        thread::spawn(move || drop(held)).join().unwrap();
        drop(DesktopMutex::named(&name).unwrap());
    }
}
