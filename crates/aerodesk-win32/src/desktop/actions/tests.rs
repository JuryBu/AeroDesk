use super::*;

#[test]
fn expired_write_permit_keeps_a_proven_no_effect_but_never_replays_a_submission() {
    let handoff = Handoff::default();
    let blocked = ResultStep::Busy { reason: "未提交切窗".into() };
    assert!(matches!(
        after_interruption(blocked, &handoff),
        ResultStep::Busy { reason } if reason == "未提交切窗"
    ));
    assert!(matches!(
        after_interruption(submitted("focus"), &handoff),
        ResultStep::UnknownInFlight { .. }
    ));
    let faulted = Handoff::faulted();
    assert!(matches!(
        after_interruption(stale(), &faulted),
        ResultStep::FailedNoEffect { reason } if reason.starts_with("monitor_fault:")
    ));
    assert!(matches!(
        after_interruption(submitted("focus"), &faulted),
        ResultStep::UnknownInFlight { reason } if reason.starts_with("monitor_fault:")
    ));
}

#[test]
fn inspection_timeout_before_dispatch_is_not_an_unknown_write() {
    assert!(matches!(
        reject_inspection("unknown:读取标题超时".into()),
        ResultStep::StaleRef { reason } if reason.contains("尚未执行")
    ));
    assert!(matches!(
        reject_inspection("hard_forbidden:不可读".into()),
        ResultStep::HardForbidden { .. }
    ));
    assert!(matches!(
        reject_inspection("busy:读取超时".into()),
        ResultStep::Busy { .. }
    ));
    assert_eq!(inspection_error("busy:读取超时".into()), "busy:读取超时");
    assert!(matches!(
        reject("unknown:写后断开".into()),
        ResultStep::UnknownInFlight { .. }
    ));
}

#[test]
fn opening_refusals_and_brief_yield_are_not_takeover() {
    for reason in [
        "user_declined:本人选择暂不开始",
        "approval_unavailable:确认窗不可见",
        "session_ended:会话已结束",
        "接管监视不可用",
    ] {
        assert!(matches!(
            reject_activation(reason.into()),
            ResultStep::FailedNoEffect { reason: received } if received == reason
        ));
    }
    assert!(matches!(
        reject_activation("busy:已有操作".into()),
        ResultStep::Busy { .. }
    ));
    assert!(matches!(
        reject_activation("user_control:按下约定急停".into()),
        ResultStep::UserTakeover {
            verified_prefix_chars: Some(0)
        }
    ));
}

struct Silent {
    calls: Vec<String>,
    reply: Result<Evidence, String>,
    readbacks: std::collections::VecDeque<Result<Evidence, String>>,
}

impl Accessibility for Silent {
    fn inspect(
        &mut self,
        _: &str,
        _: usize,
        _: Duration,
    ) -> Result<(WindowSummary, Vec<UiElementSummary>, bool), String> {
        unreachable!()
    }

    fn read(&mut self, _: &ElementRef, _: bool, _: Duration) -> Result<String, String> {
        unreachable!()
    }

    fn control(
        &mut self,
        target: &ElementRef,
        (action, value): (&str, Option<&str>),
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        budget: Duration,
        _: &dyn Fn() -> bool,
    ) -> Result<Evidence, String> {
        self.calls.push(action.into());
        if action == "readback_value" {
            assert!(value.is_none() && before.is_none());
            assert_eq!(target.element_id, "e7");
            assert_eq!(expect.unwrap().value_equals.as_deref(), Some("蓝色"));
            assert!(budget < CONTROL_BUDGET && !budget.is_zero());
            return self.readbacks.pop_front().expect("多余的回读");
        }
        self.reply.clone()
    }

    fn probe(&mut self, _: Option<[i32; 2]>, _: Duration) -> Result<UiElementSummary, String> {
        unreachable!()
    }
    fn reset(&mut self) {}
}

fn pending_value() -> Silent {
    Silent {
        calls: Vec::new(),
        reply: Ok(Evidence {
            check: Some("uia_value_pending".into()),
            matched: Some(false),
            ..Evidence::default()
        }),
        readbacks: Default::default(),
    }
}

fn change_once(reader: &mut Silent, active: impl Fn() -> bool) -> ResultStep {
    let reference = ElementRef {
        snapshot_id: "s3".into(),
        element_id: "e7".into(),
    };
    perform_control(
        reader,
        ControlAction {
            reference: &reference,
            action: "set_value",
            value: Some("蓝色"),
            before: None,
            expect: None,
        },
        active,
    )
}

#[test]
fn only_verified_address_value_can_replace_the_old_keyboard_focus() {
    let mut ordinary = pending_value();
    ordinary.reply = Ok(evidence("uia_value"));
    assert!(!confirmed_address_focus(&change_once(&mut ordinary, || true)));
    let mut address = pending_value();
    address.reply = Ok(evidence("uia_address_value_focused"));
    assert!(confirmed_address_focus(&change_once(&mut address, || true)));
    let mut delayed = pending_value();
    delayed.readbacks.push_back(Ok(evidence("uia_address_value_focused")));
    assert!(confirmed_address_focus(&change_once(&mut delayed, || true)));
    assert_eq!(delayed.calls, ["set_value", "readback_value"]);
    assert!(!confirmed_address_focus(&uncertain()));
}

#[test]
fn delayed_editor_checks_the_same_value_without_resubmitting() {
    let mut reader = pending_value();
    reader
        .readbacks
        .push_back(Ok(value_difference()));
    reader.readbacks.push_back(Ok(evidence("uia_target")));
    assert!(matches!(
        change_once(&mut reader, || true),
        ResultStep::Confirmed { .. }
    ));
    assert_eq!(reader.calls, ["set_value", "readback_value", "readback_value"]);
}

fn value_difference() -> Evidence {
    Evidence { check: Some("uia_value_differs".into()), matched: Some(false), ..Evidence::default() }
}

#[test]
fn known_difference_is_not_a_disconnect_and_never_retries_a_write() {
    let mut reader = pending_value();
    reader
        .readbacks
        .resize(4, Ok(value_difference()));
    assert!(matches!(
        change_once(&mut reader, || true),
        ResultStep::EditableMismatch { evidence, .. } if evidence.matched == Some(false)
    ));
    assert_eq!(
        reader.calls,
        ["set_value", "readback_value", "readback_value", "readback_value", "readback_value"]
    );
    for error in [
        "precondition_failed:状态已变",
        "unknown:读取失败",
        "busy:只读查询超时",
        "text_limit:目标内容已超出全文读取上限",
    ] {
        let mut failed = pending_value();
        failed.readbacks.extend([Ok(value_difference()), Err(error.into())]);
        assert!(matches!(change_once(&mut failed, || true), ResultStep::UnknownInFlight { .. }));
        assert_eq!(failed.calls, ["set_value", "readback_value", "readback_value"]);
    }
    let mut lost = pending_value();
    lost.reply = Err("unknown:失联".into());
    assert!(matches!(
        change_once(&mut lost, || true),
        ResultStep::UnknownInFlight { .. }
    ));
    assert_eq!(lost.calls, ["set_value"]);
}

#[test]
fn interruption_or_stale_control_ends_delayed_checks() {
    let mut stale = pending_value();
    stale.readbacks.push_back(Err("stale_ref:已换页".into()));
    assert!(matches!(
        change_once(&mut stale, || true),
        ResultStep::UnknownInFlight { .. }
    ));
    assert_eq!(stale.calls, ["set_value", "readback_value"]);
    let mut interrupted = pending_value();
    let permitted = std::cell::Cell::new(true);
    assert!(matches!(
        change_once(&mut interrupted, || permitted.replace(false)),
        ResultStep::UnknownInFlight { .. }
    ));
    assert_eq!(interrupted.calls, ["set_value"]);
}

fn control_click(count: u8) -> Step {
    Step::Click {
        target: ResolvedTarget::Element(ElementRef {
            snapshot_id: "s3".into(),
            element_id: "e7".into(),
        }),
        button: MouseButton::Left,
        count,
        prefer_control: true,
        before: None,
        expect: None,
    }
}

#[test]
fn an_unconfirmed_invocation_is_never_attempted_twice() {
    let step = control_click(1);
    for reply in [
        Err("unknown:失联".into()),
        Err("读取超时".into()),
        Ok(Evidence::default()),
    ] {
        let mut reader = Silent {
            calls: Vec::new(),
            reply,
            readbacks: Default::default(),
        };
        let invocation = as_control(&step).unwrap().unwrap();
        let outcome = perform_control(&mut reader, invocation, || true);
        assert!(matches!(outcome, ResultStep::UnknownInFlight { .. }));
        assert_eq!(reader.calls, ["invoke"]);
    }
    assert!(matches!(
        as_control(&control_click(2)),
        Err(ResultStep::Unsupported { .. })
    ));
}

#[test]
fn control_rejections_preserve_the_prewrite_reason_and_do_not_resubmit() {
    for (reason, expected) in [
        (
            "busy:尚未取得写入许可",
            ResultStep::Busy {
                reason: "busy:尚未取得写入许可".into(),
            },
        ),
        (
            "invalid_params:控件写值与核对条件冲突",
            ResultStep::InvalidParams {
                reason: "invalid_params:控件写值与核对条件冲突".into(),
            },
        ),
        (
            "text_limit:控件全文超过读取上限",
            ResultStep::Unsupported {
                reason: "text_limit:控件全文超过读取上限".into(),
            },
        ),
        (
            "unknown:焦点可能已改变，未发出执行许可",
            ResultStep::UnknownInFlight {
                reason: "unknown:焦点可能已改变，未发出执行许可".into(),
            },
        ),
    ] {
        let mut reader = pending_value();
        reader.reply = Err(reason.into());
        assert_eq!(change_once(&mut reader, || true), expected);
        assert_eq!(reader.calls, ["set_value"]);
    }
}

#[test]
fn cancellation_stops_before_dispatch_and_missing_capability_never_uses_mouse() {
    let step = control_click(1);
    let mut reader = Silent {
        calls: Vec::new(),
        readbacks: Default::default(),
        reply: Err("unsupported:无调用模式".into()),
    };
    let invocation = as_control(&step).unwrap().unwrap();
    assert!(matches!(
        perform_control(&mut reader, invocation, || false),
        ResultStep::StaleRef { .. }
    ));
    assert!(reader.calls.is_empty());
    let invocation = as_control(&step).unwrap().unwrap();
    assert!(matches!(
        perform_control(&mut reader, invocation, || true),
        ResultStep::Unsupported { .. }
    ));
    assert_eq!(reader.calls, ["invoke"]);
}

#[test]
fn clean_submission_and_interrupted_submission_are_not_the_same_result() {
    let mut reader = Silent {
        calls: Vec::new(),
        readbacks: Default::default(),
        reply: Ok(Evidence {
            check: Some("uia_invoke_submitted".into()),
            ..Evidence::default()
        }),
    };
    let step = control_click(1);
    let invocation = as_control(&step).unwrap().unwrap();
    assert!(matches!(
        perform_control(&mut reader, invocation, || true),
        ResultStep::SubmittedUnverified {
            evidence: Evidence { matched: None, .. },
            ..
        }
    ));
    assert_eq!(reader.calls, ["invoke"]);
    assert!(matches!(
        handed_off_before_input(),
        ResultStep::UserTakeover {
            verified_prefix_chars: Some(0)
        }
    ));
}

#[test]
fn focus_never_reports_unrelated_value_or_window_as_confirmed() {
    let mut condition = ExpectCondition {
        window_focused: Some("w1".into()),
        ..Default::default()
    };
    assert!(valid_focus(Some(&condition), "w1"));
    assert!(!valid_focus(Some(&condition), "w2"));
    condition.element_selected = Some(true);
    assert!(!valid_focus(Some(&condition), "w1"));
}

#[test]
fn text_contains_is_checked_before_any_character_is_emitted() {
    let before = BeforeCondition {
        value_contains: Some("昨天".into()),
        ..Default::default()
    };
    let mut after = ExpectCondition {
        value_equals: Some("昨天有雨".into()),
        value_contains: Some("有雨".into()),
        ..Default::default()
    };
    assert!(validate_write("今天", "有雨", Some(&before), Some(&after)).is_err());
    assert!(validate_write("昨天", "有雨", Some(&before), Some(&after)).is_ok());
    after.value_contains = Some("有雪".into());
    assert!(validate_write("昨天", "有雨", Some(&before), Some(&after)).is_err());
}
