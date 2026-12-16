use crate::daemon_loop::{
    clear_stopped_marker, serve_connection_with_slot, ConnectionSlots, MAX_CONNECTION_THREADS,
};
use aerodesk_protocol::{
    BeforeCondition, DataPaths, ElementRef, Evidence, ExpectCondition, PipeError, UiElementSummary,
    DEFAULT_EMERGENCY_HOTKEY,
};
use aerodesk_state::{
    DaemonConfig, DaemonDispatcher, GlobalMutexHandle, GlobalMutexProvider, MinimalPolicy,
    OperationLedger, SkillStore,
};
use aerodesk_uia::{Inspection, Worker};
use aerodesk_win32::{
    enable_physical_pixels, session_id, Accessibility, DesktopMutex, PipeListener, Takeover,
    VisualOptions, WindowsDesktop,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct SystemLock;
struct SystemGuard(#[allow(dead_code)] DesktopMutex);
impl GlobalMutexHandle for SystemGuard {}

impl GlobalMutexProvider for SystemLock {
    fn try_acquire(&self) -> Result<Box<dyn GlobalMutexHandle>, String> {
        Ok(Box::new(SystemGuard(DesktopMutex::try_acquire()?)))
    }
}

struct Reader(Worker);

impl Accessibility for Reader {
    fn inspect(
        &mut self,
        snapshot: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<Inspection, String> {
        self.0.inspect(snapshot, limit, timeout)
    }
    fn read(
        &mut self,
        target: &ElementRef,
        require_focus: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        self.0.read(target, require_focus, timeout)
    }
    fn control(
        &mut self,
        target: &ElementRef,
        operation: (&str, Option<&str>),
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        timeout: Duration,
        active: &dyn Fn() -> bool,
    ) -> Result<Evidence, String> {
        self.0
            .control(target, operation, before, expect, timeout, active)
    }
    fn probe(
        &mut self,
        point: Option<[i32; 2]>,
        timeout: Duration,
    ) -> Result<UiElementSummary, String> {
        self.0.probe(point, timeout)
    }
    fn reset(&mut self) {
        self.0.reset();
    }
}

fn visuals(glow: &str, panel: &str, confirm: &str) -> Result<(bool, VisualOptions), String> {
    let dynamic = match glow {
        "pink" | "off" => false,
        "flowing" => true,
        _ => return Err("AERODESK_GLOW 可选 pink、flowing 或 off（仍有状态小窗）".into()),
    };
    let (expanded, auto_fold) = match panel {
        "auto" => (true, true),
        "expanded" => (true, false),
        "compact" => (false, false),
        _ => return Err("AERODESK_PANEL 可选 auto、expanded、compact".into()),
    };
    let require_approval = match confirm {
        "ask" => true,
        "preauthorized" => false,
        _ => return Err("AERODESK_START 可选 ask 或 preauthorized".into()),
    };
    Ok((
        dynamic,
        VisualOptions {
            require_approval,
            border_enabled: glow != "off",
            expanded,
            auto_fold,
        },
    ))
}

pub fn daemon(paths: &DataPaths) -> Result<(), String> {
    let takeover = Takeover::parse(
        &std::env::var("AERODESK_TAKEOVER").unwrap_or_else(|_| "hotkey".into()),
        &std::env::var("AERODESK_HOTKEY").unwrap_or_else(|_| DEFAULT_EMERGENCY_HOTKEY.into()),
    )?;
    let (dynamic_glow_enabled, options) = visuals(
        &std::env::var("AERODESK_GLOW").unwrap_or_else(|_| "pink".into()),
        &std::env::var("AERODESK_PANEL").unwrap_or_else(|_| "auto".into()),
        &std::env::var("AERODESK_START").unwrap_or_else(|_| "ask".into()),
    )?;
    let console_stop = match console_stop::Registration::install() {
        Ok(registration) => Some(registration),
        Err(error) => {
            eprintln!("[aerodesk daemon] 控制台停止通知不可用: {error}");
            None
        }
    };
    enable_physical_pixels().map_err(|err| err.to_string())?;
    let listener = PipeListener::bind().map_err(|err| err.to_string())?;
    let session_id = session_id().map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&paths.root).map_err(|err| err.to_string())?;
    let worker = Worker::new();
    let interrupt = worker.interrupt_handle();
    let backend = Arc::new(WindowsDesktop::with_takeover(
        Reader(worker),
        takeover,
        options,
    ));
    let ledger = OperationLedger::load_or_new(&paths.ledger_file);
    if let Some(error) = ledger.load_error() {
        return Err(error.to_string());
    }
    let dispatcher = Arc::new(
        DaemonDispatcher::new(
            DaemonConfig {
                session_id,
                dynamic_glow_enabled,
                glow_enabled: options.border_enabled,
            },
            MinimalPolicy::new(vec![std::process::id()]),
            Arc::new(SystemLock),
            ledger,
            backend.clone(),
        )
        .with_skill_store(SkillStore::open(&paths.skills_file)?)
        .with_preauthorized(!options.require_approval),
    );
    let signal_dispatcher = Arc::downgrade(&dispatcher);
    let flush_dispatcher = Arc::downgrade(&dispatcher);
    let fault_dispatcher = Arc::downgrade(&dispatcher);
    backend.bind_control(
        dispatcher.epoch_handle(),
        dispatcher.monitor_fault_epoch_handle(),
        move |active_epoch| {
            if let Some(dispatcher) = fault_dispatcher.upgrade() {
                dispatcher.on_monitor_fault_if_current(active_epoch);
            }
        },
        move |active_epoch| {
            if let Some(dispatcher) = signal_dispatcher.upgrade() {
                dispatcher.signal_physical_takeover_if_current(active_epoch);
            }
        },
        move || {
            if let Some(dispatcher) = flush_dispatcher.upgrade() {
                dispatcher.flush_physical_takeover();
            }
        },
        move || {
            if let Err(error) = interrupt.interrupt() {
                eprintln!("[aerodesk daemon] 无法中止 UIA worker: {error}");
            }
        },
    )?;
    drop(backend);
    clear_stopped_marker(paths)?;
    dispatcher.start_default_remote_poller();
    serve_loop(
        listener,
        dispatcher,
        Arc::new(AtomicBool::new(false)),
        || {
            console_stop
                .as_ref()
                .is_some_and(console_stop::Registration::requested)
        },
    )
}

#[cfg(test)]
pub(crate) fn serve(
    listener: PipeListener,
    dispatcher: Arc<DaemonDispatcher>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    serve_loop(listener, dispatcher, shutdown, || false)
}

fn serve_loop(
    mut listener: PipeListener,
    dispatcher: Arc<DaemonDispatcher>,
    shutdown: Arc<AtomicBool>,
    console_requested: impl Fn() -> bool,
) -> Result<(), String> {
    let mut workers = Vec::<JoinHandle<()>>::new();
    let slots = Arc::new(ConnectionSlots::default());
    let mut result = Ok(());
    while !shutdown.load(Ordering::Acquire) && !console_requested() {
        workers.retain(|worker| !worker.is_finished());
        let connection = match listener.accept(Duration::from_millis(180)) {
            Ok(Some(connection)) => connection,
            Ok(None) | Err(PipeError::Disconnected(_)) => continue,
            Err(err) => {
                result = Err(err.to_string());
                break;
            }
        };
        if shutdown.load(Ordering::Acquire) || console_requested() {
            break;
        }
        if workers.len() >= MAX_CONNECTION_THREADS {
            continue;
        }
        let Some(slot) = slots.reserve_preface() else {
            continue;
        };
        let dispatch = dispatcher.clone();
        let ending = shutdown.clone();
        let worker = thread::Builder::new()
            .name("desktop-rpc".into())
            .spawn(move || {
                serve_connection_with_slot(
                    Box::new(connection),
                    dispatch,
                    ending,
                    Duration::from_millis(200),
                    Some(slot),
                );
            });
        match worker {
            Ok(handle) => workers.push(handle),
            Err(err) => {
                result = Err(err.to_string());
                break;
            }
        }
    }
    shutdown.store(true, Ordering::Release);
    dispatcher.force_shutdown_cleanup();
    for worker in workers {
        if worker.join().is_err() {
            result = Err("桌面连接线程异常退出".into());
        }
    }
    drop(dispatcher);
    drop(listener);
    result
}

#[cfg(test)]
mod visual_tests {
    use super::*;

    #[test]
    fn local_start_policy_and_independent_display_preferences() {
        let (flowing, options) = visuals("pink", "auto", "ask").unwrap();
        assert!(!flowing && options.expanded && options.auto_fold && options.require_approval);
        let (flowing, options) = visuals("flowing", "compact", "preauthorized").unwrap();
        assert!(flowing && !options.expanded && !options.auto_fold && !options.require_approval);
        assert!(visuals("flowing", "expanded", "ask").unwrap().1.expanded);
        assert!(visuals("rainbow", "auto", "ask").is_err());
        assert!(visuals("pink", "hidden", "ask").is_err());
        assert!(!visuals("off", "auto", "ask").unwrap().1.border_enabled);
        assert!(visuals("pink", "auto", "").is_err());
    }
}

mod console_stop {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    static REQUESTED: AtomicBool = AtomicBool::new(false);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "SetConsoleCtrlHandler"]
        fn set_console_ctrl_handler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    extern "system" fn handle_console_event(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            REQUESTED.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }

    pub(super) struct Registration;

    impl Registration {
        pub(super) fn install() -> io::Result<Self> {
            REQUESTED.store(false, Ordering::Release);
            if unsafe { set_console_ctrl_handler(handle_console_event, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self)
        }

        pub(super) fn requested(&self) -> bool {
            REQUESTED.load(Ordering::Acquire)
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            unsafe { set_console_ctrl_handler(handle_console_event, 0) };
        }
    }
}
