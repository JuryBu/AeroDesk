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
        assert!(focused);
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
        assert_eq!(target.element_id, "e3");
        assert_eq!(action, ("check_header", None));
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
        &mut changed,
        &|| true
    )
    .is_err());
    assert_eq!(changed.recipient_or_target, None);
    assert_eq!(reader.checks, 2);
}
