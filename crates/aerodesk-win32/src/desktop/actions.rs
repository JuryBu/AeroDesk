mod physical;

#[cfg(test)]
mod tests;

use super::*;
use crate::target;
use aerodesk_protocol::MouseButton;

const CONTROL_BUDGET: Duration = Duration::from_millis(900);

fn reject(reason: String) -> ResultStep {
    if reason.starts_with("hard_forbidden:") {
        ResultStep::HardForbidden { reason }
    } else if reason.starts_with("stale_ref:") {
        ResultStep::StaleRef { reason }
    } else if reason.starts_with("unknown:") {
        ResultStep::UnknownInFlight { reason }
    } else if reason.starts_with("busy:") {
        ResultStep::Busy { reason }
    } else if reason.starts_with("invalid_params:") {
        ResultStep::InvalidParams { reason }
    } else if reason.starts_with("precondition_failed:") {
        ResultStep::PreconditionFailed {
            actual_preview: reason,
        }
    } else if reason.starts_with("unsupported:") || reason.starts_with("text_limit:") {
        ResultStep::Unsupported { reason }
    } else {
        ResultStep::FailedNoEffect { reason }
    }
}

fn inspection_error(reason: String) -> String {
    if let Some(detail) = reason.strip_prefix("unknown:") {
        return format!("stale_ref:写入前无法核实目标，本步尚未执行，请重新观察：{detail}");
    }
    reason
}

fn reject_inspection(reason: String) -> ResultStep {
    reject(inspection_error(reason))
}

pub(super) fn reject_activation(reason: String) -> ResultStep {
    if reason.starts_with("user_control:") {
        return handed_off_before_input();
    }
    if let Some(detail) = reason.strip_prefix("unknown:") {
        return ResultStep::FailedNoEffect {
            reason: format!("控制尚未启用，未执行桌面动作：{detail}"),
        };
    }
    reject(reason)
}

fn stale() -> ResultStep {
    ResultStep::StaleRef {
        reason: "请重新观察后再操作，原目标或控制已改变".into(),
    }
}

fn uncertain() -> ResultStep {
    ResultStep::UnknownInFlight {
        reason: "操作可能已经发生，未能核实结果。请查原操作号和目标，不重复操作".into(),
    }
}

fn submitted(check: &str) -> ResultStep {
    ResultStep::SubmittedUnverified {
        evidence: Evidence {
            check: Some(check.into()),
            ..Evidence::default()
        },
        reason: "动作已交给目标，但还没核实目标结果，请先观察，不重复执行".into(),
    }
}

fn handed_off_before_input() -> ResultStep {
    ResultStep::UserTakeover {
        verified_prefix_chars: Some(0),
    }
}

fn stopped(handoff: &Handoff) -> ResultStep {
    if handoff.detected() {
        ResultStep::UserTakeover {
            verified_prefix_chars: None,
        }
    } else if let Some(reason) = handoff.diagnostic("执行中监视已停止") {
        ResultStep::UnknownInFlight {
            reason: format!("{reason}。请查原操作号和目标，不重复执行"),
        }
    } else {
        uncertain()
    }
}

fn after_interruption(outcome: ResultStep, handoff: &Handoff) -> ResultStep {
    match outcome {
        ResultStep::HardForbidden { .. } => outcome,
        ResultStep::StaleRef { .. }
        | ResultStep::PreconditionFailed { .. }
        | ResultStep::FailedNoEffect { .. }
        | ResultStep::Busy { .. }
        | ResultStep::InvalidParams { .. }
        | ResultStep::Unsupported { .. } => {
            if handoff.detected() {
                handed_off_before_input()
            } else if let Some(reason) = handoff.fault_description("动作提交前") {
                ResultStep::FailedNoEffect { reason }
            } else {
                outcome
            }
        }
        ResultStep::UnknownInFlight { .. } if !handoff.detected() && !handoff.failed() => outcome,
        _ => stopped(handoff),
    }
}

fn evidence(check: &str) -> Evidence {
    Evidence {
        check: Some(check.into()),
        matched: Some(true),
        note: None,
        verified_prefix_chars: None,
    }
}

fn element_condition(condition: &ExpectCondition) -> bool {
    condition.element_selected.is_some()
        || condition.value_contains.is_some()
        || condition.value_equals.is_some()
}

fn valid_focus(expect: Option<&ExpectCondition>, window_id: &str) -> bool {
    expect.is_none_or(|condition| {
        !element_condition(condition)
            && condition
                .window_focused
                .as_deref()
                .is_none_or(|name| name == window_id)
    })
}

fn window_matches(expected: Option<&str>) -> bool {
    expected
        .is_none_or(|name| Target::foreground().is_ok_and(|target| target.window.window_id == name))
}

struct ControlAction<'step> {
    reference: &'step ElementRef,
    action: &'static str,
    value: Option<&'step str>,
    before: Option<&'step BeforeCondition>,
    expect: Option<&'step ExpectCondition>,
}

fn as_control(step: &Step) -> Result<Option<ControlAction<'_>>, ResultStep> {
    let (reference, action, value, before, expect) = match step {
        Step::Invoke {
            target,
            before,
            expect,
        } => (target, "invoke", None, before, expect),
        Step::SetValue {
            target,
            value,
            before,
            expect,
        } => (target, "set_value", Some(value.as_str()), before, expect),
        Step::Select {
            target,
            before,
            expect,
        } => (target, "select", None, before, expect),
        Step::Click {
            target: ResolvedTarget::Element(reference),
            prefer_control: true,
            button: MouseButton::Left,
            count: 1,
            before,
            expect,
        } => (reference, "invoke", None, before, expect),
        Step::Click {
            prefer_control: true,
            ..
        } => {
            return Err(ResultStep::Unsupported {
                reason: "控件操作只支持控件引用和单次主键调用，不转换为鼠标操作".into(),
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(ControlAction {
        reference,
        action,
        value,
        before: before.as_ref(),
        expect: expect.as_ref(),
    }))
}

fn verify_delayed_value(
    reader: &mut impl Accessibility,
    action: &ControlAction<'_>,
    ready: &impl Fn() -> bool,
    deadline: Instant,
) -> ResultStep {
    let Some(value) = action.value.filter(|_| action.action == "set_value") else {
        return uncertain();
    };
    let mut expected = action.expect.cloned().unwrap_or_default();
    expected.value_equals = Some(value.to_owned());
    let mut delays = [12, 24, 48, 80].into_iter().peekable();
    while let Some(delay) = delays.next() {
        let wait = Duration::from_millis(delay);
        if !ready() || deadline.saturating_duration_since(Instant::now()) <= wait {
            break;
        }
        std::thread::sleep(wait);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !ready() || remaining.is_zero() {
            break;
        }
        let check = reader.control(
            action.reference,
            ("readback_value", None),
            None,
            Some(&expected),
            remaining,
            ready,
        );
        match check {
            Ok(proof)
                if proof.matched == Some(true)
                    && ready()
                    && Instant::now() < deadline
                    && window_matches(expected.window_focused.as_deref()) =>
            {
                return ResultStep::Confirmed {
                    evidence: if proof.check.as_deref() == Some("uia_address_value_focused") {
                        proof
                    } else {
                        evidence("uia_value")
                    },
                };
            }
            Ok(proof)
                if proof.check.as_deref() == Some("uia_value_differs")
                    && proof.matched == Some(false)
                    && ready()
                    && Instant::now() < deadline
                    && window_matches(expected.window_focused.as_deref()) =>
            {
                if delays.peek().is_none() {
                    return ResultStep::EditableMismatch {
                        evidence: proof,
                        reason: "同一控件多次读回的内容仍与预期不同，已停在当前步。请核对页面，不要重复写入".into(),
                    };
                }
            }
            _ => {
                return ResultStep::UnknownInFlight {
                    reason:
                        "控件已接收写入，复查时目标或读取连接失效。请查原操作号并重新观察，不要补写"
                            .into(),
                }
            }
        }
    }
    ResultStep::UnknownInFlight {
        reason:
            "控件已接收写入，但期限内读回的内容未与预期完全一致。请查原操作号并重新观察，不要补写"
                .into(),
    }
}

fn perform_control(
    reader: &mut impl Accessibility,
    action: ControlAction<'_>,
    ready: impl Fn() -> bool,
) -> ResultStep {
    if !window_matches(
        action
            .before
            .and_then(|condition| condition.window_focused.as_deref()),
    ) {
        return ResultStep::PreconditionFailed {
            actual_preview: "前台窗口不符合预期".into(),
        };
    }
    if !ready() {
        return stale();
    }
    let focus_change = action
        .expect
        .and_then(|condition| condition.window_focused.as_deref())
        .filter(|window| !window_matches(Some(window)));
    let deadline = Instant::now() + CONTROL_BUDGET;
    let result = reader.control(
        action.reference,
        (action.action, action.value),
        action.before,
        action.expect,
        CONTROL_BUDGET,
        &ready,
    );
    match result {
        Ok(proof)
            if proof.check.as_deref() == Some("uia_value_pending")
                && proof.matched == Some(false) =>
        {
            verify_delayed_value(reader, &action, &ready, deadline)
        }
        Ok(submission) if submission.check.as_deref() == Some("uia_invoke_submitted") => {
            if let Some(window) = focus_change {
                let deadline = Instant::now() + Duration::from_millis(600);
                while ready() && Instant::now() < deadline {
                    if window_matches(Some(window)) {
                        return ResultStep::Confirmed {
                            evidence: evidence("window_focused"),
                        };
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            if action.expect.is_none_or(|condition| {
                !element_condition(condition) && condition.window_focused.is_none()
            }) {
                submitted("uia_invoke_submitted")
            } else {
                uncertain()
            }
        }
        Ok(evidence)
            if evidence.matched == Some(true)
                && window_matches(
                    action
                        .expect
                        .and_then(|condition| condition.window_focused.as_deref()),
                ) =>
        {
            ResultStep::Confirmed { evidence }
        }
        Err(reason)
            if [
                "unsupported:",
                "hard_forbidden:",
                "stale_ref:",
                "precondition_failed:",
                "busy:",
                "invalid_params:",
                "text_limit:",
                "failed_no_effect:",
                "unknown:",
            ]
            .iter()
            .any(|prefix| reason.starts_with(prefix)) =>
        {
            reject(reason)
        }
        Err(_) if action.action == "set_value" => ResultStep::UnknownInFlight {
            reason: "控件写入调用没有返回可核实的结果。请查原操作号并重新观察，不要补写".into(),
        },
        _ => uncertain(),
    }
}

fn confirmed_address_focus(outcome: &ResultStep) -> bool {
    matches!(outcome, ResultStep::Confirmed { evidence }
        if evidence.matched == Some(true)
            && evidence.check.as_deref() == Some("uia_address_value_focused"))
}

impl<Reader: Accessibility> WindowsDesktop<Reader> {
    pub(super) fn perform(
        &self,
        step: &Step,
        epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> ResultStep {
        if !self.current(epoch) || disconnect.is_triggered() {
            return stale();
        }
        if let Step::TypeText {
            target,
            text,
            before,
            expect,
        } = step
        {
            let ResolvedTarget::Element(reference) = target else {
                return ResultStep::Unsupported {
                    reason: "输入文字请使用已核焦的编辑框引用".into(),
                };
            };
            let outcome = self.execute_type_text(
                reference,
                text,
                before.as_ref(),
                expect.as_ref(),
                epoch,
                disconnect,
            );
            return ResultStep::from_type_text(
                outcome,
                expect
                    .as_ref()
                    .is_some_and(|condition| condition.value_equals.is_some()),
            );
        }
        let Ok(mut work) = self.work.try_lock() else {
            return ResultStep::Busy {
                reason: "已有桌面动作正在执行".into(),
            };
        };
        let inspected = work.inspected.take();
        let current = match self.facts(&mut work, step) {
            Ok(current) => current,
            Err(reason) => return reject_inspection(reason),
        };
        if current.info.context.is_live_payment_action {
            return ResultStep::HardForbidden {
                reason: "实际付款或转账交给本人操作".into(),
            };
        }
        if inspected.as_ref() != Some(&current) {
            return stale();
        }
        let (cancel, handoff) = match self.activate(epoch) {
            Ok(signals) => signals,
            Err(reason) => return reject_activation(reason),
        };
        let permit = input::write_permit(&cancel);
        let active = || self.current(epoch) && !disconnect.is_triggered() && permit();
        if !active() {
            return after_interruption(stale(), &handoff);
        }
        if let Step::Focus { window_id, expect } = step {
            if !valid_focus(expect.as_ref(), window_id) {
                return ResultStep::InvalidParams {
                    reason: "切窗只能验证指定窗口已经位于前台".into(),
                };
            }
            work.snapshot = None;
            work.last_picture_window = None;
            self.pictures.forget_window();
            let result = target::focus(window_id, active);
            return if active() { result } else { after_interruption(result, &handoff) };
        }
        let Work {
            snapshot, reader, ..
        } = &mut *work;
        let Some(known) = snapshot.as_mut().filter(|known| known.epoch == epoch) else {
            return stale();
        };
        if !known.target.current(false) {
            return stale();
        }
        let outcome = match as_control(step) {
            Ok(Some(control)) => perform_control(reader, control, active),
            Err(failure) => failure,
            Ok(None) => physical::perform(
                reader,
                known,
                step,
                &cancel,
                active,
                &current,
                &self.pictures,
            ),
        };
        if !active() {
            return after_interruption(outcome, &handoff);
        }
        if let Step::SetValue { target, .. } = step {
            if confirmed_address_focus(&outcome) && known.target.current(false) {
                if let Ok(actual) = Target::foreground() {
                    if actual.window.window_id == known.target.window.window_id
                        && actual.window.bounds == known.target.window.bounds
                        && actual.current(true)
                        && active()
                    {
                        known.target = actual;
                        for item in &mut known.elements {
                            item.focused = item.element_ref == *target;
                        }
                    }
                }
            }
        }
        outcome
    }
}
