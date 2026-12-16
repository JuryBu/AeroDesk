use super::*;

fn node(index: usize, role: &str, name: &str) -> UiElementSummary {
    UiElementSummary {
        element_ref: ElementRef {
            snapshot_id: "s1".into(),
            element_id: format!("e{index}"),
        },
        role: role.into(),
        name: name.into(),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [10, 10, 32, 16],
    }
}

#[test]
fn dense_tree_keeps_late_composer_and_header_in_small_response() {
    let mut items: Vec<_> = (0..220)
        .map(|index| node(index, "Button", "另一项"))
        .collect();
    items[96] = node(96, "Button", "演练会话");
    items[197] = node(197, "Group", "演练会话");
    items[197].editable = true;
    items[197].focused = true;
    items[197].value_preview = Some(String::new());
    items[198] = node(198, "Button", "发送");
    let original = serde_json::to_vec(&items).unwrap().len();
    for budget in [8, 24, 96] {
        let mut selected = items.clone();
        assert!(compact(&mut selected, budget));
        assert_eq!(selected.len(), budget);
        assert_eq!(selected[0].value_preview.as_deref(), Some(""));
        assert_eq!(selected[1].name, "发送");
        assert_eq!(selected[2].element_ref.element_id, "e96");
        let size = serde_json::to_vec(&selected).unwrap().len();
        assert!(size < original / 2);
        println!("simulated 220 items utf8={original}, selected={budget} utf8={size}");
    }
}

#[test]
fn empty_chromium_shell_is_rechecked_but_ready_controls_are_not() {
    for class in ["Chrome_WidgetWin_1", "Tauri Window"] {
        assert!(needs_retry(class, &[]));
        assert!(needs_retry(class, &[node(1, "Pane", "")]));
        assert!(!needs_retry(class, &[node(1, "Edit", "")]));
        let mut editor = node(1, "Group", "");
        editor.editable = true;
        assert!(!needs_retry(class, &[editor]));
    }
    assert!(!needs_retry("Notepad", &[]));
}

#[test]
fn high_priority_interactive_controls_do_not_disappear_at_low_detail() {
    let mut named = vec![node(1, "Text", "正文"), node(2, "Button", "工具")];
    assert!(!compact(&mut named, 2));
    assert_eq!(named[0].role, "Button");
    assert!(compact(&mut named, 1));
    assert_eq!(named[0].name, "工具");
}

#[test]
fn compaction_cannot_turn_two_titles_into_a_unique_recipient() {
    let mut editor = node(1, "Group", "演练会话");
    editor.editable = true;
    editor.focused = true;
    editor.bounds = [-600, 500, 430, 105];
    let mut items = vec![editor];
    items.extend((2..8).map(|index| node(index, "Button", "发送")));
    let mut title = node(8, "Button", "演练会话");
    title.bounds = [-585, 50, 75, 32];
    items.push(title.clone());
    assert!(header::identify(&items).is_some());
    title.element_ref.element_id = "e9".into();
    items.push(title);
    let checked_before_limit = header::identify(&items);
    assert!(compact(&mut items, 8));
    assert!(header::identify(&items).is_some());
    assert!(checked_before_limit.is_none());
}

#[test]
fn brief_keeps_composer_context_and_selected_item_over_duplicate_focus_wrappers() {
    let mut items: Vec<_> = (1..=20)
        .map(|index| node(index, "Button", "普通按钮"))
        .collect();
    for index in 21..=26 {
        let mut wrapper = node(index, "Pane", "");
        wrapper.focused = true;
        items.push(wrapper);
    }
    let mut heading = node(27, "Text", "会话标题");
    heading.aria_role = Some("heading".into());
    let mut active = node(28, "ListItem", "当前选项");
    active.selected = Some(true);
    let mut editor = node(29, "Edit", "正文");
    editor.focused = true;
    editor.editable = true;
    editor.value_preview = Some(String::new());
    let mut send = node(30, "Button", "发送");
    send.enabled = Some(false);
    items.extend([heading, active, editor, send]);
    assert!(compact(&mut items, 8));
    assert_eq!(items[0].value_preview.as_deref(), Some(""));
    assert_eq!(items[1].enabled, Some(false));
    assert_eq!(items[2].name, "会话标题");
    assert!(items.iter().any(|item| item.selected == Some(true)));
    assert!(!items.iter().any(|item| item.role == "Pane"));
}

#[test]
fn sole_focused_pane_is_not_discarded_for_regular_buttons() {
    let mut focused = node(2, "Pane", "画布");
    focused.focused = true;
    let mut items = vec![node(1, "Button", "工具"), focused];
    assert!(compact(&mut items, 1));
    assert_eq!(items[0].name, "画布");
}

#[test]
fn early_toolbar_does_not_imply_the_editor_is_ready() {
    let toolbar = node(1, "Button", "窗口设置");
    let mut controls = vec![toolbar];
    assert!(needs_retry("Chrome_WidgetWin_1", &controls));
    let mut editor = node(2, "Group", "演练会话");
    editor.editable = true;
    controls.push(editor);
    assert!(!needs_retry("Chrome_WidgetWin_1", &controls));
}
