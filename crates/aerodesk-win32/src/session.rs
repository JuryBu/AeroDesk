use crate::capture::Capture;
use crate::glow::Glow;
use crate::input::InputGuard;
use aerodesk_protocol::{GlowVisualState, ImagePayload};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(crate) struct Control {
    pub epoch: Arc<AtomicU64>,
    pub signal: Arc<dyn Fn(u64) + Send + Sync>,
    pub flush: Arc<dyn Fn() + Send + Sync>,
    pub interrupt: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
pub(crate) struct Handoff {
    detected: AtomicBool,
    fault: AtomicBool,
    worker: OnceLock<thread::Thread>,
}

impl Handoff {
    fn notify(&self, user: bool) {
        if user {
            self.detected.store(true, Ordering::Release);
        } else {
            self.fault.store(true, Ordering::Release);
        }
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    pub fn detected(&self) -> bool {
        self.detected.load(Ordering::Acquire)
    }

    pub fn failed(&self) -> bool {
        self.fault.load(Ordering::Acquire)
    }

    fn wait(&self, closed: &AtomicBool) {
        let _ = self.worker.set(thread::current());
        while !closed.load(Ordering::Acquire) && !self.detected() && !self.failed() {
            thread::park();
        }
    }
}

pub(crate) struct Active {
    pub epoch: u64,
    pub cancel: Arc<AtomicBool>,
    pub handoff: Arc<Handoff>,
    ended: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
    glow: Option<Arc<Glow>>,
    _guard: InputGuard,
}

impl Active {
    pub fn start(
        control: &Control,
        epoch: u64,
        hotkey: &str,
        state: GlowVisualState,
    ) -> Result<Self, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        let handoff = Arc::new(Handoff::default());
        let notice = handoff.clone();
        let signal = control.signal.clone();
        let guard = InputGuard::start(cancel.clone(), hotkey, move |user| {
            if user {
                signal(epoch);
            }
            notice.notify(user);
        })
        .map_err(|error| {
            if handoff.detected() {
                "user_control:启动时已交还控制".into()
            } else {
                error
            }
        })?;
        let ended = Arc::new(AtomicBool::new(false));
        let closed = ended.clone();
        let flush = control.flush.clone();
        let pending = handoff.clone();
        let glow = if state != GlowVisualState::Hidden {
            let light = Glow::start()?;
            if !cancel.load(Ordering::Acquire) && control.epoch.load(Ordering::Acquire) == epoch {
                light.set(state)?;
            }
            Some(Arc::new(light))
        } else {
            None
        };
        let light = glow.as_ref().map(Arc::downgrade);
        let watcher = thread::Builder::new()
            .name("desktop-handoff".into())
            .spawn(move || {
                pending.wait(&closed);
                if pending.detected() {
                    flush();
                } else if pending.failed() {
                    if let Some(light) = light.and_then(|weak| weak.upgrade()) {
                        let _ = light.set(GlowVisualState::Hidden);
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        Ok(Self {
            epoch,
            cancel,
            handoff,
            ended,
            watcher: Some(watcher),
            glow,
            _guard: guard,
        })
    }

    pub fn hide(&self) {
        if let Some(glow) = self.glow.as_ref() {
            if let Err(error) = glow.set(GlowVisualState::Hidden) {
                eprintln!("无法关闭本次桌面提示：{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_survives_notification_before_start_and_wakes_an_idle_worker() {
        for early in [true, false] {
            let notice = Arc::new(Handoff::default());
            if early {
                notice.notify(true);
            }
            let pending = notice.clone();
            let (sent, finished) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                pending.wait(&AtomicBool::new(false));
                sent.send(pending.detected()).unwrap();
            });
            if !early {
                notice.notify(true);
            }
            assert!(finished.recv_timeout(Duration::from_secs(2)).unwrap());
            worker.join().unwrap();
        }
    }

    #[test]
    fn a_monitor_failure_wakes_cleanup_without_reporting_a_human_takeover() {
        let notice = Handoff::default();
        notice.notify(false);
        notice.wait(&AtomicBool::new(false));
        assert!(notice.failed());
        assert!(!notice.detected());
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        self.hide();
        if let Some(watcher) = self.watcher.take() {
            watcher.thread().unpark();
        }
    }
}

struct Grab {
    epoch: u64,
    snapshot: String,
    bounds: [i32; 4],
    answer: mpsc::SyncSender<Result<ImagePayload, String>>,
}

struct CaptureThread {
    commands: Option<mpsc::SyncSender<Option<Grab>>>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureThread {
    fn start(valid_from: Arc<AtomicU64>) -> Result<Self, String> {
        let (commands, receiver) = mpsc::sync_channel::<Option<Grab>>(1);
        let worker = thread::Builder::new()
            .name("desktop-image".into())
            .spawn(move || {
                let mut capture = Capture::new();
                let mut last_epoch = None;
                loop {
                    match receiver.recv_timeout(Duration::from_secs(30)) {
                        Ok(Some(grab)) => {
                            if grab.epoch < valid_from.load(Ordering::Acquire) {
                                capture.reset();
                                last_epoch = None;
                                let _ = grab.answer.send(Err("已交还桌面，取消抓图".into()));
                                continue;
                            }
                            if last_epoch != Some(grab.epoch) {
                                capture.reset();
                                last_epoch = Some(grab.epoch);
                            }
                            let result = capture.grab(&grab.snapshot, grab.bounds);
                            if grab.epoch < valid_from.load(Ordering::Acquire) {
                                capture.reset();
                                last_epoch = None;
                                let _ = grab.answer.send(Err("已交还桌面，丢弃旧图".into()));
                            } else {
                                let _ = grab.answer.send(result);
                            }
                        }
                        Ok(None) | Err(mpsc::RecvTimeoutError::Timeout) => {
                            capture.reset();
                            last_epoch = None;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
        })
    }
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
pub(crate) struct Pictures {
    worker: Mutex<Option<CaptureThread>>,
    valid_from: Arc<AtomicU64>,
}

impl Pictures {
    pub fn forget_before(&self, epoch: u64) {
        self.valid_from.fetch_max(epoch, Ordering::AcqRel);
        if let Ok(worker) = self.worker.lock() {
            if let Some(sender) = worker.as_ref().and_then(|task| task.commands.as_ref()) {
                let _ = sender.try_send(None);
            }
        }
    }

    pub fn get(
        &self,
        epoch: u64,
        snapshot: &str,
        bounds: [i32; 4],
    ) -> Result<ImagePayload, String> {
        let (answer, reply) = mpsc::sync_channel(1);
        {
            let mut worker = self.worker.lock().map_err(|_| "抓图线程异常")?;
            if epoch < self.valid_from.load(Ordering::Acquire) {
                return Err("本次控制已结束".into());
            }
            if worker
                .as_ref()
                .and_then(|task| task.worker.as_ref())
                .is_none_or(JoinHandle::is_finished)
            {
                *worker = Some(CaptureThread::start(self.valid_from.clone())?);
            }
            let channel = worker
                .as_ref()
                .and_then(|task| task.commands.as_ref())
                .ok_or("抓图线程不可用")?;
            channel
                .try_send(Some(Grab {
                    epoch,
                    snapshot: snapshot.into(),
                    bounds,
                    answer,
                }))
                .map_err(|_| "抓图繁忙或已中断")?;
        }
        reply
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "抓图未能按时完成")?
    }
}
