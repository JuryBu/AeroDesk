use super::*;

struct Silent {
    calls: Vec<String>,
    reply: Result<Evidence, String>,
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
        _: &ElementRef,
        (action, _): (&str, Option<&str>),
        _: Option<&BeforeCondition>,
        _: Option<&ExpectCondition>,
        _: Duration,
        _: &dyn Fn() -> bool,
    ) -> Result<Evidence, String> {
        self.calls.push(action.into());
        self.reply.clone()
    }

    fn probe(&mut self, _: Option<[i32; 2]>, _: Duration) -> Result<UiElementSummary, String> {
        unreachable!()
    }
    fn reset(&mut self) {}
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
