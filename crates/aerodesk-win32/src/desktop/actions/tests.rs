use super::*;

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
        reject("unknown:写后断开".into()),
        ResultStep::UnknownInFlight { .. }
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
    for error in ["precondition_failed:状态已变", "unknown:读取失败"] {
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
