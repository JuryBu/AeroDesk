use super::*;

pub(super) fn sample(name: &str, role: &str) -> (WindowSummary, UiElementSummary) {
    (
        WindowSummary {
            window_id: "w3".into(),
            hwnd: 5,
            pid: 17,
            app: "ordinary.exe".into(),
            title: "支付功能说明".into(),
            non_activating: false,
            focused: true,
            bounds: [-500, 100, 300, 400],
        },
        UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "s4".into(),
                element_id: "e2".into(),
            },
            role: role.into(),
            invokable: None,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            name: name.into(),
            value_preview: None,
            editable: role == "Edit",
            focused: true,
            bounds: [-480, 105, 40, 16],
        },
    )
}

pub(super) fn click() -> Step {
    Step::Click {
        target: ResolvedTarget::ScreenPoint(aerodesk_protocol::ResolvedScreenPoint {
            x: -460,
            y: 113,
            image_id: "z2".into(),
            snapshot_id: "s4".into(),
        }),
        button: MouseButton::Left,
        count: 1,
        prefer_control: false,
        before: None,
        expect: None,
    }
}

pub(super) fn enter() -> Step {
    Step::Hotkey {
        target: None,
        keys: vec!["Return".into()],
        before: None,
        expect: None,
    }
}

#[test]
fn irreversible_controls_are_identified_from_the_object_not_the_title() {
    let (window, button) = sample("确认支付", "Button");
    let (_, explanation) = sample("确认支付", "Text");
    let (_, normal) = sample("查看支付说明", "Button");
    let invoke = Step::Invoke {
        target: button.element_ref.clone(),
        before: None,
        expect: None,
    };
    for step in [click(), invoke, enter()] {
        assert!(
            action_info(&step, &window, Some(&button))
                .context
                .is_live_payment_action
        );
        assert!(
            !action_info(&step, &window, Some(&explanation))
                .context
                .is_live_payment_action
        );
        assert!(
            !action_info(&step, &window, Some(&normal))
                .context
                .is_live_payment_action
        );
    }
    let scroll = Step::Scroll {
        target: None,
        delta_x: 0,
        delta_y: 120,
        before: None,
        expect: None,
    };
    assert!(
        !action_info(&scroll, &window, Some(&button))
            .context
            .is_live_payment_action
    );
}

#[test]
fn editor_search_and_send_have_distinct_activation_semantics() {
    let (window, send) = sample("发送给：小禾", "Button");
    let (_, chat) = sample("消息输入框", "Edit");
    let (_, search) = sample("搜索框", "Edit");
    let (_, normal) = sample("发送须知", "Text");
    for step in [
        click(),
        enter(),
        Step::Invoke {
            target: send.element_ref.clone(),
            before: None,
            expect: None,
        },
    ] {
        let found = action_info(&step, &window, Some(&send))
            .critical_action
            .unwrap();
        assert_eq!(found.kind, Kind::SendMessage);
        assert_eq!(found.recipient_or_target.as_deref(), Some("小禾"));
        assert!(action_info(&step, &window, Some(&normal))
            .critical_action
            .is_none());
    }
    assert!(action_info(&enter(), &window, Some(&chat))
        .critical_action
        .is_some());
    assert!(action_info(&enter(), &window, Some(&search))
        .critical_action
        .is_none());
    assert!(action_info(&click(), &window, Some(&chat))
        .critical_action
        .is_none());
    let draft = Step::SetValue {
        target: chat.element_ref.clone(),
        value: "发送给：小禾".into(),
        before: None,
        expect: None,
    };
    assert!(action_info(&draft, &window, Some(&chat))
        .critical_action
        .is_none());
}

#[test]
fn point_probe_failure_is_never_an_empty_hit_or_retried() {
    let step = click();
    let (window, _) = sample("搜索", "Edit");
    for reason in [
        "busy:控件读取超时",
        "hard_forbidden:密码框",
        "stale_ref:祖先已改变",
    ] {
        assert_eq!(
            point_probe(
                &step,
                &window,
                true,
                |_| Err(reason.into()),
                || panic!("不得复查")
            ),
            Err(reason.into()),
        );
    }
}

fn drift_at(name: &str, role: &str) -> (WindowSummary, UiElementSummary) {
    let (window, mut item) = sample(name, role);
    item.enabled = Some(true);
    item.element_ref.snapshot_id = POINT_DRIFT.into();
    item.element_ref.element_id = format!("unbound-{}/00000001/00000002", window.window_id);
    (window, item)
}

#[test]
fn hosted_probe_checks_the_frame_while_each_hit_revalidates_the_hosted_process() {
    let (_, mut item) = drift_at("搜索", "Edit");
    item.element_ref.snapshot_id = "probe".into();
    item.element_ref.element_id = "unbound-w1-2-3-4-5/00000001/00000002".into();
    assert!(probe_control_key(&item, "w1-2-3-4-5-h6-7").is_some());
    assert!(probe_control_key(&item, "w1-2-3-8-5-h6-7").is_none());
    assert!(probe_control_key(&item, "w1-2-3-4-5-h6-not-a-time").is_none());
    item.element_ref.element_id = "unbound".into();
    assert!(probe_control_key(&item, "w1-2-3-4-5-h6-7").is_none());
}

#[test]
fn only_the_second_press_on_the_same_list_item_can_follow_selection() {
    let (_, mut before) = drift_at("文档", "ListItem");
    before.element_ref.snapshot_id = "probe".into();
    let mut now = before.clone();
    now.selected = Some(true);
    now.focused = !before.focused;
    assert!(!same_point_before_press(&before, &now, false));
    assert!(same_point_before_press(&before, &now, true));
    now.element_ref.element_id.push('1');
    assert!(!same_point_before_press(&before, &now, true));
    now.element_ref = before.element_ref.clone();
    now.name = "发送".into();
    assert!(!same_point_before_press(&before, &now, true));
}

#[test]
fn single_image_click_can_recheck_one_verified_leaf_after_pixel_check() {
    let step = click();
    let (window, drift) = drift_at("搜索", "Edit");
    let mut expected = drift.clone();
    expected.element_ref.snapshot_id = "probe".into();
    let reads = std::cell::Cell::new(0);
    let actual = point_probe(
        &step,
        &window,
        true,
        |budget| {
            assert!(!budget.is_zero() && budget <= PROBE_BUDGET);
            reads.set(reads.get() + 1);
            match reads.get() {
                1 => Ok(drift.clone()),
                2 => Ok(expected.clone()),
                _ => panic!("不得再次读取"),
            }
        },
        || {
            assert_eq!(reads.get(), 1);
            Ok(())
        },
    );
    assert_eq!(actual, Ok(expected));
    assert_eq!(reads.get(), 2);
}

#[test]
fn recheck_rejects_critical_actions_unusable_evidence_and_other_paths() {
    let step = click();
    for (name, role, expected) in [
        ("确认付款", "Button", "hard_forbidden:"),
        ("发送", "Button", "stale_ref:"),
        ("", "Custom", "stale_ref:"),
        ("继续", "Button", "stale_ref:"),
    ] {
        let (window, item) = drift_at(name, role);
        let result = point_probe(
            &step,
            &window,
            true,
            |_| Ok(item.clone()),
            || panic!("风险或不明对象不得复查放行"),
        );
        assert!(result.unwrap_err().starts_with(expected));
    }

    let (window, item) = drift_at("搜索", "Edit");
    let mut expected_window = click();
    if let Step::Click { expect, .. } = &mut expected_window {
        *expect = Some(ExpectCondition {
            window_focused: Some(window.window_id.clone()),
            ..Default::default()
        });
    }
    for (other, retry) in [(step, false), (enter(), true), (expected_window, true)] {
        assert!(point_probe(
            &other,
            &window,
            retry,
            |_| Ok(item.clone()),
            || { panic!("不属于首轮纯图点击复查") }
        )
        .is_err());
    }
}

#[test]
fn recheck_rejects_changed_pixels_identity_or_repeated_drift() {
    let step = click();
    let (window, drift) = drift_at("搜索", "Edit");
    let mut stable = drift.clone();
    stable.element_ref.snapshot_id = "probe".into();
    let mut elsewhere = stable.clone();
    elsewhere.element_ref.element_id = "unbound-w-other/00000001/00000002".into();
    assert!(point_probe(
        &step,
        &window,
        true,
        |_| Ok(elsewhere.clone()),
        || panic!("探测来自其他窗口，不得复查放行")
    )
    .is_err());
    let reads = std::cell::Cell::new(0);
    let result = point_probe(
        &step,
        &window,
        true,
        |_| {
            reads.set(reads.get() + 1);
            Ok(drift.clone())
        },
        || Err("stale_ref:图点已变".into()),
    );
    assert_eq!(result, Err("stale_ref:图点已变".into()));
    assert_eq!(reads.get(), 1);

    let mut changed_identity = stable.clone();
    changed_identity.element_ref.element_id.push('3');
    let mut moved = stable.clone();
    moved.bounds[0] += 1;
    let mut changed_role = stable;
    changed_role.aria_role = Some("button".into());
    for second in [drift.clone(), changed_identity, moved, changed_role] {
        let mut samples = [drift.clone(), second].into_iter();
        assert!(point_probe(
            &step,
            &window,
            true,
            |_| Ok(samples.next().expect("最多两次读取")),
            || Ok(())
        )
        .is_err());
        assert!(samples.next().is_none());
    }
}

#[test]
fn only_explicit_conversation_metadata_can_bind_a_named_contact() {
    let (mut window, button) = sample("发送", "Button");
    window.title = "小禾的草稿说明".into();
    assert!(action_info(&click(), &window, Some(&button))
        .critical_action
        .unwrap()
        .recipient_or_target
        .is_none());
    window.title = "聊天对象：小禾".into();
    let info = action_info(&click(), &window, Some(&button));
    assert_eq!(info.context.window_title.as_deref(), Some("聊天对象：小禾"));
    assert_eq!(
        info.critical_action.unwrap().recipient_or_target.as_deref(),
        Some("小禾")
    );
    assert_eq!(conversation_partner("收件人：小…"), None);
}

#[test]
fn shift_delete_in_an_editor_is_not_a_file_deletion() {
    let (window, file) = sample("清单", "ListItem");
    let (_, editor) = sample("清单", "Edit");
    let cut = Step::Hotkey {
        target: None,
        keys: vec!["Shift".into(), "Del".into()],
        before: None,
        expect: None,
    };
    let action = action_info(&cut, &window, Some(&file))
        .critical_action
        .unwrap();
    assert_eq!(action.kind, Kind::PermanentDelete);
    assert!(action_info(&cut, &window, Some(&editor))
        .critical_action
        .is_none());
}
