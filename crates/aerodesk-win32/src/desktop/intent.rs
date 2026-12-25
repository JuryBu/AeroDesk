use super::*;
use crate::target;
use aerodesk_protocol::TargetInspection;
use aerodesk_protocol::{
    normalize_hotkey_chord, CriticalActionIntent, CriticalActionKind as Kind, MouseButton,
    TargetContext,
};

mod conversation;

#[cfg(test)]
mod tests;

const POINT_DRIFT: &str = "probe-drift";
const POINT_DRIFT_REASON: &str = "stale_ref:复核时目标控件已换代，请重新观察目标窗口";
pub(super) const PROBE_BUDGET: Duration = Duration::from_millis(450);

#[derive(PartialEq, Eq)]
pub(super) struct Inspection {
    source: String,
    action: &'static str,
    target: Option<ResolvedTarget>,
    identity: Option<(String, String, [i32; 4])>,
    pub(super) pointed: Option<UiElementSummary>,
    pub(super) info: StepTargetInfo,
}

impl Inspection {
    pub(super) fn has_control(&self) -> bool {
        self.identity.is_some()
    }

    pub(super) fn permits_text(&self, reference: &ElementRef) -> bool {
        self.source == reference.snapshot_id
            && self.action == "type_text"
            && matches!(&self.target, Some(ResolvedTarget::Element(item)) if item == reference)
            && !self.info.context.is_live_payment_action
            && self.info.critical_action.is_none()
    }

    pub(super) fn same_control(&self, live: &UiElementSummary, repeat: bool) -> bool {
        if let Some(pointed) = &self.pointed {
            return stable_point(live) && same_point_before_press(pointed, live, repeat);
        }
        self.identity.as_ref().is_some_and(|(role, name, bounds)| {
            live.role == *role
                && live.bounds == *bounds
                && (live.name == *name || (live.editable && live.name.is_empty()))
        })
    }
}

fn same_point_before_press(before: &UiElementSummary, live: &UiElementSummary, repeat: bool) -> bool {
    if !repeat || !matches!(before.role.as_str(), "ListItem" | "TreeItem" | "DataItem")
        || before.element_ref.snapshot_id != "probe"
        || !before.element_ref.element_id.starts_with("unbound-")
    {
        return before == live;
    }
    let mut expected = before.clone();
    expected.focused = live.focused;
    expected.selected = live.selected;
    expected == *live
}

pub(super) fn stable_point(item: &UiElementSummary) -> bool {
    item.element_ref.snapshot_id != POINT_DRIFT
}

pub(super) fn probe_control_key<'item>(
    item: &'item UiElementSummary,
    window_id: &str,
) -> Option<&'item str> {
    let reference = &item.element_ref;
    if reference.snapshot_id != "probe" {
        return None;
    }
    let (window, identities) = reference
        .element_id
        .strip_prefix("unbound-")?
        .split_once('/')?;
    let (root, leaf) = identities.split_once('/')?;
    let top = match window_id.split_once("-h") {
        Some((frame, child)) => {
            let (pid, started) = child.split_once('-')?;
            if u32::from_str_radix(pid, 16).ok()? == 0 || u64::from_str_radix(started, 16).ok()? == 0 {
                return None;
            }
            frame
        }
        None => window_id,
    };
    (window == top && !root.is_empty() && !leaf.is_empty()).then_some(identities)
}

pub(super) fn single_pixel_click(step: &Step) -> bool {
    matches!(
        step,
        Step::Click {
            target: ResolvedTarget::ScreenPoint(_),
            button: MouseButton::Left,
            count: 1,
            prefer_control: false,
            ..
        }
    )
}

fn context(window: &WindowSummary) -> TargetContext {
    TargetContext {
        process_name: Some(window.app.clone()),
        pid: Some(window.pid),
        window_title: Some(window.title.clone()),
        is_elevated: false,
        ..Default::default()
    }
}

fn point_probe(
    step: &Step,
    window: &WindowSummary,
    allow_refresh: bool,
    mut read: impl FnMut(Duration) -> Result<UiElementSummary, String>,
    check_original: impl FnOnce() -> Result<(), String>,
) -> Result<UiElementSummary, String> {
    let deadline = Instant::now() + PROBE_BUDGET;
    let mut pointed = read(PROBE_BUDGET)?;
    if stable_point(&pointed) {
        if pointed.element_ref.snapshot_id == "probe"
            && pointed.element_ref.element_id.starts_with("unbound-")
            && probe_control_key(&pointed, &window.window_id).is_none()
        {
            return Err("stale_ref:坐标探测命中了其他窗口".into());
        }
        return Ok(pointed);
    }
    if !allow_refresh
        || !single_pixel_click(step)
        || !matches!(
            step,
            Step::Click {
                before: None,
                expect: None,
                ..
            }
        )
    {
        return Err(POINT_DRIFT_REASON.into());
    }
    let info = action_info(step, window, Some(&pointed));
    if info.context.is_live_payment_action {
        return Err("hard_forbidden:实际付款或转账交给本人操作".into());
    }
    pointed.element_ref.snapshot_id = "probe".into();
    if info.critical_action.is_some()
        || !window.focused
        || pointed.enabled != Some(true)
        || !pointed.editable
        || !(pointed.role == "Edit"
            || (pointed.role == "Group"
                && matches!(pointed.aria_role.as_deref(), Some("textbox" | "searchbox"))))
        || pointed.invokable.is_some_and(|flag| flag)
        || !matches!(
            pointed.aria_role.as_deref(),
            None | Some("textbox" | "searchbox")
        )
        || probe_control_key(&pointed, &window.window_id).is_none()
    {
        return Err(POINT_DRIFT_REASON.into());
    }
    check_original()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(POINT_DRIFT_REASON.into());
    }
    let verified = read(remaining)?;
    if verified != pointed || Instant::now() >= deadline {
        return Err(POINT_DRIFT_REASON.into());
    }
    Ok(verified)
}

fn conversation_partner(title: &str) -> Option<String> {
    let title = title.trim();
    [
        "聊天对象：",
        "聊天对象:",
        "会话：",
        "收件人：",
        "收件人:",
        "Chat with ",
        "Recipient: ",
    ]
    .into_iter()
    .find_map(|prefix| title.strip_prefix(prefix))
    .map(str::trim)
    .filter(|name| !name.is_empty() && !name.ends_with('…') && name.len() < 240)
    .map(str::to_owned)
}

fn explicit_recipient(label: &str) -> Option<&str> {
    ["发送给：", "发送给:", "发送给 ", "send to "]
        .iter()
        .find_map(|prefix| label.strip_prefix(prefix))
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.ends_with('…'))
}

fn action_info(
    step: &Step,
    window: &WindowSummary,
    element: Option<&UiElementSummary>,
) -> StepTargetInfo {
    let mut info = StepTargetInfo {
        context: context(window),
        critical_action: None,
    };
    let Some(element) = element else { return info };
    let label = element.name.trim();
    let normalized = label.to_ascii_lowercase();
    let mut recipient = None;
    let mut kind = None;
    let button = matches!(
        element.role.as_str(),
        "Button" | "SplitButton" | "MenuItem" | "Hyperlink"
    );
    let mut activate = matches!(
        step,
        Step::Invoke { .. }
            | Step::Click {
                button: MouseButton::Left,
                ..
            }
    );
    if let Step::Hotkey { keys, .. } = step {
        let chord = normalize_hotkey_chord(keys);
        let sequence: Vec<&str> = chord.iter().map(String::as_str).collect();
        activate = matches!(sequence.as_slice(), ["enter"] | ["space"] | ["spacebar"]);
        if matches!(sequence.as_slice(), ["delete", "shift"])
            && matches!(element.role.as_str(), "ListItem" | "TreeItem" | "DataItem")
        {
            kind = Some(Kind::PermanentDelete);
            recipient = Some(label.to_string());
        }
        if element.editable
            && matches!(sequence.as_slice(), ["enter"] | ["ctrl", "enter"])
            && (conversation::group_editor(window, element)
                || conversation::catlink_composer(window, element)
                || matches!(
                    normalized.as_str(),
                    "消息输入框" | "聊天输入框" | "输入消息" | "message input" | "type a message"
                ))
        {
            kind = Some(Kind::SendMessage);
        }
    }
    if button && activate {
        kind = match normalized.as_str() {
            "确认付款" | "立即付款" | "确认支付" | "立即支付" | "确认转账" | "转账汇款"
            | "转账" | "付款" | "提交付款" | "立即转账" | "pay" | "transfer money" | "pay now"
            | "confirm payment" | "confirm transfer" | "send money" => {
                info.context.is_live_payment_action = true;
                None
            }
            "发送" | "发送消息" | "发送邮件" | "send" | "send message" | "send email" => {
                Some(Kind::SendMessage)
            }
            "永久删除" | "彻底删除" | "delete permanently" | "permanently delete" => {
                Some(Kind::PermanentDelete)
            }
            "上传文件" | "确认上传" | "upload file" | "upload files" => {
                Some(Kind::ExternalUpload)
            }
            "确认提交" | "最终提交" | "final submit" | "submit final" => {
                Some(Kind::IrreversibleSubmit)
            }
            _ => explicit_recipient(&normalized).map(|name| {
                recipient = Some(name.to_string());
                Kind::SendMessage
            }),
        };
    }
    if kind == Some(Kind::SendMessage)
        && recipient.is_none()
        && !conversation::is_qq(window)
        && !conversation::is_catlink(window)
    {
        recipient = conversation_partner(&window.title);
    }
    info.critical_action = kind.map(|kind| CriticalActionIntent {
        kind,
        recipient_or_target: recipient,
        action_label: label.into(),
        summary: format!("{}：{}", window.app, label),
        binding_payload: None,
    });
    info
}

impl<Reader: Accessibility> WindowsDesktop<Reader> {
    pub(super) fn inspect_action(&self, step: &Step) -> TargetInspection {
        let Ok(mut work) = self.work.try_lock() else {
            return TargetInspection::Unavailable {
                code: ErrorCode::Busy,
                next: NextHint::WaitOwner,
                reason: "桌面正忙，尚未核对目标".into(),
            };
        };
        work.inspected = None;
        let inspection = match self.facts_with_point_refresh(&mut work, step, true) {
            Ok(inspection) => inspection,
            Err(reason) => {
                let (code, next) = if reason.starts_with("hard_forbidden:") {
                    (ErrorCode::HardForbidden, NextHint::HandoffToUser)
                } else if reason.starts_with("busy:") || reason.starts_with("unknown:") {
                    (ErrorCode::Busy, NextHint::Reobserve)
                } else if reason.starts_with("unsupported:") || reason.starts_with("text_limit:") {
                    (ErrorCode::ProtocolError, NextHint::FixRequest)
                } else if reason.starts_with("invalid_params:") {
                    (ErrorCode::InvalidParams, NextHint::FixRequest)
                } else {
                    (ErrorCode::StaleRef, NextHint::Reobserve)
                };
                return TargetInspection::Unavailable { code, next, reason };
            }
        };
        let info = inspection.info.clone();
        work.inspected = Some(inspection);
        TargetInspection::Target(info)
    }

    pub(super) fn facts(&self, work: &mut Work<Reader>, step: &Step) -> Result<Inspection, String> {
        self.facts_with_point_refresh(work, step, false)
    }

    fn facts_with_point_refresh(
        &self,
        work: &mut Work<Reader>,
        step: &Step,
        allow_refresh: bool,
    ) -> Result<Inspection, String> {
        let target = step.primary_target();
        let action = step.action_name();
        if let Step::Focus { window_id, .. } = step {
            let window = target::focus_context(window_id)?;
            return Ok(Inspection {
                source: window.window_id.clone(),
                action,
                target,
                identity: None,
                pointed: None,
                info: action_info(step, &window, None),
            });
        }
        let known = work.snapshot.as_ref().ok_or("stale_ref:需要先观察目标")?;
        let window = if known.target.is_non_activating_tool() {
            if !matches!(target, Some(ResolvedTarget::ScreenPoint(_)))
                || !matches!(step, Step::Click { .. } | Step::Scroll { .. })
            {
                return Err(
                    "stale_ref:不取得焦点的小窗仅支持观察后在已核实像素处点击或滚动".into(),
                );
            }
            known.target.window.clone()
        } else {
            Target::foreground()?.window
        };
        if !self.current(known.epoch)
            || !known.target.current(false)
            || window.window_id != known.target.window.window_id
        {
            return Err("stale_ref:前台窗口或会话已改变".into());
        }
        let mut live;
        let mut pointed = None;
        let element = match target.as_ref() {
            _ if matches!(step, Step::Hotkey { .. }) => {
                live = work.reader.probe(None, PROBE_BUDGET)?;
                if live.editable && live.name.is_empty() {
                    if let Some(original) = known.elements.iter().find(|saved| {
                        saved.editable && saved.bounds == live.bounds && saved.role == live.role
                    }) {
                        live.name.clone_from(&original.name);
                    }
                }
                Some(&live)
            }
            Some(ResolvedTarget::ScreenPoint(point)) => {
                if !known.has_image(&point.snapshot_id, known.epoch) {
                    return Err(
                        "stale_ref:截图已过期或被新观察替换，请重新观察后使用新图编号".into(),
                    );
                }
                if !known.target.hit([point.x, point.y]) {
                    if let Some(reason) = known.target.obstruction_at([point.x, point.y]) {
                        return Err(format!("stale_ref:{reason}"));
                    }
                    return Err(
                        "stale_ref:该点当前未命中已核实的目标窗口，请检查遮挡和控件归属".into(),
                    );
                }
                if matches!(step, Step::Click { .. }) && !known.target.is_non_activating_tool() {
                    let at = [point.x, point.y];
                    pointed = Some(point_probe(
                        step,
                        &window,
                        allow_refresh,
                        |timeout| work.reader.probe(Some(at), timeout),
                        || {
                            if !self.current(known.epoch)
                                || !known.target.hit(at)
                                || self
                                    .pictures
                                    .matches_original(known.epoch, &known.id, &[at])
                                    .as_ref()
                                    != Ok(&true)
                                || !self.current(known.epoch)
                                || !known.target.hit(at)
                            {
                                return Err("stale_ref:换代复查前画面、命中或控制已改变".into());
                            }
                            Ok(())
                        },
                    )?);
                    if !self.current(known.epoch) || !known.target.hit(at) {
                        return Err("stale_ref:坐标核对后窗口或控制已改变".into());
                    }
                    pointed.as_ref()
                } else {
                    None
                }
            }
            Some(ResolvedTarget::Element(reference)) => Some(
                known
                    .elements
                    .iter()
                    .find(|item| item.element_ref == *reference)
                    .ok_or("stale_ref:旧控件引用")?,
            ),
            Some(ResolvedTarget::Window { window_id })
                if window_id != &known.target.window.window_id =>
            {
                return Err("stale_ref:目标不是观察时的窗口".into())
            }
            _ => None,
        };
        let mut info = action_info(step, &window, element);
        if let (Some(critical), Some(activated)) = (info.critical_action.as_mut(), element) {
            if critical.kind == Kind::SendMessage {
                let local;
                let elements = if known.elements.is_empty()
                    && (conversation::is_qq(&window) || conversation::is_catlink(&window))
                {
                    let limit = if conversation::is_catlink(&window) {
                        96
                    } else {
                        8
                    };
                    let (seen, items, _) =
                        work.reader
                            .inspect(&known.id, limit, Duration::from_millis(1400))?;
                    if seen.hwnd != window.hwnd
                        || seen.pid != window.pid
                        || !known.target.current(false)
                        || !self.current(known.epoch)
                    {
                        return Err("stale_ref:局部操作核对期间窗口或会话改变".into());
                    }
                    local = items;
                    &local
                } else {
                    &known.elements
                };
                conversation::bind(
                    &mut work.reader,
                    &window,
                    elements,
                    activated,
                    step,
                    critical,
                    &|| self.current(known.epoch) && known.target.current(false),
                )?;
            }
        }
        Ok(Inspection {
            source: known.id.clone(),
            action,
            target,
            identity: element.map(|item| (item.role.clone(), item.name.clone(), item.bounds)),
            pointed,
            info,
        })
    }
}
