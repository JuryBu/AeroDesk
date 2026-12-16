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
fn point_only_probe_may_lack_a_tree_but_must_not_suppress_protection_or_change() {
    assert_eq!(
        point_probe(Err("unknown:控件读取超时".into())).unwrap(),
        None
    );
    assert!(point_probe(Err("hard_forbidden:密码框".into())).is_err());
    assert!(point_probe(Err("stale_ref:身份已改变".into())).is_err());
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
