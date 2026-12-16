use super::*;

#[cfg(test)]
mod tests;

pub(super) fn is_qq(window: &WindowSummary) -> bool {
    window.app.eq_ignore_ascii_case("qq.exe") || window.app.eq_ignore_ascii_case("qq")
}

pub(super) fn group_editor(window: &WindowSummary, element: &UiElementSummary) -> bool {
    is_qq(window) && element.role == "Group" && element.editable && element.focused
}

pub(super) fn is_catlink(window: &WindowSummary) -> bool {
    window.app.eq_ignore_ascii_case("catlink.exe") || window.app.eq_ignore_ascii_case("catlink")
}

fn transfer_prompt(label: &str) -> bool {
    matches!(
        label.trim(),
        "输入备忘文字，或粘贴图片/拖拽文件实现手机↔电脑双向互传" | "发文字或文件..."
    )
}

pub(super) fn catlink_composer(window: &WindowSummary, editor: &UiElementSummary) -> bool {
    if !is_catlink(window) || !editor.editable || !editor.focused {
        return false;
    }
    let name = editor.name.trim();
    transfer_prompt(name)
        || name.starts_with("输入消息（")
        || name.starts_with("发消息或 @引用")
        || (name.is_empty()
            && editor.aria_role.as_deref() != Some("searchbox")
            && i64::from(editor.bounds[1])
                > i64::from(window.bounds[1]) + i64::from(window.bounds[3]) / 2)
}

fn transfer_editor(item: &UiElementSummary) -> bool {
    item.role == "Edit"
        && item.editable
        && item.enabled != Some(false)
        && item.aria_role.as_deref() != Some("searchbox")
        && transfer_prompt(&item.name)
}

fn transfer_header<'tree>(
    window: &WindowSummary,
    elements: &'tree [UiElementSummary],
    draft: &UiElementSummary,
    activated: &UiElementSummary,
) -> Option<&'tree UiElementSummary> {
    if !is_catlink(window)
        || !transfer_editor(draft)
        || activated.enabled == Some(false)
        || !inside(window.bounds, draft.bounds)
        || !inside(window.bounds, activated.bounds)
    {
        return None;
    }
    let [left, top, width, height] = window.bounds.map(i64::from);
    let [editor_left, editor_top, editor_width, editor_height] = draft.bounds.map(i64::from);
    if editor_top < top + height / 2 || editor_width < width / 8 {
        return None;
    }
    if activated.editable {
        if !activated.focused || activated.bounds != draft.bounds || activated.name != draft.name {
            return None;
        }
    } else {
        let [button_left, button_top, button_width, button_height] =
            activated.bounds.map(i64::from);
        let middle = button_top + button_height / 2;
        if activated.role != "Button"
            || activated.name.trim() != "发送"
            || button_left + button_width / 2 <= editor_left + editor_width / 2
            || middle < editor_top
            || middle >= editor_top + editor_height
        {
            return None;
        }
    }
    let mut headings = elements.iter().filter(|item| {
        let [title_left, title_top, title_width, title_height] = item.bounds.map(i64::from);
        let middle = title_left + title_width / 2;
        item.aria_role.as_deref() == Some("heading")
            && item.element_ref.snapshot_id == draft.element_ref.snapshot_id
            && inside(window.bounds, item.bounds)
            && title_top + title_height <= top + height / 4
            && middle >= left + width / 4
            && middle >= editor_left - width / 4
            && middle < left + width
    });
    let heading = headings.next()?;
    if headings.next().is_some() || heading.name != "文件传输助手" {
        return None;
    }
    Some(heading)
}

fn inside([left, top, width, height]: [i32; 4], [x0, y0, size_x, size_y]: [i32; 4]) -> bool {
    size_x > 0
        && size_y > 0
        && x0 >= left
        && y0 >= top
        && i64::from(x0) + i64::from(size_x) <= i64::from(left) + i64::from(width)
        && i64::from(y0) + i64::from(size_y) <= i64::from(top) + i64::from(height)
}

fn header<'tree>(
    window: &WindowSummary,
    elements: &'tree [UiElementSummary],
    draft: &UiElementSummary,
    activated: &UiElementSummary,
) -> Option<&'tree UiElementSummary> {
    let name = draft.name.as_str();
    if !group_editor(window, draft)
        || name.trim().is_empty()
        || name.trim() != name
        || name.ends_with('…')
        || name.ends_with("...")
        || name.chars().any(char::is_control)
        || name.encode_utf16().count() >= 256
        || !inside(window.bounds, draft.bounds)
        || !inside(window.bounds, activated.bounds)
    {
        return None;
    }
    let [left, top, width, height] = window.bounds.map(i64::from);
    let [editor_x, editor_y, editor_width, editor_height] = draft.bounds.map(i64::from);
    if editor_y < top + height / 2 || editor_width < width / 6 {
        return None;
    }
    if activated.role == "Group" {
        if activated.name != draft.name || activated.bounds != draft.bounds {
            return None;
        }
    } else {
        let [send_x, send_y, send_width, send_height] = activated.bounds.map(i64::from);
        let mid = send_x + send_width / 2;
        if !matches!(activated.role.as_str(), "Button" | "SplitButton")
            || mid < editor_x
            || mid >= editor_x + editor_width
            || send_y + send_height / 2 < editor_y + editor_height
        {
            return None;
        }
    }
    let mut matches = elements.iter().filter(|item| {
        let [header_x, header_y, header_width, header_height] = item.bounds.map(i64::from);
        item.role == "Button"
            && item.name == name
            && item.element_ref.snapshot_id == draft.element_ref.snapshot_id
            && inside(window.bounds, item.bounds)
            && header_y + header_height <= top + height / 3
            && header_x >= editor_x
            && header_x + header_width / 2 < editor_x + editor_width
            && header_x < left + width
    });
    let candidate = matches.next()?;
    matches.next().is_none().then_some(candidate)
}

fn anchor_failure(label: &str, reason: String) -> String {
    match reason.strip_prefix("stale_ref:") {
        Some(detail) if detail.contains("中心") => {
            format!("stale_ref:未能核实{label}的可见位置，尚未发送。请检查会话画面，不要反复点击发送")
        }
        Some(detail) => format!("stale_ref:{label}复核失败：{detail}"),
        None => reason,
    }
}

pub(super) fn bind(
    reader: &mut impl Accessibility,
    window: &WindowSummary,
    elements: &[UiElementSummary],
    activated: &UiElementSummary,
    step: &Step,
    intent: &mut CriticalActionIntent,
    active: &dyn Fn() -> bool,
) -> Result<(), String> {
    let transfer = is_catlink(window);
    let direct_button = transfer
        && matches!(
            step,
            Step::Invoke { .. }
                | Step::Click {
                    button: MouseButton::Left,
                    count: 1,
                    ..
                }
        )
        && activated.role == "Button"
        && activated.name.trim() == "发送"
        && intent.recipient_or_target.is_none();
    let mut drafts = elements.iter().filter(|item| item.editable && item.focused);
    let mut candidates = elements.iter().filter(|item| transfer_editor(item));
    let transfer_candidate = if direct_button {
        candidates.next()
    } else {
        None
    };
    let draft = if let Some(candidate) = transfer_candidate {
        if candidates.next().is_some() {
            return Ok(());
        }
        candidate
    } else {
        let (Some(focused), None) = (drafts.next(), drafts.next()) else {
            return Ok(());
        };
        focused
    };
    let matched = if transfer && intent.recipient_or_target.is_none() {
        transfer_header(window, elements, draft, activated)
    } else if intent.recipient_or_target.is_none() {
        header(window, elements, draft, activated)
    } else {
        None
    };
    let timeout = Duration::from_millis(450);
    if !draft.focused {
        if !direct_button || matched.is_none() || !active() {
            return Ok(());
        }
        let visible = reader
            .control(
                &draft.element_ref,
                ("check_at", None),
                None,
                None,
                timeout,
                active,
            )
            .map_err(|reason| anchor_failure("原会话输入框", reason))?;
        if visible.matched != Some(true) || !active() {
            return Err("stale_ref:未能核对原会话输入框的可见位置".into());
        }
    }
    let value = match reader.read(&draft.element_ref, draft.focused, timeout) {
        Ok(value) => value,
        Err(reason) if matched.is_some() || reason.starts_with("hard_forbidden:") => {
            return Err(reason);
        }
        Err(_) => return Ok(()),
    };
    if let Some(anchor) = matched {
        let verified = reader
            .control(
                &anchor.element_ref,
                (if transfer { "check_heading" } else { "check_header" }, None),
                None,
                None,
                timeout,
                active,
            )
            .map_err(|reason| anchor_failure("原会话标题", reason))?;
        if verified.matched != Some(true) || !active() {
            return Err("stale_ref:原会话标题无法核实".into());
        }
        intent.recipient_or_target = Some(anchor.name.clone());
    }
    intent
        .summary
        .push_str(&format!("，草稿 {} 字", value.chars().count()));
    intent.binding_payload = Some(value);
    Ok(())
}
