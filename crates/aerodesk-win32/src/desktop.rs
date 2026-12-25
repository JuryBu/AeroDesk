mod actions;
mod intent;
mod observation;
mod views;

use crate::capsule::{OverlayHost, VisualOptions, DECLINED};
use crate::input;
use crate::session::{Active, Control, Handoff, Pictures};
use crate::target::Target;
use aerodesk_protocol::{
    BeforeCondition, DesktopBackend, DetailLevel, DisconnectSignal, ElementRef, ErrorCode,
    Evidence, ExpectCondition, GlowVisualState, LaunchAppRequest, LaunchAppResult, NextHint,
    ObserveRequest, ObserveResult, ObserveView, OperationTarget, ResolvedActStep as Step,
    ResolvedTarget, StepExecutionOutcome as ResultStep, StepTargetInfo,
    TypeTextExecutionOutcome as Outcome, UiElementSummary, VisualBannerUpdate, WindowSummary,
    WindowsRequest, WindowsResult, ZoomRequest, ZoomResult, PHASE1B_FULL_CAPABILITIES,
};
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub trait Accessibility: Send {
    fn inspect(
        &mut self,
        snapshot: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<(WindowSummary, Vec<UiElementSummary>, bool), String>;
    fn read(
        &mut self,
        target: &ElementRef,
        require_focus: bool,
        timeout: Duration,
    ) -> Result<String, String>;
    fn control(
        &mut self,
        target: &ElementRef,
        operation: (&str, Option<&str>),
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        timeout: Duration,
        active: &dyn Fn() -> bool,
    ) -> Result<Evidence, String>;
    fn probe(
        &mut self,
        point: Option<[i32; 2]>,
        timeout: Duration,
    ) -> Result<UiElementSummary, String>;
    fn reset(&mut self);
}

struct Snapshot {
    epoch: u64,
    id: String,
    target: Target,
    elements: Vec<UiElementSummary>,
    image_at: Option<Instant>,
}

struct Work<Reader> {
    reader: Reader,
    snapshot: Option<Snapshot>,
    /// Tracks the last window identity that populated `pictures` so cross-window eviction
    /// never depends on `work.snapshot` surviving an intervening failed observe.
    last_picture_window: Option<(u64, String, u32, u64)>,
    inspected: Option<intent::Inspection>,
    cooling_down: HashMap<u32, Instant>,
}

pub struct WindowsDesktop<Reader> {
    control: OnceLock<Control>,
    overlay: OverlayHost,
    work: Mutex<Work<Reader>>,
    active: Mutex<Option<Active>>,
    light: AtomicU8,
    takeover: Result<input::Takeover, String>,
    snapshots: AtomicU64,
    pictures: Pictures,
}

fn crop(bounds: [i32; 4], region: Option<[i32; 4]>) -> Option<[i32; 4]> {
    let [left, top, width, height] = region.unwrap_or([0, 0, bounds[2], bounds[3]]);
    if left < 0
        || top < 0
        || width <= 0
        || height <= 0
        || left.checked_add(width)? > bounds[2]
        || top.checked_add(height)? > bounds[3]
    {
        return None;
    }
    Some([
        bounds[0].checked_add(left)?,
        bounds[1].checked_add(top)?,
        width,
        height,
    ])
}

fn approval_error(reason: String) -> String {
    if reason == DECLINED
        || reason.starts_with("approval_unavailable:")
        || reason.starts_with("session_ended:")
    {
        reason
    } else {
        format!("approval_unavailable:{reason}")
    }
}

fn activation_code(reason: &str) -> ErrorCode {
    if reason == DECLINED {
        ErrorCode::UserDeclined
    } else if reason.starts_with("approval_unavailable:") {
        ErrorCode::ApprovalUnavailable
    } else if reason.starts_with("user_control:") {
        ErrorCode::UserControl
    } else if reason.starts_with("busy:") {
        ErrorCode::Busy
    } else if reason.starts_with("session_ended:") {
        ErrorCode::StaleRef
    } else {
        ErrorCode::InternalError
    }
}

fn stopped_read(handoff: &Handoff, stage: &str) -> (ErrorCode, String) {
    match handoff.diagnostic(stage) {
        Some(reason) => (activation_code(&reason), reason),
        None => (ErrorCode::StaleRef, format!("{stage}期间控制已改变，请查当前状态")),
    }
}

fn failed_start_retires_session(reason: &str) -> bool {
    matches!(activation_code(reason), ErrorCode::InternalError)
}

fn clipboard_code(reason: &str) -> ErrorCode {
    if reason.starts_with("stale_ref:") {
        ErrorCode::StaleRef
    } else if reason.starts_with("busy:") {
        ErrorCode::Busy
    } else {
        ErrorCode::InternalError
    }
}

fn observation_next(code: ErrorCode) -> Option<NextHint> {
    Some(match code {
        ErrorCode::UserDeclined => return None,
        ErrorCode::HardForbidden => NextHint::HandoffToUser,
        ErrorCode::UserControl => NextHint::ObserveAfterResume,
        ErrorCode::InvalidParams => NextHint::FixRequest,
        _ => NextHint::Reobserve,
    })
}

fn failure(epoch: u64, code: ErrorCode, note: impl Into<String>) -> ObserveResult {
    let note = note.into();
    let next = observation_next(code);
    ObserveResult {
        ok: false,
        page_url: None,
        copied_to_clipboard: false,
        skill_hints: Vec::new(),
        snapshot_id: None,
        control_epoch: Some(epoch),
        window: None,
        elements: Vec::new(),
        image: None,
        truncated: false,
        code: Some(code),
        message: Some(note),
        next,
        owner: None,
    }
}

fn text_read_failure(reason: String) -> Outcome {
    if reason.starts_with("hard_forbidden:") {
        Outcome::HardForbidden { reason }
    } else if reason.starts_with("stale_ref:") {
        Outcome::StaleRef { reason }
    } else if reason.starts_with("unsupported:") || reason.starts_with("text_limit:") {
        Outcome::Unsupported { reason }
    } else if reason.starts_with("invalid_params:") {
        Outcome::InvalidParams { reason }
    } else if reason.starts_with("precondition_failed:") {
        Outcome::PreconditionFailed { actual_preview: reason }
    } else if reason.starts_with("busy:") || reason.starts_with("unknown:") {
        Outcome::Busy {
            reason: format!("输入前未能完成只读核验，未开始输入：{}", reason.trim_start_matches("unknown:")),
        }
    } else {
        Outcome::FailedNoEffect { reason }
    }
}

fn validate_write(
    initial: &str,
    text: &str,
    before: Option<&BeforeCondition>,
    expect: Option<&ExpectCondition>,
) -> Result<String, Outcome> {
    if text.is_empty()
        || text
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        return Err(Outcome::InvalidParams {
            reason: "当前只支持不含控制符的单行文字".into(),
        });
    }
    if before.is_some_and(|condition| {
        condition
            .value_equals
            .as_deref()
            .is_some_and(|expected| expected != initial)
            || condition
                .value_contains
                .as_deref()
                .is_some_and(|part| !initial.contains(part))
    }) {
        return Err(Outcome::PreconditionFailed {
            actual_preview: "编辑框内容已改变".into(),
        });
    }
    let desired = expect.and_then(|value| value.value_equals.as_deref());
    let expected = match desired {
        Some(value) if value == initial => {
            return Err(Outcome::PreconditionFailed {
                actual_preview: "原内容已经满足预期，不重复输入".into(),
            })
        }
        Some(value) if !value.contains(text) => {
            return Err(Outcome::InvalidParams {
                reason: "预期全文不包含要输入的文字".into(),
            })
        }
        Some(value) => value.to_string(),
        None if initial.is_empty() => text.to_string(),
        None => {
            return Err(Outcome::InvalidParams {
                reason: "已有文字，未输入。请用 expect.value_equals 指定输入后的预期全文".into(),
            })
        }
    };
    if expect
        .and_then(|condition| condition.value_contains.as_deref())
        .is_some_and(|part| !expected.contains(part))
    {
        return Err(Outcome::InvalidParams {
            reason: "预期的内容与核对全文不一致".into(),
        });
    }
    Ok(expected)
}

impl<Reader: Accessibility> WindowsDesktop<Reader> {
    pub fn new(reader: Reader, hotkey: String) -> Self {
        Self::with_visuals(reader, hotkey, VisualOptions::default())
    }

    pub fn with_visuals(reader: Reader, hotkey: String, options: VisualOptions) -> Self {
        Self::configured(reader, input::Takeover::parse("hotkey", &hotkey), options)
    }

    pub fn with_takeover(
        reader: Reader,
        takeover: input::Takeover,
        options: VisualOptions,
    ) -> Self {
        Self::configured(reader, Ok(takeover), options)
    }

    fn configured(
        reader: Reader,
        takeover: Result<input::Takeover, String>,
        options: VisualOptions,
    ) -> Self {
        Self {
            control: OnceLock::new(),
            overlay: OverlayHost::new(options)
                .with_takeover(takeover.as_ref().copied().unwrap_or_default()),
            work: Mutex::new(Work {
                reader,
                snapshot: None,
                last_picture_window: None,
                inspected: None,
                cooling_down: HashMap::new(),
            }),
            active: Mutex::new(None),
            light: AtomicU8::new(0),
            takeover,
            snapshots: AtomicU64::new(RandomState::new().hash_one(std::process::id())),
            pictures: Pictures::default(),
        }
    }

    pub fn bind_control(
        &self,
        epoch: Arc<AtomicU64>,
        fault_epoch: Arc<AtomicU64>,
        retire: impl Fn(u64) + Send + Sync + 'static,
        signal: impl Fn(u64) + Send + Sync + 'static,
        flush: impl Fn() + Send + Sync + 'static,
        interrupt: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        let signal = self.overlay.takeover_signal(epoch.clone(), signal);
        self.control
            .set(Control {
                epoch,
                fault_epoch,
                retire: Arc::new(retire),
                signal,
                flush: Arc::new(flush),
                interrupt: Arc::new(interrupt),
            })
            .map_err(|_| "桌面控制已经绑定".into())
    }

    fn current(&self, epoch: u64) -> bool {
        self.overlay.allowed(epoch)
            && self
                .control
                .get()
                .is_some_and(|control| control.epoch.load(Ordering::Acquire) == epoch)
    }

    fn activate(&self, epoch: u64) -> Result<(Arc<AtomicBool>, Arc<Handoff>), String> {
        let takeover = self.takeover.clone()?;
        let control = self.control.get().ok_or("桌面控制未连接")?;
        let _opening = self.overlay.reserve()?;
        if !self.current(epoch) {
            return Err("session_ended:控制已交还".into());
        }
        {
            let mut active = self.active.lock().map_err(|_| "接管监视不可用")?;
            if let Some(session) = active.as_ref().filter(|session| session.epoch == epoch) {
                if let Some(reason) = session.handoff.diagnostic("当前控制已结束") {
                    return Err(reason);
                }
                if session.cancel.load(Ordering::Acquire) || !self.current(epoch) {
                return Err("session_ended:控制已交还".into());
                }
                return Ok((session.cancel.clone(), session.handoff.clone()));
            }
            active.take();
        }
        let approve = |cancel: &AtomicBool| {
            self.overlay
                .approve(epoch, || {
                    self.current(epoch) && !cancel.load(Ordering::Acquire)
                })
                .map_err(approval_error)
        };
        let state = match self.light.load(Ordering::Acquire) {
            1 => GlowVisualState::ActiveMonochrome,
            2 => GlowVisualState::ActiveFlowing,
            _ if !self.overlay.border_enabled() => GlowVisualState::Hidden,
            _ => {
                (control.retire)(epoch);
                return Err("屏幕提示未启用，本次不接管".into());
            }
        };
        let (session, confirmed) = match Active::start(control, epoch, takeover, state, approve) {
            Ok(session) => session,
            Err(reason) => {
                if failed_start_retires_session(&reason) {
                    (control.retire)(epoch);
                }
                return Err(reason);
            }
        };
        if let Err(reason) = self
            .overlay
            .present(epoch, session.panel_fault(control), || {
                self.current(epoch) && !session.cancel.load(Ordering::Acquire)
            })
        {
            if let Some(diagnostic) = session.handoff.diagnostic("显示控制小窗") {
                return Err(diagnostic);
            }
            (control.retire)(epoch);
            return Err(approval_error(reason));
        }
        let mut active = self.active.lock().map_err(|_| "接管监视不可用")?;
        if let Some(reason) = session.handoff.diagnostic("进入操作状态") {
            return Err(reason);
        }
        if !self.current(epoch) || session.cancel.load(Ordering::Acquire) {
            return Err("session_ended:控制已交还".into());
        }
        let signals = (session.cancel.clone(), session.handoff.clone());
        *active = Some(session);
        self.overlay.confirm_started(epoch, confirmed);
        Ok(signals)
    }
}

impl<Reader: Accessibility> DesktopBackend for WindowsDesktop<Reader> {
    fn ocr_available(&self) -> bool {
        false
    }

    fn capabilities(&self) -> Vec<String> {
        PHASE1B_FULL_CAPABILITIES
            .iter()
            .filter(|name| **name != "observe_root")
            .map(|name| name.to_string())
            .collect()
    }

    fn list_windows(&self, request: &WindowsRequest, epoch: u64) -> WindowsResult {
        self.windows(request, epoch)
    }

    fn zoom(&self, request: &ZoomRequest, epoch: u64) -> ZoomResult {
        self.zoom_original(request, epoch)
    }

    fn launch_app(
        &self,
        request: &LaunchAppRequest,
        epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> LaunchAppResult {
        self.launch_app_for_caller(request, epoch, disconnect, "")
    }

    fn launch_app_for_caller(
        &self,
        request: &LaunchAppRequest,
        epoch: u64,
        disconnect: &DisconnectSignal,
        caller_host: &str,
    ) -> LaunchAppResult {
        if let Err(reason) = input::yield_before_action() {
            return LaunchAppResult {
                ok: false,
                phase: aerodesk_protocol::ActionPhase::Failed,
                effect: aerodesk_protocol::ActionEffect::None,
                code: Some(activation_code(&reason)),
                message: Some(format!("{reason}。未启动或切换窗口")),
                post_observe: None,
                next: Some(NextHint::Reobserve),
                control_epoch: Some(epoch),
                window: None,
                reused: false,
                skill_hints: Vec::new(),
                owner: None,
            };
        }
        self.launch_verified(request, epoch, disconnect, caller_host)
    }

    fn inspect_step_target(&self, step: &Step) -> Option<StepTargetInfo> {
        match self.inspect_action(step) {
            aerodesk_protocol::TargetInspection::Target(info) => Some(info),
            _ => None,
        }
    }

    fn inspect_step_checked(&self, step: &Step) -> aerodesk_protocol::TargetInspection {
        let live = self.active.try_lock().is_ok_and(|guard| {
            guard.as_ref().is_some_and(|session| {
                self.current(session.epoch) && !session.cancel.load(Ordering::Acquire)
            })
        });
        if !live {
            return aerodesk_protocol::TargetInspection::Unavailable {
                code: ErrorCode::StaleRef,
                next: NextHint::Reobserve,
                reason: "当前没有已开始的控制会话，请先观察或列窗".into(),
            };
        }
        self.inspect_action(step)
    }

    fn execute_step(&self, step: &Step, epoch: u64, disconnect: &DisconnectSignal) -> ResultStep {
        if let Err(reason) = input::yield_before_action() {
            return actions::reject_activation(reason);
        }
        self.perform(step, epoch, disconnect)
    }

    fn observe(&self, request: &ObserveRequest, epoch: u64) -> ObserveResult {
        let stale = |message: &str| failure(epoch, ErrorCode::StaleRef, message);
        if request.max_edge.is_some_and(|edge| !(320..=2560).contains(&edge)) {
            return failure(epoch, ErrorCode::InvalidParams, "max_edge 须在 320 到 2560 之间");
        }
        if request.ocr {
            return failure(epoch, ErrorCode::InvalidParams, "当前没有文字识别能力");
        }
        if request.root.is_some() {
            return failure(epoch, ErrorCode::InvalidParams, "暂不支持指定子树");
        }
        if request.copy_to_clipboard && !observation::includes_image(request) {
            return failure(
                epoch,
                ErrorCode::InvalidParams,
                "复制图片需要 image、both 或局部范围",
            );
        }
        let (cancel, handoff) = match self.activate(epoch) {
            Ok(signals) => signals,
            Err(error) => return failure(epoch, activation_code(&error), error),
        };
        let Ok(mut work) = self.work.try_lock() else {
            return failure(epoch, ErrorCode::Busy, "另一项桌面操作正在执行");
        };
        let target = match Target::resolve_observe_target(request.window_id.as_deref()) {
            Ok(target) => target,
            Err(error) => {
                work.snapshot = None;
                work.inspected = None;
                work.last_picture_window = None;
                self.pictures.forget_window();
                return if error.starts_with("hard_forbidden:") {
                    failure(epoch, ErrorCode::HardForbidden, error)
                } else {
                    stale(&error)
                };
            }
        };
        if request
            .window_id
            .as_ref()
            .is_some_and(|name| name != &target.window.window_id)
        {
            return stale("指定的窗口不在前台");
        }
        let Some(bounds) = crop(target.window.bounds, request.region) else {
            return failure(epoch, ErrorCode::InvalidParams, "裁切范围超出当前窗口");
        };
        work.snapshot = None;
        work.inspected = None;
        let current_win_key = (
            epoch,
            target.window.window_id.clone(),
            target.window.pid,
            target.window.hwnd,
        );
        if work
            .last_picture_window
            .as_ref()
            .is_some_and(|last| last != &current_win_key)
        {
            work.last_picture_window = None;
            self.pictures.forget_window();
        }
        let stopped = || cancel.load(Ordering::Acquire) || !self.current(epoch);
        let interrupted = || {
            let (code, reason) = stopped_read(&handoff, "观察窗口");
            failure(epoch, code, reason)
        };
        if stopped() {
            return interrupted();
        }
        if !target.current(false) {
            return stale("窗口已改变");
        }
        let snapshot = format!("s{}", self.snapshots.fetch_add(1, Ordering::Relaxed));
        let plan = observation::Plan::new(request, target.is_non_activating_tool());
        let mut note = plan.image_only_reason.map(str::to_owned);
        let (elements, truncated) = if let Some(limit) = plan.element_limit {
            let pid = target.window.pid;
            let now = Instant::now();
            work.cooling_down.retain(|_, until| *until > now);
            let inspection = if work.cooling_down.contains_key(&pid) {
                Err("刚才这个窗口的控件读取超时".into())
            } else {
                let budget = Duration::from_millis(1400);
                let attempt = work.reader.inspect(&snapshot, limit, budget);
                if attempt.is_err() && now.elapsed() >= budget && !stopped() {
                    work.cooling_down
                        .insert(pid, Instant::now() + Duration::from_secs(5));
                }
                attempt
            };
            match inspection {
                Ok((window, elements, truncated))
                    if window.hwnd == target.window.hwnd && window.pid == target.window.pid =>
                {
                    (elements, truncated)
                }
                Ok(_) => return stale("控件和前台窗口不一致"),
                Err(error) if error.starts_with("hard_forbidden:") => {
                    return failure(epoch, ErrorCode::HardForbidden, error)
                }
                Err(error) if error.starts_with("stale_ref:") => return stale(&error),
                Err(_) => {
                    note = Some("控件读取不可用，仅返回图片".to_string());
                    (Vec::new(), true)
                }
            }
        } else {
            (Vec::new(), false)
        };
        if stopped() {
            return interrupted();
        }
        if !target.current(false) {
            return stale("窗口已改变");
        }
        let sparse = elements.len() <= 2 && !elements.iter().any(|item| item.editable);
        let image = if plan.force_image || sparse {
            match self.pictures.get(epoch, &snapshot, bounds, None, plan.max_edge) {
                Ok(picture) => Some(picture),
                Err(error) if elements.is_empty() || request.copy_to_clipboard => {
                    return failure(epoch, ErrorCode::InternalError, error)
                }
                Err(error) => {
                    note = Some(format!("未能抓图，仅返回控件：{error}"));
                    None
                }
            }
        } else {
            None
        };
        if stopped() {
            return interrupted();
        }
        let needs_focus = elements.iter().any(|item| item.editable && item.focused);
        if !target.current(needs_focus) {
            return stale("获取结果时前台或输入焦点已改变");
        }
        if request.copy_to_clipboard {
            let active =
                || !stopped() && self.overlay.connected(epoch) && target.current(needs_focus);
            if let Err(reason) = self.copy_snapshot(epoch, &snapshot, None, active) {
                return failure(epoch, clipboard_code(&reason), reason);
            }
        }
        let window = target.window.clone();
        if image.is_some() {
            work.last_picture_window = Some(current_win_key);
        } else {
            self.pictures.forget_before(epoch);
        }
        work.snapshot = Some(Snapshot {
            epoch,
            target,
            id: snapshot.clone(),
            elements: elements.clone(),
            image_at: image.as_ref().map(|_| Instant::now()),
        });
        ObserveResult {
            ok: true,
            page_url: None,
            copied_to_clipboard: request.copy_to_clipboard,
            skill_hints: Vec::new(),
            snapshot_id: Some(snapshot),
            control_epoch: Some(epoch),
            window: Some(window),
            elements,
            image,
            truncated,
            code: None,
            message: note,
            next: None,
            owner: None,
        }
    }

    fn inspect_target_context(
        &self,
        target: &OperationTarget,
    ) -> Option<aerodesk_protocol::TargetContext> {
        let OperationTarget::Element { element_ref } = target else {
            return None;
        };
        let work = self.work.try_lock().ok()?;
        let snapshot = work.snapshot.as_ref()?;
        if snapshot.id != element_ref.snapshot_id || !self.current(snapshot.epoch) {
            return None;
        }
        let window = &snapshot.target.window;
        Some(aerodesk_protocol::TargetContext {
            process_name: Some(window.app.clone()),
            pid: Some(window.pid),
            ..Default::default()
        })
    }

    fn check_hard_forbidden(&self, target: &OperationTarget) -> Option<String> {
        self.inspect_target_context(target)?;
        Target::foreground()
            .err()
            .filter(|reason| reason.starts_with("hard_forbidden:"))
    }

    fn execute_type_text(
        &self,
        reference: &ElementRef,
        text: &str,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> Outcome {
        let stale = || Outcome::StaleRef {
            reason: "需要重新观察已聚焦的编辑框".into(),
        };
        let mut work = match self.work.try_lock() {
            Ok(work) => work,
            Err(_) => return Outcome::Busy { reason: "已有操作在执行，未开始输入".into() },
        };
        if !work
            .inspected
            .take()
            .is_some_and(|check| check.permits_text(reference))
        {
            return stale();
        }
        let Work {
            reader,
            snapshot,
            cooling_down,
            ..
        } = &mut *work;
        let Some(known) = snapshot.as_mut() else {
            return stale();
        };
        if known.epoch != epoch
            || known.id != reference.snapshot_id
            || !known
                .elements
                .iter()
                .any(|item| item.editable && item.focused && &item.element_ref == reference)
        {
            return stale();
        }
        let (cancel, handoff) = match self.active.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|state| state.epoch == epoch)
                .map(|state| (state.cancel.clone(), state.handoff.clone()))
        }) {
            Some(signals) => signals,
            None => return stale(),
        };
        let interrupted = || interrupted_input(&handoff, disconnect.is_triggered());
        let current =
            || self.current(epoch) && !disconnect.is_triggered() && !cancel.load(Ordering::Acquire);
        let before_input = || Outcome::UserTakeover {
            verified_prefix_chars: Some(0),
        };
        if handoff.detected() {
            return before_input();
        }
        if !current() || !known.target.current(true) {
            return before_text_failure(&handoff, stale());
        }
        let window_id = &known.target.window.window_id;
        if before
            .and_then(|condition| condition.window_focused.as_ref())
            .is_some_and(|name| name != window_id)
        {
            return Outcome::PreconditionFailed {
                actual_preview: "当前不是指定的前台窗口".into(),
            };
        }
        if expect
            .and_then(|condition| condition.window_focused.as_ref())
            .is_some_and(|name| name != window_id)
        {
            return Outcome::InvalidParams {
                reason: "文字输入期间必须保持同一个前台窗口，未开始输入".into(),
            };
        }
        if before
            .and_then(|condition| condition.element_selected)
            .is_some()
        {
            if let Err(reason) = reader.control(
                reference,
                ("check", None),
                before,
                None,
                Duration::from_millis(650),
                &current,
            ) {
                if handoff.detected() {
                    return before_input();
                }
                return before_text_failure(&handoff, text_read_failure(reason));
            }
        }
        let read_started = Instant::now();
        let read_budget = Duration::from_millis(650);
        let read = reader.read(reference, true, read_budget);
        if read.is_err() && read_started.elapsed() >= read_budget && current() {
            cooling_down.insert(
                known.target.window.pid,
                Instant::now() + Duration::from_secs(5),
            );
        }
        if handoff.detected() {
            return before_input();
        }
        let initial = match read {
            Ok(initial) => initial,
            Err(reason) => return before_text_failure(&handoff, text_read_failure(reason)),
        };
        let expected = match validate_write(&initial, text, before, expect) {
            Ok(expected) => expected,
            Err(outcome) => return outcome,
        };
        if !current() || !known.target.current(true) {
            return before_text_failure(&handoff, stale());
        }
        let completed = type_with_feedback(
            &initial,
            text,
            &expected,
            || current() && known.target.current(true),
            |unit| input::type_text(&cancel, unit, || known.target.current(true), current),
            |remaining| {
                let started = Instant::now();
                let value = reader.read(reference, true, remaining);
                if value.is_err() && started.elapsed() >= remaining && current() {
                    cooling_down.insert(
                        known.target.window.pid,
                        Instant::now() + Duration::from_secs(5),
                    );
                }
                value
            },
        );
        if completed == TypingFeedback::Busy {
            return Outcome::Busy {
                reason: "手动输入中或监视尚未恢复，未开始输入文字，请重新观察目标".into(),
            };
        }
        if completed == TypingFeedback::InvalidExpectation {
            return Outcome::InvalidParams {
                reason: "预期全文不能由本次插入得到，未输入。请核对 expect.value_equals".into(),
            };
        }
        if let TypingFeedback::Different(prefix) = completed {
            if current() && known.target.current(true) && !handoff.detected() {
                return Outcome::EditableMismatch {
                    evidence: Evidence {
                        check: Some("value_equals".into()),
                        matched: Some(false),
                        verified_prefix_chars: Some(prefix),
                        ..Evidence::default()
                    },
                    reason: "原输入框读回了不同内容，已停止后续按键。先核对自动补全或页面改写，不要重复输入".into(),
                };
            }
            return interrupted();
        }
        let mut verified = completed == TypingFeedback::Complete && current() && known.target.current(true);
        if verified
            && expect
                .and_then(|condition| condition.element_selected)
                .is_some()
        {
            verified = reader
                .control(
                    reference,
                    ("check", None),
                    None,
                    expect,
                    Duration::from_millis(650),
                    &current,
                )
                .is_ok_and(|evidence| evidence.matched == Some(true));
        }
        if verified && current() && known.target.current(true) {
            Outcome::Confirmed {
                matched_text_len: expected.chars().count(),
            }
        } else {
            interrupted()
        }
    }

    fn update_visual_banner(&self, update: VisualBannerUpdate) {
        if self.current(update.epoch) {
            self.overlay.update(update);
        }
    }

    fn mark_visual_release(&self, epoch: u64) {
        self.overlay.mark_release(epoch);
    }

    fn rebind_epoch(&self, old: u64, new: u64) -> bool {
        let Some(control) = self.control.get() else {
            return false;
        };
        self.overlay.try_rebind(old, new, || {
            let Ok(mut active) = self.active.try_lock() else {
                return false;
            };
            let Some(session) = active.as_mut() else {
                return false;
            };
            let Ok(mut work) = self.work.try_lock() else {
                return false;
            };
            if session.epoch != old || !self.current(new) || !self.pictures.try_forget_before(new) {
                return false;
            }
            if !session.rebind(control, old, new) {
                return false;
            }
            work.snapshot = None;
            work.inspected = None;
            work.last_picture_window = None;
            true
        })
    }

    fn set_remote_control_hold(&self, active: bool, _reason: Option<&str>) {
        self.overlay.set_hold(active);
        if let Some(control) = self.control.get() {
            let epoch = control.epoch.load(Ordering::Acquire);
            self.pictures.set_remote_hold(active, epoch);
            if active {
                if let Ok(current) = self.active.try_lock() {
                    if let Some(session) = current.as_ref() {
                        session.cancel.store(true, Ordering::Release);
                        session.hide();
                    }
                }
                self.overlay.finish_before(epoch.saturating_add(1), true);
            }
        }
    }

    fn emergency_stop_and_release_keys(&self, new_epoch: u64) {
        self.pictures.forget_before(new_epoch);
        let mut interrupted = true;
        if let Ok(mut active) = self.active.lock() {
            if active.as_ref().is_some_and(|state| state.epoch < new_epoch) {
                if let Some(session) = active.as_ref() {
                    interrupted = session.cancel.swap(true, Ordering::AcqRel)
                        || session.handoff.detected()
                        || session.handoff.failed();
                    session.hide();
                }
                if let Some(control) = self.control.get() {
                    (control.interrupt)();
                }
                active.take();
            }
        }
        self.overlay.finish_before(new_epoch, interrupted);
        if let Ok(mut work) = self.work.try_lock() {
            if work
                .snapshot
                .as_ref()
                .is_none_or(|item| item.epoch < new_epoch)
            {
                work.snapshot = None;
                work.inspected = None;
                work.reader.reset();
            }
        }
    }

    fn set_glow_state(&self, state: GlowVisualState) {
        match state {
            GlowVisualState::ActiveMonochrome => self.light.store(1, Ordering::Release),
            GlowVisualState::ActiveFlowing => self.light.store(2, Ordering::Release),
            GlowVisualState::Hidden => self.overlay.clear_light_if_idle(|| {
                self.light.store(0, Ordering::Release);
            }),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TypingFeedback {
    Complete,
    Busy,
    InvalidExpectation,
    Different(usize),
    Unknown,
}

fn type_with_feedback(
    initial: &str,
    text: &str,
    expected: &str,
    mut active: impl FnMut() -> bool,
    mut send: impl FnMut(&str) -> Result<(), String>,
    mut read: impl FnMut(Duration) -> Result<String, String>,
) -> TypingFeedback {
    let mut previous = initial.to_owned();
    let mut insertions: Vec<usize> = expected
        .char_indices()
        .map(|(start, _)| start)
        .filter(|start| {
            expected[*start..].starts_with(text)
                && initial.starts_with(&expected[..*start])
                && initial[*start..].ends_with(&expected[*start + text.len()..])
        })
        .collect();
    if text.is_empty() || insertions.is_empty() {
        return TypingFeedback::InvalidExpectation;
    }
    for (offset, scalar) in text.char_indices() {
        let end = offset + scalar.len_utf8();
        if !active() {
            return TypingFeedback::Unknown;
        }
        if let Err(reason) = send(&text[offset..end]) {
            return if offset == 0 && reason.starts_with("busy:") {
                TypingFeedback::Busy
            } else {
                TypingFeedback::Unknown
            };
        }
        let started = Instant::now();
        let budget = Duration::from_millis(850);
        loop {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() || !active() {
                return TypingFeedback::Unknown;
            }
            let Ok(actual) = read(remaining) else {
                return TypingFeedback::Unknown;
            };
            if !active() || started.elapsed() >= budget {
                return TypingFeedback::Unknown;
            }
            if actual != previous {
                insertions.retain(|start| {
                    actual.strip_prefix(&expected[..*start + end])
                        == Some(&expected[*start + text.len()..])
                });
                if insertions.is_empty() {
                    return TypingFeedback::Different(text[..offset].chars().count());
                }
                previous = actual;
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    if previous == expected {
        TypingFeedback::Complete
    } else {
        TypingFeedback::Unknown
    }
}

fn before_text_failure(handoff: &Handoff, other: Outcome) -> Outcome {
    if let Some(reason) = handoff.fault_description("输入文字前") {
        return Outcome::FailedNoEffect { reason };
    }
    other
}

fn interrupted_input(handoff: &Handoff, disconnected: bool) -> Outcome {
    if let Some(reason) = handoff.fault_description("输入文字时") {
        return Outcome::UnknownInFlight {
            reason: format!("{reason}。写入内容未核实，请查原操作号，不要重打"),
        };
    }
    interrupted_write(handoff.detected(), disconnected)
}

fn interrupted_write(handed_off: bool, disconnected: bool) -> Outcome {
    if handed_off && !disconnected {
        Outcome::UserTakeover {
            verified_prefix_chars: None,
        }
    } else {
        Outcome::UnknownInFlight {
            reason: "已停发，写入内容未核实，请查原操作号".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_input_monitor_distinguishes_before_typing_from_a_possible_write() {
        let handoff = Handoff::faulted();
        let stale = Outcome::StaleRef { reason: "目标已变".into() };
        assert!(matches!(before_text_failure(&handoff, stale),
            Outcome::FailedNoEffect { reason } if reason.starts_with("monitor_fault:")));
        assert!(matches!(interrupted_input(&handoff, false),
            Outcome::UnknownInFlight { reason } if reason.starts_with("monitor_fault:")));
    }

    #[test]
    fn a_read_before_typing_does_not_imply_a_key_was_sent() {
        for reason in ["text_limit:内容超长", "unsupported:不支持全文"] {
            let result = ResultStep::from_type_text(text_read_failure(reason.into()), true);
            assert!(matches!(result, ResultStep::Unsupported { .. }));
        }
        assert!(matches!(text_read_failure("unknown:读取超时".into()), Outcome::Busy { .. }));
        assert!(matches!(text_read_failure("hard_forbidden:禁止读取".into()), Outcome::HardForbidden { .. }));
        assert!(matches!(text_read_failure("stale_ref:已换窗口".into()), Outcome::StaleRef { .. }));
    }

    #[test]
    fn startup_rejections_are_not_evidence_of_an_operator_takeover() {
        for (reason, expected, next) in [
            (DECLINED, ErrorCode::UserDeclined, None),
            ("approval_unavailable:遮挡", ErrorCode::ApprovalUnavailable, Some(NextHint::Reobserve)),
            ("session_ended:连接中断", ErrorCode::StaleRef, Some(NextHint::Reobserve)),
            ("monitor_fault:停止", ErrorCode::InternalError, Some(NextHint::Reobserve)),
            ("user_control:急停", ErrorCode::UserControl, Some(NextHint::ObserveAfterResume)),
            ("busy:已有请求", ErrorCode::Busy, Some(NextHint::Reobserve)),
        ] {
            let result = failure(9, activation_code(reason), reason);
            assert_eq!((result.code, result.next), (Some(expected), next));
            assert!(!result.ok && result.image.is_none() && result.window.is_none());
        }
        assert_eq!(approval_error(DECLINED.into()), DECLINED);
        assert_eq!(activation_code(&approval_error("显示失败".into())), ErrorCode::ApprovalUnavailable);
        for reason in [DECLINED, "approval_unavailable:超时", "session_ended:等待时断线", "busy:正忙"] {
            assert!(!failed_start_retires_session(reason));
        }
        assert!(failed_start_retires_session("monitor_fault:监视中断"));
        assert!(failed_start_retires_session("键鼠监视启动失败"));
        assert_eq!(stopped_read(&Handoff::default(), "查询").0, ErrorCode::StaleRef);
        assert_eq!(clipboard_code("busy:剪贴板被占用"), ErrorCode::Busy);
        assert_eq!(clipboard_code("格式未发布，可能已改变"), ErrorCode::InternalError);
    }

    #[test]
    fn invalid_text_expectations_and_transient_yield_do_not_simulate_inflight_writes() {
        for text in ["新", "新\n"] {
            assert!(matches!(
                validate_write("原文", text, None, None),
                Err(Outcome::InvalidParams { .. })
            ));
        }
        let invalid = type_with_feedback(
            "草稿", "新", "额外的新", || true, |_| panic!("must not type"), |_| panic!("must not read"),
        );
        assert_eq!(invalid, TypingFeedback::InvalidExpectation);
        for busy_on in [1, 2] {
            let mut calls = 0;
            let result = type_with_feedback(
                "", "新字", "新字", || true,
                |_| {
                    calls += 1;
                    if calls == busy_on { Err("busy:暂停输入".into()) } else { Ok(()) }
                },
                |_| Ok("新".into()),
            );
            assert_eq!(calls, busy_on);
            assert_eq!(result, if busy_on == 1 { TypingFeedback::Busy } else { TypingFeedback::Unknown });
        }
    }

    #[test]
    fn a_slow_editor_can_never_have_two_unconfirmed_characters() {
        use std::cell::Cell;
        let pending = Cell::new(false);
        let mut sent = Vec::new();
        let mut reads = ["", "", "春", "春", "春天", "春天🌸"].into_iter();
        let completed = type_with_feedback(
            "",
            "春天🌸",
            "春天🌸",
            || true,
            |piece| {
                assert!(!pending.replace(true));
                sent.push(piece.to_owned());
                Ok(())
            },
            |_| {
                let value = reads.next().unwrap();
                if matches!(value, "春" | "春天" | "春天🌸") {
                    pending.set(false);
                }
                Ok(value.into())
            },
        );
        assert_eq!(completed, TypingFeedback::Complete);
        assert_eq!(sent, ["春", "天", "🌸"]);
    }

    #[test]
    fn interruption_before_ack_never_queues_the_tail() {
        use std::cell::Cell;
        let active = Cell::new(true);
        let mut writes = String::new();
        let completed = type_with_feedback(
            "",
            "春天来了",
            "春天来了",
            || active.get(),
            |piece| {
                writes.push_str(piece);
                Ok(())
            },
            |_| {
                active.set(false);
                Ok("春".into())
            },
        );
        assert_eq!(completed, TypingFeedback::Unknown);
        assert_eq!(writes, "春");
    }

    #[test]
    fn feedback_checks_selection_replacements_and_unrelated_edits() {
        for (first, success) in [("前春后", true), ("前错后", false)] {
            let mut reads = [first, "前春天后"].into_iter();
            let mut sent = 0;
            let completed = type_with_feedback(
                "前冬后",
                "春天",
                "前春天后",
                || true,
                |_| {
                    sent += 1;
                    Ok(())
                },
                |_| Ok(reads.next().unwrap().into()),
            );
            assert_eq!(completed, if success { TypingFeedback::Complete } else { TypingFeedback::Different(0) });
            assert_eq!(sent, if success { 2 } else { 1 });
        }
    }

    #[test]
    fn autocomplete_stops_the_tail_and_does_not_confuse_transport_loss_with_a_difference() {
        for (reply, expected) in [
            (Ok("https://other.invalid".into()), TypingFeedback::Different(0)),
            (Err("stale_ref:页面已换".into()), TypingFeedback::Unknown),
        ] {
            let mut sent = String::new();
            let result = type_with_feedback("", "https://example.org", "https://example.org",
                || true, |part| { sent.push_str(part); Ok(()) }, |_| reply.clone());
            assert_eq!(sent, "h");
            assert_eq!(result, expected);
        }
        let mut reads = ["春", "春風"].into_iter();
        assert_eq!(type_with_feedback("", "春天", "春天", || true, |_| Ok(()),
            |_| Ok(reads.next().unwrap().to_owned())), TypingFeedback::Different(1));
    }

    #[test]
    fn takeover_during_readback_is_distinct_from_losing_the_reply() {
        assert!(matches!(
            interrupted_write(true, false),
            Outcome::UserTakeover {
                verified_prefix_chars: None
            }
        ));
        for handoff in [true, false] {
            assert!(matches!(
                interrupted_write(handoff, true),
                Outcome::UnknownInFlight { .. }
            ));
        }
    }

    #[test]
    fn precondition_and_already_matching_editor_prevent_new_input() {
        let empty = BeforeCondition {
            value_equals: Some(String::new()),
            ..Default::default()
        };
        let expected = ExpectCondition {
            value_equals: Some("春天来了".into()),
            ..Default::default()
        };
        assert_eq!(
            validate_write("", "春天来了", Some(&empty), Some(&expected)).unwrap(),
            "春天来了"
        );
        assert!(validate_write("春天", "春天来了", Some(&empty), Some(&expected)).is_err());
        assert!(validate_write("春天来了", "春天来了", None, Some(&expected)).is_err());
        assert!(validate_write("", "春天来了\r", None, None).is_err());
    }

    #[test]
    fn exact_paragraph_and_spaces_are_not_empty_drafts() {
        for initial in ["\n", "\r\n", " ", " \r\n", "原草稿\n"] {
            let empty = BeforeCondition {
                value_equals: Some(String::new()),
                ..Default::default()
            };
            assert!(validate_write(initial, "春", Some(&empty), None).is_err());
            let before = BeforeCondition {
                value_equals: Some(initial.into()),
                ..Default::default()
            };
            let expected = format!("春天{initial}");
            let expect = ExpectCondition {
                value_equals: Some(expected.clone()),
                ..Default::default()
            };
            assert_eq!(
                validate_write(initial, "春天", Some(&before), Some(&expect)).unwrap(),
                expected
            );
            let mut reads = [format!("春{initial}"), expected.clone()].into_iter();
            let mut entered = String::new();
            assert_eq!(type_with_feedback(
                initial,
                "春天",
                &expected,
                || true,
                |unit| {
                    entered.push_str(unit);
                    Ok(())
                },
                |_| reads.next().ok_or_else(|| "多余读取".to_owned())
            ), TypingFeedback::Complete);
            assert_eq!(entered, "春天");
        }
    }

    #[test]
    fn crop_coordinates_are_local_checked_and_preserve_negative_monitor_offsets() {
        let bounds = [-150, 60, 500, 320];
        assert_eq!(
            crop(bounds, Some([30, 10, 80, 32])),
            Some([-120, 70, 80, 32])
        );
        assert_eq!(crop(bounds, Some([1, 0, i32::MAX, 1])), None);
        assert_eq!(crop(bounds, Some([-1, 0, 12, 33])), None);
    }
}
