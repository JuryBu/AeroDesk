use super::*;
use crate::desktop::intent::tests::{click, enter, sample};

fn fixture() -> (WindowSummary, Vec<UiElementSummary>) {
    let (mut window, mut draft) = sample("演练会话", "Group");
    window.app = "QQ.exe".into();
    window.title = "QQ".into();
    window.bounds = [-900, 50, 1100, 800];
    draft.bounds = [-520, 640, 500, 90];
    draft.editable = true;
    draft.value_preview = Some(String::new());
    let (_, mut title) = sample("演练会话", "Button");
    title.focused = false;
    title.bounds = [-500, 110, 130, 34];
    title.element_ref.element_id = "e3".into();
    let (_, mut send) = sample("发送", "Button");
    send.focused = false;
    send.bounds = [-80, 758, 31, 31];
    send.element_ref.element_id = "e4".into();
    (window, vec![draft, title, send])
}

#[test]
fn linked_group_and_header_required_for_button_and_enter() {
    let (window, items) = fixture();
    let draft = &items[0];
    for activated in [draft, &items[2]] {
        let anchor = header(&window, &items, draft, activated).unwrap();
        assert_eq!(anchor.element_ref, items[1].element_ref);
    }
    let intent = action_info(&enter(), &window, Some(draft))
        .critical_action
        .unwrap();
    assert_eq!(intent.kind, Kind::SendMessage);
    assert_eq!(intent.recipient_or_target, None);
    assert!(action_info(&click(), &window, Some(draft))
        .critical_action
        .is_none());
}

#[test]
fn sidebar_names_body_duplicates_moved_button_and_stale_headers_cannot_bind() {
    let (mut window, mut items) = fixture();
    window.title = "会话：演练会话".into();
    let blocked = |items: &[UiElementSummary]| {
        assert!(header(&window, items, &items[0], &items[2]).is_none());
    };
    let title = items[1].clone();
    items[1].bounds[0] = -800;
    blocked(&items);
    items[1].bounds = [-500, 400, 130, 34];
    blocked(&items);
    items[1] = title.clone();
    items[1].name.push_str("-测试");
    blocked(&items);
    items[1] = title.clone();
    items[1].element_ref.snapshot_id = "s5".into();
    blocked(&items);
    items[1] = title.clone();
    items.push(title);
    blocked(&items);
    items.pop();
    items[2].bounds[0] = -790;
    blocked(&items);
    assert_eq!(
        action_info(&click(), &window, Some(&items[2]))
            .critical_action
            .unwrap()
            .recipient_or_target,
        None
    );
}

#[derive(Default)]
struct Probe {
    stale: bool,
    checks: usize,
    transfer: bool,
    covered: bool,
    center_failure: Option<&'static str>,
}

#[test]
fn transfer_requires_a_unique_live_heading_and_the_transfer_composer() {
    let (mut window, mut elements) = fixture();
    window.app = "CatLink.exe".into();
    window.title = "会话：不能按标题猜".into();
    elements[0].role = "Edit".into();
    elements[0].name = "输入备忘文字，或粘贴图片/拖拽文件实现手机↔电脑双向互传".into();
    elements[1].role = "Text".into();
    elements[1].name = "文件传输助手".into();
    elements[1].aria_role = Some("heading".into());
    elements[2].bounds = [0, 653, 36, 36];
    let target = |items: &[UiElementSummary], activated| {
        transfer_header(&window, items, &items[0], &items[activated])
            .map(|item| item.name.to_owned())
    };
    for activated in [0, 2] {
        assert_eq!(
            target(&elements, activated).as_deref(),
            Some("文件传输助手")
        );
    }
    for keys in [vec!["Enter".into()], vec!["Ctrl".into(), "Enter".into()]] {
        let hotkey = Step::Hotkey {
            keys,
            target: None,
            before: None,
            expect: None,
        };
        let intent = action_info(&hotkey, &window, Some(&elements[0]))
            .critical_action
            .unwrap();
        assert_eq!(intent.kind, Kind::SendMessage);
        assert!(intent.recipient_or_target.is_none());
    }
    let mut altered = elements.clone();
    altered.push(elements[1].clone());
    assert!(target(&altered, 2).is_none());
    altered.pop();
    altered[1].aria_role = None;
    assert!(target(&altered, 2).is_none());
    altered[1] = elements[1].clone();
    altered[1].bounds[0] = -860;
    assert!(target(&altered, 2).is_none());
    altered[1] = elements[1].clone();
    altered[1].name.push_str("副本");
    assert!(target(&altered, 2).is_none());
    elements[0].name = "输入消息（端到端加密）".into();
    assert!(catlink_composer(&window, &elements[0]));
    assert!(target(&elements, 2).is_none());

    // Live CatLink layout regression: 5 composer toolbar icons push the textarea ~300px right of
    // the chat-pane left edge where the `<h1>文件传输助手</h1>` sits, while still excluding left sidebar.
    let mut live_win = window.clone();
    live_win.bounds = [376, 185, 1830, 1170];
    let mut live_draft = elements[0].clone();
    live_draft.name = "输入备忘文字，或粘贴图片/拖拽文件实现手机↔电脑双向互传".into();
    live_draft.bounds = [1309, 1260, 734, 55];
    let mut live_heading = elements[1].clone();
    live_heading.bounds = [1009, 273, 122, 31];
    let mut live_send = elements[2].clone();
    live_send.bounds = [2049, 1266, 44, 43];
    let live_items = vec![live_draft.clone(), live_heading.clone(), live_send.clone()];
    assert_eq!(
        transfer_header(&live_win, &live_items, &live_draft, &live_send)
            .map(|item| item.name.as_str()),
        Some("文件传输助手")
    );
    // Sidebar heading with the same name MUST still be rejected
    let mut sidebar_heading = live_heading;
    sidebar_heading.bounds = [520, 273, 122, 31];
    let sidebar_items = vec![live_draft.clone(), sidebar_heading, live_send.clone()];
    assert!(transfer_header(&live_win, &sidebar_items, &live_draft, &live_send).is_none());
}

impl Accessibility for Probe {
    fn inspect(
        &mut self,
        _: &str,
        _: usize,
        _: Duration,
    ) -> Result<(WindowSummary, Vec<UiElementSummary>, bool), String> {
        unreachable!()
    }
    fn read(&mut self, target: &ElementRef, focused: bool, _: Duration) -> Result<String, String> {
        assert_eq!(target.element_id, "e2");
        assert_eq!(focused, !self.transfer);
        Ok("文本  \n".into())
    }
    fn control(
        &mut self,
        target: &ElementRef,
        action: (&str, Option<&str>),
        _: Option<&BeforeCondition>,
        _: Option<&ExpectCondition>,
        _: Duration,
        active: &dyn Fn() -> bool,
    ) -> Result<Evidence, String> {
        assert!(active());
        if self.center_failure == Some(target.element_id.as_str()) {
            return Err("stale_ref:无法核实控件中心，未按下".into());
        }
        if self.transfer && target.element_id == "e2" {
            assert_eq!(action, ("check_at", None));
            return Ok(Evidence {
                matched: Some(!self.covered),
                ..Default::default()
            });
        }
        assert_eq!(target.element_id, "e3");
        assert_eq!(
            action,
            (
                if self.transfer {
                    "check_heading"
                } else {
                    "check_header"
                },
                None
            )
        );
        self.checks += 1;
        if self.stale {
            return Err("stale_ref:控件已改变".into());
        }
        Ok(Evidence {
            check: Some("uia_target".into()),
            matched: Some(true),
            ..Default::default()
        })
    }
    fn probe(&mut self, _: Option<[i32; 2]>, _: Duration) -> Result<UiElementSummary, String> {
        unreachable!()
    }
    fn reset(&mut self) {}
}

#[test]
fn transfer_preview_can_lose_focus_but_only_the_verified_button_can_send() {
    let (mut window, mut items) = fixture();
    window.app = "CatLink.exe".into();
    items[0].role = "Edit".into();
    items[0].focused = false;
    items[0].name = "发文字或文件...".into();
    items[1].role = "Text".into();
    items[1].name = "文件传输助手".into();
    items[1].aria_role = Some("heading".into());
    items[2].bounds = [0, 653, 36, 36];
    let verify = |reader: &mut Probe, items: &[UiElementSummary], step: &Step| {
        let mut intent = action_info(&click(), &window, Some(&items[2]))
            .critical_action
            .unwrap();
        let result = bind(
            reader,
            &window,
            items,
            &items[2],
            step,
            &mut intent,
            &|| true,
        );
        (result, intent.recipient_or_target)
    };
    let mut reader = Probe {
        transfer: true,
        ..Default::default()
    };
    let (success, recipient) = verify(&mut reader, &items, &click());
    assert!(success.is_ok());
    assert_eq!(recipient.as_deref(), Some("文件传输助手"));
    assert_eq!(reader.checks, 1);
    assert_eq!(verify(&mut reader, &items, &enter()).1, None);
    for (node, label) in [("e2", "输入框"), ("e3", "会话标题")] {
        reader.center_failure = Some(node);
        let (failed, recipient) = verify(&mut reader, &items, &click());
        let reason = failed.unwrap_err();
        assert!(reason.starts_with("stale_ref:") && reason.contains(label));
        assert!(recipient.is_none());
    }
    reader.center_failure = None;
    reader.covered = true;
    let (blocked, recipient) = verify(&mut reader, &items, &click());
    assert!(blocked.is_err() && recipient.is_none());
    reader.covered = false;
    reader.stale = true;
    assert!(verify(&mut reader, &items, &click()).0.is_err());
    reader.stale = false;
    let mut duplicate = items[0].clone();
    duplicate.element_ref.element_id = "another".into();
    items.push(duplicate);
    assert_eq!(verify(&mut reader, &items, &click()).1, None);
    items.pop();
    items[1].name = "同名会话副本".into();
    assert_eq!(verify(&mut reader, &items, &click()).1, None);
}

#[test]
fn anchor_diagnostics_preserve_protection_and_unknown_codes() {
    for reason in ["hard_forbidden:受保护的控件", "unknown:未获结果", "user_control:已接手"] {
        assert_eq!(anchor_failure("原会话标题", reason.into()), reason);
    }
}

#[test]
fn same_window_chat_change_invalidates_checked_send_without_losing_whitespace() {
    let (window, items) = fixture();
    let mut reader = Probe::default();
    let mut intent = action_info(&click(), &window, Some(&items[2]))
        .critical_action
        .unwrap();
    let mut changed = intent.clone();
    bind(
        &mut reader,
        &window,
        &items,
        &items[2],
        &click(),
        &mut intent,
        &|| true,
    )
    .unwrap();
    assert_eq!(intent.recipient_or_target.as_deref(), Some("演练会话"));
    assert_eq!(intent.binding_payload.as_deref(), Some("文本  \n"));
    reader.stale = true;
    assert!(bind(
        &mut reader,
        &window,
        &items,
        &items[2],
        &click(),
        &mut changed,
        &|| true
    )
    .is_err());
    assert_eq!(changed.recipient_or_target, None);
    assert_eq!(reader.checks, 2);
}
