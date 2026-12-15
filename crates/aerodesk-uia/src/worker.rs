use crate::native::NativeUia;
use aerodesk_protocol::{ElementRef, UiElementSummary, WindowSummary, MAX_JSONL_LINE_BYTES};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::size_of;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, SyncSender},
    Arc, Mutex, MutexGuard, PoisonError,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::{TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW};
use windows::Win32::UI::HiDpi::*;

pub type Inspection = (WindowSummary, Vec<UiElementSummary>, bool);

const STALE_REF: &str = "stale_ref:请重新观察窗口";
const INTERRUPTED: &str = "控件进程已中断";
static NEXT_PROCESS_REF: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
enum Query {
    Ping,
    Inspect {
        snapshot: String,
        limit: usize,
    },
    Read {
        target: ElementRef,
        require_focus: bool,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Ready,
    Snapshot(Inspection),
    Text(String),
    Rejected(String),
}

fn receive<T: DeserializeOwned>(source: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut data = Vec::new();
    let count = source
        .take(MAX_JSONL_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut data)?;
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_JSONL_LINE_BYTES || data.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "控件消息超长或不完整",
        ));
    }
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn send(target: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut data = serde_json::to_vec(value)?;
    if data.len() >= MAX_JSONL_LINE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    data.push(b'\n');
    target.write_all(&data)?;
    target.flush()
}

pub fn run_worker() -> Result<(), String> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut uia: Option<NativeUia> = None;
    while let Some(query) = receive::<Query>(&mut input).map_err(|err| err.to_string())? {
        let reply = match query {
            Query::Ping => Ok(Reply::Ready),
            Query::Inspect { snapshot, limit } => {
                if uia.is_none() {
                    let mode = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
                    unsafe {
                        if !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), mode)
                            .as_bool()
                        {
                            SetProcessDpiAwarenessContext(mode).map_err(|err| err.to_string())?;
                        }
                    }
                    uia = Some(NativeUia::new()?);
                }
                uia.as_mut()
                    .ok_or("控件服务不可用")?
                    .inspect(&snapshot, limit.clamp(1, 256))
                    .map(Reply::Snapshot)
            }
            Query::Read {
                target,
                require_focus,
            } => match uia.as_mut() {
                Some(native) => native.read(&target, require_focus).map(Reply::Text),
                None => Err(STALE_REF.into()),
            },
        };
        send(&mut output, &reply.unwrap_or_else(Reply::Rejected)).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn job() -> windows::core::Result<OwnedHandle> {
    let handle = unsafe { CreateJobObjectW(None, PCWSTR::null())? };
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )?;
    }
    Ok(owned)
}

type Exchange = (Query, SyncSender<io::Result<Reply>>);

#[derive(Default)]
struct InterruptSlot {
    revision: u64,
    active: Option<OwnedHandle>,
}

#[derive(Clone, Default)]
pub struct WorkerInterrupt {
    slot: Arc<Mutex<InterruptSlot>>,
}

impl WorkerInterrupt {
    pub fn interrupt(&self) -> Result<(), String> {
        let child = {
            let mut slot = self.lock();
            slot.revision = slot.revision.wrapping_add(1);
            slot.active.take()
        };
        if let Some(child) = child {
            let handle = HANDLE(child.as_raw_handle());
            if let Err(error) = unsafe { TerminateProcess(handle, 1) } {
                if unsafe { WaitForSingleObject(handle, 0) } != WAIT_OBJECT_0 {
                    return Err(error.to_string());
                }
            }
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, InterruptSlot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct ProcessRefs {
    prefix: String,
    snapshot: Option<String>,
}

impl ProcessRefs {
    fn new() -> Self {
        let number = NEXT_PROCESS_REF.fetch_add(1, Ordering::Relaxed);
        Self {
            prefix: format!("e{number}-"),
            snapshot: None,
        }
    }

    fn prefix_id(&self, target: &mut ElementRef) {
        target.element_id.insert_str(0, &self.prefix);
    }

    fn resolve(&self, target: &ElementRef) -> Result<ElementRef, String> {
        if self.snapshot.as_deref() != Some(target.snapshot_id.as_str()) {
            return Err(STALE_REF.into());
        }
        let element_id = target
            .element_id
            .strip_prefix(self.prefix.as_str())
            .ok_or(STALE_REF)?;
        Ok(ElementRef {
            snapshot_id: target.snapshot_id.clone(),
            element_id: element_id.into(),
        })
    }
}

struct Process {
    requests: SyncSender<Exchange>,
    child: Child,
    thread: Option<JoinHandle<()>>,
    job: OwnedHandle,
    refs: ProcessRefs,
}

impl Process {
    fn start(command: &mut Command) -> Result<Self, String> {
        let job = job().map_err(|err| err.to_string())?;
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| err.to_string())?;
        let setup = (|| -> Result<_, String> {
            unsafe {
                AssignProcessToJobObject(
                    HANDLE(job.as_raw_handle()),
                    HANDLE(child.as_raw_handle()),
                )
                .map_err(|err| err.to_string())?;
            }
            let mut input = child.stdin.take().ok_or("缺少控件请求管道")?;
            let mut output = BufReader::new(child.stdout.take().ok_or("缺少控件结果管道")?);
            let (requests, incoming) = mpsc::sync_channel::<Exchange>(1);
            let thread = thread::Builder::new()
                .name("uia-ipc".into())
                .spawn(move || {
                    for (query, sink) in incoming {
                        let result = send(&mut input, &query)
                            .and_then(|()| receive(&mut output))
                            .and_then(|reply| {
                                reply.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
                            });
                        let broken = result.is_err();
                        if sink.send(result).is_err() || broken {
                            break;
                        }
                    }
                })
                .map_err(|err| err.to_string())?;
            Ok((requests, thread))
        })();
        match setup {
            Ok((requests, thread)) => Ok(Self {
                requests,
                child,
                thread: Some(thread),
                job,
                refs: ProcessRefs::new(),
            }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn call(
        &mut self,
        query: Query,
        timeout: Duration,
        interrupt: &WorkerInterrupt,
    ) -> Result<Reply, String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        {
            let slot = interrupt.lock();
            if slot.active.is_none() {
                return Err(INTERRUPTED.into());
            }
            self.requests
                .try_send((query, sender))
                .map_err(|_| "控件进程已断开")?;
        }
        receiver
            .recv_timeout(timeout)
            .map_err(|err| format!("控件进程未应答: {err}"))?
            .map_err(|err| format!("控件通信中断: {err}"))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateJobObject(HANDLE(self.job.as_raw_handle()), 1);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let (replacement, _) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.requests, replacement));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
pub struct Worker {
    process: Option<Process>,
    interrupt: WorkerInterrupt,
}

impl Worker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        let handle = self.interrupt.lock().active.take();
        drop(handle);
        self.process.take();
    }

    pub fn interrupt_handle(&self) -> WorkerInterrupt {
        self.interrupt.clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.as_ref().map(|process| process.child.id())
    }

    fn has_live_process(&mut self) -> Result<bool, String> {
        let Some(process) = self.process.as_mut() else {
            return Ok(false);
        };
        let active = self.interrupt.lock().active.is_some();
        if !active {
            self.reset();
            return Ok(false);
        }
        match process.child.try_wait() {
            Ok(None) => Ok(true),
            Ok(Some(_)) => {
                self.reset();
                Ok(false)
            }
            Err(error) => {
                self.reset();
                Err(error.to_string())
            }
        }
    }

    fn ensure_process(&mut self) -> Result<(), String> {
        let revision = self.interrupt.lock().revision;
        if self.has_live_process()? {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        self.start_process(Command::new(exe).arg("uia-worker"), revision)
    }

    fn start_process(&mut self, command: &mut Command, revision: u64) -> Result<(), String> {
        let process = Process::start(command)?;
        let handle = process
            .child
            .as_handle()
            .try_clone_to_owned()
            .map_err(|error| error.to_string())?;
        {
            let mut slot = self.interrupt.lock();
            if slot.revision != revision {
                return Err(INTERRUPTED.into());
            }
            slot.active = Some(handle);
        }
        self.process = Some(process);
        Ok(())
    }

    fn call(&mut self, query: Query, timeout: Duration) -> Result<Reply, String> {
        let reply =
            self.process
                .as_mut()
                .ok_or("控件进程未创建")?
                .call(query, timeout, &self.interrupt);
        if self.interrupt.lock().active.is_none() {
            self.reset();
            return Err(INTERRUPTED.into());
        }
        match reply {
            Err(err) => {
                self.reset();
                Err(err)
            }
            Ok(Reply::Rejected(reason)) => Err(reason),
            Ok(reply) => Ok(reply),
        }
    }

    pub fn ping(&mut self, timeout: Duration) -> Result<(), String> {
        self.ensure_process()?;
        match self.call(Query::Ping, timeout)? {
            Reply::Ready => Ok(()),
            _ => Err("控件进程握手异常".into()),
        }
    }

    pub fn inspect(
        &mut self,
        snapshot: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<Inspection, String> {
        self.ensure_process()?;
        if let Some(process) = self.process.as_mut() {
            process.refs.snapshot = None;
        }
        match self.call(
            Query::Inspect {
                snapshot: snapshot.into(),
                limit,
            },
            timeout,
        )? {
            Reply::Snapshot(mut value) => {
                let refs = &mut self.process.as_mut().ok_or("控件进程未创建")?.refs;
                for element in &mut value.1 {
                    refs.prefix_id(&mut element.element_ref);
                }
                refs.snapshot = Some(snapshot.into());
                Ok(value)
            }
            _ => Err("控件快照响应异常".into()),
        }
    }

    pub fn read(
        &mut self,
        target: &ElementRef,
        require_focus: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        if !self.has_live_process()? {
            return Err(STALE_REF.into());
        }
        let target = self
            .process
            .as_ref()
            .ok_or(STALE_REF)?
            .refs
            .resolve(target)?;
        match self.call(
            Query::Read {
                target,
                require_focus,
            },
            timeout,
        )? {
            Reply::Text(value) => Ok(value),
            _ => Err("控件读回响应异常".into()),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_frame_is_not_an_empty_success() {
        let mut input = &b"\"Ready\""[..];
        assert!(receive::<Reply>(&mut input).is_err());
        let mut output = Vec::new();
        send(&mut output, &Reply::Text("春天\n来了".into())).unwrap();
        assert!(
            matches!(receive(&mut &output[..]),Ok(Some(Reply::Text(text))) if text == "春天\n来了")
        );
    }

    fn blocked_worker() -> Worker {
        let root = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let mut command = Command::new(root.join("System32").join("findstr.exe"));
        command.args(["/X", "aerodesk-no-match"]);
        let mut worker = Worker::new();
        worker.start_process(&mut command, 0).unwrap();
        worker
    }

    #[test]
    fn timeout_reaps_only_our_blocked_child() {
        let mut worker = blocked_worker();
        let started = std::time::Instant::now();
        assert!(worker.ping(Duration::from_millis(120)).is_err());
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(worker.pid(), None);
    }

    #[test]
    fn interrupt_ends_blocked_ipc_before_worker_reset() {
        let worker = blocked_worker();
        let process = worker.process.as_ref().unwrap();
        let child = process.child.as_handle().try_clone_to_owned().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        assert!(process.requests.try_send((Query::Ping, sender)).is_ok());

        let interrupt = worker.interrupt_handle();
        thread::spawn(move || interrupt.interrupt())
            .join()
            .unwrap()
            .unwrap();

        assert_eq!(
            unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 5_000) },
            WAIT_OBJECT_0
        );
        assert!(receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err());
    }

    #[test]
    fn reusing_snapshot_id_does_not_reuse_old_process_refs() {
        let mut previous = ProcessRefs::new();
        previous.snapshot = Some("s1".into());
        let local = ElementRef::parse("@s1:e1").unwrap();
        let mut old = local.clone();
        previous.prefix_id(&mut old);
        assert_eq!(previous.resolve(&old).unwrap(), local);

        let mut replacement = ProcessRefs::new();
        replacement.snapshot = previous.snapshot;
        assert_eq!(replacement.resolve(&old).unwrap_err(), STALE_REF);
        let mut fresh = local.clone();
        replacement.prefix_id(&mut fresh);
        assert_eq!(replacement.resolve(&fresh).unwrap(), local);
    }
}
