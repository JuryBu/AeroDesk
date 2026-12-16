use crate::capsule::Approval;
use crate::capture::{clipboard::ClipboardImage, Capture};
use crate::glow::Glow;
use crate::input::{InputGuard, StopCause, Takeover};
use aerodesk_protocol::{GlowVisualState, ImagePayload};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) struct Control {
    pub epoch: Arc<AtomicU64>,
    pub fault_epoch: Arc<AtomicU64>,
    pub retire: Arc<dyn Fn(u64) + Send + Sync>,
    pub signal: Arc<dyn Fn(u64) + Send + Sync>,
    pub flush: Arc<dyn Fn() + Send + Sync>,
    pub interrupt: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
pub(crate) struct Handoff {
    cause: OnceLock<StopCause>,
    worker: OnceLock<thread::Thread>,
}

impl Handoff {
    fn notify(&self, cause: StopCause) {
        let _ = self.cause.set(cause);
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    pub fn detected(&self) -> bool {
        self.cause.get().is_some_and(|cause| cause.is_takeover())
    }

    pub fn failed(&self) -> bool {
        self.cause.get().is_some_and(|cause| !cause.is_takeover())
    }

    pub fn diagnostic(&self, stage: &str) -> Option<String> {
        let cause = self.cause.get()?;
        let prefix = if cause.is_takeover() {
            "user_control"
        } else {
            "monitor_fault"
        };
        Some(format!("{prefix}:{stage}：{}", cause.description()))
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
    glow: Option<Glow>,
    _guard: InputGuard,
}

fn arm_and_approve<Guard>(
    takeover: Takeover,
    arm: impl FnOnce(Option<u32>) -> Result<Guard, String>,
    approve: impl FnOnce() -> Result<Option<Approval>, String>,
) -> Result<(Guard, bool), String> {
    if takeover.any_input {
        let approval = approve()?;
        let guard = arm(approval.and_then(Approval::stamp))?;
        Ok((guard, approval.is_some_and(Approval::explicit)))
    } else {
        let guard = arm(None)?;
        let approval = approve()?;
        Ok((guard, approval.is_some_and(Approval::explicit)))
    }
}

impl Active {
    pub fn start(
        control: &Control,
        epoch: u64,
        takeover: Takeover,
        state: GlowVisualState,
        approve: impl FnOnce(&AtomicBool) -> Result<Option<Approval>, String>,
    ) -> Result<(Self, bool), String> {
        let cancel = Arc::new(AtomicBool::new(false));
        let handoff = Arc::new(Handoff::default());
        let notice = handoff.clone();
        let signal = control.signal.clone();
        let fault_epoch = control.fault_epoch.clone();
        let notify = move |cause: StopCause| {
            if cause.is_takeover() {
                signal(epoch);
            } else {
                fault_epoch.fetch_max(epoch, Ordering::Release);
            }
            notice.notify(cause);
        };
        let (mut guard, confirmed) = arm_and_approve(
            takeover,
            |stamp| InputGuard::start(cancel.clone(), takeover, stamp, notify),
            || approve(&cancel),
        )
        .map_err(|error| handoff.diagnostic("启动监视").unwrap_or(error))?;
        guard
            .watch_after_approval()
            .map_err(|error| handoff.diagnostic("等待确认").unwrap_or(error))?;
        if let Some(reason) = handoff.diagnostic("启动监视") {
            return Err(reason);
        }
        let ended = Arc::new(AtomicBool::new(false));
        let closed = ended.clone();
        let trace_handoff = std::env::var_os("AERODESK_TRACE_HANDOFF").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let running_since = Instant::now();
        let flush = control.flush.clone();
        let retire = control.retire.clone();
        let pending = handoff.clone();
        let glow = if state != GlowVisualState::Hidden {
            if cancel.load(Ordering::Acquire) || control.epoch.load(Ordering::Acquire) != epoch {
                return Err(handoff
                    .diagnostic("亮边前")
                    .unwrap_or_else(|| "控制已交还".into()));
            }
            let fault_epoch = control.fault_epoch.clone();
            let notice = handoff.clone();
            let interrupted = cancel.clone();
            let light = Glow::start(
                cancel.clone(),
                state == GlowVisualState::ActiveFlowing,
                move || {
                    if !interrupted.swap(true, Ordering::AcqRel) {
                        fault_epoch.fetch_max(epoch, Ordering::Release);
                        notice.notify(StopCause::GlowFault);
                    }
                },
            )
            .map_err(|error| handoff.diagnostic("等待亮边").unwrap_or(error))?;
            Some(light)
        } else {
            None
        };
        let watcher = thread::Builder::new()
            .name("desktop-handoff".into())
            .spawn(move || {
                pending.wait(&closed);
                let elapsed_ms = running_since.elapsed().as_millis();
                if pending.detected() {
                    flush();
                } else if pending.failed() {
                    retire(epoch);
                }
                if trace_handoff {
                    if let Some(cause) = pending.cause.get() {
                        eprintln!("[aerodesk-handoff] epoch={epoch} elapsed_ms={elapsed_ms} source={cause:?}");
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        Ok((
            Self {
                epoch,
                cancel,
                handoff,
                ended,
                watcher: Some(watcher),
                glow,
                _guard: guard,
            },
            confirmed,
        ))
    }

    pub fn panel_fault(&self, control: &Control) -> Arc<dyn Fn() + Send + Sync> {
        let cancel = self.cancel.clone();
        let epoch = self.epoch;
        let notice = self.handoff.clone();
        let fault = control.fault_epoch.clone();
        Arc::new(move || {
            if !cancel.swap(true, Ordering::AcqRel) {
                fault.fetch_max(epoch, Ordering::Release);
                notice.notify(StopCause::GlowFault);
            }
        })
    }

    pub fn hide(&self) {
        if let Some(glow) = self.glow.as_ref() {
            if let Err(error) = glow.hide() {
                eprintln!("无法关闭本次桌面提示：{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_registration_must_succeed_before_the_start_button_is_available() {
        let result = arm_and_approve::<()>(
            Takeover::default(),
            |_| Err("注册冲突".into()),
            || panic!("没有接管键时不能展示开始按钮"),
        );
        assert_eq!(result.unwrap_err(), "注册冲突");
        let armed = AtomicBool::new(false);
        let (_, confirmed) = arm_and_approve(
            Takeover::default(),
            |stamp| {
                assert_eq!(stamp, None);
                armed.store(true, Ordering::Release);
                Ok(())
            },
            || {
                assert!(armed.load(Ordering::Acquire));
                Ok(Some(Approval::ClickReleased))
            },
        )
        .unwrap();
        assert!(confirmed);
        let (stamp, confirmed) =
            arm_and_approve(Takeover::parse("any_input", "").unwrap(), Ok, || {
                Ok(Some(Approval::Quiet(17)))
            })
            .unwrap();
        assert!(confirmed);
        assert_eq!(stamp, Some(17));
    }

    #[test]
    fn stop_reason_survives_teardown_and_does_not_blame_user_for_io_errors() {
        let notice = Handoff::default();
        notice.notify(StopCause::ReadFailure(122));
        notice.notify(StopCause::MouseHook);
        assert!(notice.failed());
        assert!(!notice.detected());
        let reason = notice.diagnostic("启动监视").unwrap();
        assert!(reason.starts_with("monitor_fault:") && reason.contains("122"));
        let takeover = Handoff::default();
        takeover.notify(StopCause::StartupStamp(-5));
        takeover.notify(StopCause::MonitorFault);
        assert!(takeover.detected());
        assert!(!takeover.failed());
        let reason = takeover.diagnostic("启动监视").unwrap();
        assert!(reason.starts_with("user_control:") && reason.contains("-5 ms"));
    }

    #[test]
    fn handoff_survives_notification_before_start_and_wakes_an_idle_worker() {
        for early in [true, false] {
            let notice = Arc::new(Handoff::default());
            if early {
                notice.notify(StopCause::MouseHook);
            }
            let pending = notice.clone();
            let (sent, finished) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                pending.wait(&AtomicBool::new(false));
                sent.send(pending.detected()).unwrap();
            });
            if !early {
                notice.notify(StopCause::MouseHook);
            }
            assert!(finished.recv_timeout(Duration::from_secs(2)).unwrap());
            worker.join().unwrap();
        }
    }

    #[test]
    fn a_monitor_failure_wakes_cleanup_without_reporting_a_human_takeover() {
        let notice = Handoff::default();
        notice.notify(StopCause::MonitorFault);
        notice.wait(&AtomicBool::new(false));
        assert!(notice.failed());
        assert!(!notice.detected());
    }

    #[test]
    fn picture_verification_never_opens_a_worker_for_missing_or_released_epochs() {
        let pictures = Pictures::default();
        let points = [[-12, 34]];
        assert!(pictures
            .matches_original(4, "original", &points)
            .unwrap_err()
            .contains("抓图线程不可用"));
        pictures.forget_before(5);
        assert!(pictures
            .matches_original(4, "original", &points)
            .unwrap_err()
            .contains("本次控制已结束"));
        assert!(pictures.worker.lock().unwrap().is_none());
    }

    #[test]
    fn expired_picture_request_is_rejected_even_in_the_current_epoch() {
        let valid_from = AtomicU64::new(12);
        assert!(capture_interrupted(12, &valid_from, Some(Instant::now())).is_some());
        assert!(capture_interrupted(12, &valid_from, None).is_none());
    }

    #[test]
    fn forget_window_wake_never_blocks_following_request_in_channel() {
        let (sender, receiver) = mpsc::sync_channel::<WorkerMsg>(PICTURE_CHANNEL_CAP);
        let wake_pending = AtomicBool::new(false);
        for _ in 0..8 {
            if !wake_pending.swap(true, Ordering::AcqRel) {
                sender.try_send(WorkerMsg::Wake).expect("first wake fits");
            }
        }
        sender
            .try_send(WorkerMsg::ForgetWindow)
            .expect("explicit FIFO ForgetWindow fits alongside Wake");
        let (answer, _reply) = mpsc::sync_channel(1);
        sender
            .try_send(WorkerMsg::Request(PictureRequest {
                epoch: 7,
                snapshot: "s1".into(),
                query: PictureQuery::Match {
                    points: vec![[1, 1]],
                    deadline: Instant::now() + MATCH_TIMEOUT,
                },
                answer,
            }))
            .expect("coalesced wake and ForgetWindow must never block immediate picture request");
        assert!(matches!(receiver.recv().unwrap(), WorkerMsg::Wake));
        assert!(matches!(receiver.recv().unwrap(), WorkerMsg::ForgetWindow));
        assert!(matches!(receiver.recv().unwrap(), WorkerMsg::Request(_)));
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

const PICTURE_TIMEOUT: Duration = Duration::from_secs(3);
const MATCH_TIMEOUT: Duration = Duration::from_millis(500);
const PICTURE_CHANNEL_CAP: usize = 8;

enum WorkerMsg {
    Request(PictureRequest),
    ForgetWindow,
    Wake,
}

enum PictureQuery {
    Image {
        bounds: [i32; 4],
        crop_id: Option<String>,
        max_edge: Option<u32>,
    },
    Match {
        points: Vec<[i32; 2]>,
        deadline: Instant,
    },
    Clipboard {
        region: Option<[i32; 4]>,
        deadline: Instant,
    },
}

impl PictureQuery {
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Image { .. } => None,
            Self::Match { deadline, .. } | Self::Clipboard { deadline, .. } => Some(*deadline),
        }
    }
}

enum PictureReply {
    Image(ImagePayload),
    Match(bool),
    Clipboard(ClipboardImage),
}

struct PictureRequest {
    epoch: u64,
    snapshot: String,
    query: PictureQuery,
    answer: mpsc::SyncSender<Result<PictureReply, String>>,
}

fn capture_interrupted(
    epoch: u64,
    valid_from: &AtomicU64,
    deadline: Option<Instant>,
) -> Option<&'static str> {
    if epoch < valid_from.load(Ordering::Acquire) {
        Some("本次控制已结束")
    } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Some("画面复核未能按时完成")
    } else {
        None
    }
}

struct CaptureThread {
    commands: Option<mpsc::SyncSender<WorkerMsg>>,
    wake_pending: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureThread {
    fn start(valid_from: Arc<AtomicU64>, remote: Arc<AtomicBool>) -> Result<Self, String> {
        let (commands, receiver) = mpsc::sync_channel::<WorkerMsg>(PICTURE_CHANNEL_CAP);
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wake_worker = wake_pending.clone();
        let worker = thread::Builder::new()
            .name("desktop-image".into())
            .spawn(move || {
                let mut capture = Capture::new();
                let mut last_epoch = None;
                loop {
                    if remote.load(Ordering::Acquire)
                        || last_epoch
                            .is_some_and(|epoch| epoch < valid_from.load(Ordering::Acquire))
                    {
                        capture.reset();
                        last_epoch = None;
                    } else if capture.remaining().is_zero() {
                        capture.release_expired();
                    }
                    match receiver.recv_timeout(capture.remaining()) {
                        Ok(WorkerMsg::Request(request)) => {
                            let deadline = request.query.deadline();
                            let interrupted = || {
                                if remote.load(Ordering::Acquire) {
                                    Some("远控已接手，停止抓图")
                                } else {
                                    capture_interrupted(request.epoch, &valid_from, deadline)
                                }
                            };
                            if let Some(reason) = interrupted() {
                                capture.reset();
                                last_epoch = None;
                                let _ = request.answer.send(Err(reason.into()));
                                continue;
                            }
                            if last_epoch != Some(request.epoch) {
                                capture.reset();
                                last_epoch = Some(request.epoch);
                            }
                            let result = match request.query {
                                PictureQuery::Image {
                                    bounds,
                                    crop_id,
                                    max_edge,
                                } => match crop_id {
                                    Some(image_id) => {
                                        capture.zoom(&request.snapshot, image_id, bounds)
                                    }
                                    None => match max_edge {
                                        Some(edge) => {
                                            capture.grab_with_edge(&request.snapshot, bounds, edge)
                                        }
                                        None => capture.grab(&request.snapshot, bounds),
                                    },
                                }
                                .map(PictureReply::Image),
                                PictureQuery::Match { points, .. } => capture
                                    .matches_original(&request.snapshot, &points)
                                    .map(PictureReply::Match),
                                PictureQuery::Clipboard { region, .. } => capture
                                    .clipboard_image(&request.snapshot, region)
                                    .map(PictureReply::Clipboard),
                            };
                            if let Some(reason) = interrupted() {
                                capture.reset();
                                last_epoch = None;
                                let _ = request.answer.send(Err(reason.into()));
                            } else {
                                let _ = request.answer.send(result);
                            }
                        }
                        Ok(WorkerMsg::ForgetWindow) => {
                            capture.reset();
                            last_epoch = None;
                        }
                        Ok(WorkerMsg::Wake) => {
                            wake_worker.store(false, Ordering::SeqCst);
                            if remote.load(Ordering::Acquire)
                                || last_epoch
                                    .is_some_and(|epoch| epoch < valid_from.load(Ordering::Acquire))
                            {
                                capture.reset();
                                last_epoch = None;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            capture.release_expired();
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        Ok(Self {
            commands: Some(commands),
            wake_pending,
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
    remote: Arc<AtomicBool>,
}

impl Pictures {
    pub fn set_remote_hold(&self, active: bool, epoch: u64) {
        self.remote.store(active, Ordering::Release);
        if active {
            self.forget_before(epoch.saturating_add(1));
        }
    }

    pub fn forget_before(&self, epoch: u64) {
        self.valid_from.fetch_max(epoch, Ordering::AcqRel);
        self.wake();
    }

    pub fn forget_window(&self) {
        if let Ok(worker) = self.worker.lock() {
            if let Some(sender) = worker.as_ref().and_then(|task| task.commands.as_ref()) {
                let _ = sender.try_send(WorkerMsg::ForgetWindow);
            }
        }
    }

    fn wake(&self) {
        if let Ok(worker) = self.worker.lock() {
            if let Some(task) = worker.as_ref() {
                if !task.wake_pending.swap(true, Ordering::SeqCst) {
                    if let Some(sender) = task.commands.as_ref() {
                        if sender.try_send(WorkerMsg::Wake).is_err() {
                            task.wake_pending.store(false, Ordering::SeqCst);
                        }
                    } else {
                        task.wake_pending.store(false, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    pub fn get(
        &self,
        epoch: u64,
        snapshot: &str,
        bounds: [i32; 4],
        crop_id: Option<String>,
        max_edge: Option<u32>,
    ) -> Result<ImagePayload, String> {
        match self.request(
            epoch,
            snapshot,
            PictureQuery::Image {
                bounds,
                crop_id,
                max_edge,
            },
        )? {
            PictureReply::Image(image) => Ok(image),
            _ => Err("抓图线程未返回图像".into()),
        }
    }

    pub fn clipboard_image(
        &self,
        epoch: u64,
        snapshot: &str,
        region: Option<[i32; 4]>,
    ) -> Result<ClipboardImage, String> {
        let query = PictureQuery::Clipboard {
            region,
            deadline: Instant::now() + PICTURE_TIMEOUT,
        };
        match self.request(epoch, snapshot, query)? {
            PictureReply::Clipboard(data) => Ok(data),
            _ => Err("原图不可用，未写入剪贴板".into()),
        }
    }

    pub fn matches_original(
        &self,
        epoch: u64,
        snapshot: &str,
        points: &[[i32; 2]],
    ) -> Result<bool, String> {
        if !matches!(points.len(), 1 | 2) {
            return Err("stale_ref:复核需要一到两个物理点位".into());
        }
        let query = PictureQuery::Match {
            points: points.to_vec(),
            deadline: Instant::now() + MATCH_TIMEOUT,
        };
        match self.request(epoch, snapshot, query) {
            Ok(PictureReply::Match(unchanged)) => Ok(unchanged),
            Ok(_) => Err("stale_ref:抓图线程未返回复核结果".into()),
            Err(reason) if reason.starts_with("stale_ref:") => Err(reason),
            Err(reason) => Err(format!("stale_ref:{reason}")),
        }
    }

    fn request(
        &self,
        epoch: u64,
        snapshot: &str,
        query: PictureQuery,
    ) -> Result<PictureReply, String> {
        let deadline = query.deadline();
        if self.remote.load(Ordering::Acquire) {
            return Err("远控使用中，不启动抓图".into());
        }
        let (answer, reply) = mpsc::sync_channel(1);
        {
            let mut worker = self.worker.lock().map_err(|_| "抓图线程异常")?;
            if let Some(reason) = capture_interrupted(epoch, &self.valid_from, deadline) {
                return Err(reason.into());
            }
            if worker
                .as_ref()
                .and_then(|task| task.worker.as_ref())
                .is_none_or(JoinHandle::is_finished)
            {
                if deadline.is_some() {
                    return Err("抓图线程不可用".into());
                }
                *worker = Some(CaptureThread::start(
                    self.valid_from.clone(),
                    self.remote.clone(),
                )?);
            }
            let channel = worker
                .as_ref()
                .and_then(|task| task.commands.as_ref())
                .ok_or("抓图线程不可用")?;
            channel
                .try_send(WorkerMsg::Request(PictureRequest {
                    epoch,
                    snapshot: snapshot.into(),
                    query,
                    answer,
                }))
                .map_err(|_| "抓图繁忙或已中断")?;
        }
        let wait = deadline.map_or(PICTURE_TIMEOUT, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        let result = reply.recv_timeout(wait).map_err(|_| "抓图未能按时完成")?;
        if self.remote.load(Ordering::Acquire) {
            return Err("远控已接手，已丢弃画面".into());
        }
        if let Some(reason) = capture_interrupted(epoch, &self.valid_from, deadline) {
            return Err(reason.into());
        }
        result
    }
}
