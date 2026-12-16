use super::*;
use std::time::{Duration, Instant};

const MAX_DEPTH: usize = 36;
const MAX_VISITS: usize = 480;
const SCAN_BUDGET: Duration = Duration::from_millis(880);

fn is_shell(role: &str) -> bool {
    matches!(role, "Window" | "Group" | "Pane" | "Custom" | "ToolBar")
}

pub(super) fn skip_container(
    element: &IUIAutomationElement,
    role: &str,
    editable: bool,
    focused: bool,
) -> bool {
    if editable || !is_shell(role) {
        return false;
    }
    if role == "Window" {
        return true;
    }
    !focused
        && ![
            UIA_IsInvokePatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_IsKeyboardFocusablePropertyId,
        ]
        .into_iter()
        .any(|property| property_flag(element, property))
}

fn priority(item: &UiElementSummary, editor: Option<&str>, has_focused_control: bool) -> u8 {
    match item.role.as_str() {
        _ if item.editable && item.focused => 0,
        "Button" | "SplitButton" if matches!(item.name.as_str(), "发送" | "发送消息" | "Send") => {
            1
        }
        "Button" | "Text" if Some(item.name.as_str()) == editor => 2,
        _ if item.aria_role.as_deref() == Some("heading") && !item.name.is_empty() => 2,
        "Pane" | "ToolBar" if has_focused_control && passive_wrapper(item) => 8,
        _ if item.focused => 3,
        _ if item.editable => 4,
        _ if item.selected == Some(true) || item.expanded == Some(true) => 4,
        _ if item.checked.is_some()
            || item.aria_role.as_deref().is_some_and(web::is_interactive_aria_role) => 5,
        "Button" | "SplitButton" | "MenuItem" | "CheckBox" | "RadioButton" | "TabItem" => 5,
        "Image" | "Text" | "TitleBar" => 7,
        _ => 6,
    }
}

fn passive_wrapper(item: &UiElementSummary) -> bool {
    item.focused
        && !item.editable
        && item.aria_role.is_none()
        && item.selected.is_none()
        && item.expanded.is_none()
        && item.checked.is_none()
        && item.value_preview.is_none()
        && item.invokable != Some(true)
}

fn compact(items: &mut Vec<UiElementSummary>, limit: usize) -> bool {
    let editor = items
        .iter()
        .find(|item| item.focused && item.editable && !item.name.is_empty())
        .map(|item| item.name.clone());
    let has_focused_control = items.iter().any(|item| {
        item.focused && !matches!(item.role.as_str(), "Pane" | "ToolBar")
    });
    items.sort_by_key(|item| priority(item, editor.as_deref(), has_focused_control));
    let shortened = items.len() > limit;
    items.truncate(limit);
    shortened
}

fn needs_retry(class: &str, items: &[UiElementSummary]) -> bool {
    (class.starts_with("Chrome_WidgetWin_") || class == "Tauri Window")
        && items.len() < 12
        && !items
            .iter()
            .any(|item| item.editable || matches!(item.role.as_str(), "Edit" | "Document"))
}

impl NativeUia {
    pub(super) fn scan(
        &mut self,
        root: &IUIAutomationElement,
        window_summary: &WindowSummary,
        snapshot: &mut Snapshot,
        limit: usize,
    ) -> Result<(Vec<UiElementSummary>, bool), String> {
        if limit == 0 {
            return Ok((Vec::new(), true));
        }
        let browser_mode = web::is_browser_process(&window_summary.app);
        let deadline = Instant::now() + SCAN_BUDGET;
        let mut current = root.clone();
        let mut delays = [45, 100].into_iter().map(Duration::from_millis);
        loop {
            let (mut items, mut truncated, retry_needed) = if browser_mode {
                let (items, truncated, found_document) = self.scan_browser(
                    &current,
                    window_summary.bounds,
                    snapshot,
                    limit,
                    deadline,
                )?;
                let should_retry = !found_document && items.len() < 12;
                (items, truncated, should_retry)
            } else {
                let (items, truncated) = self.collect(&current, snapshot, limit, deadline)?;
                let retry = needs_retry(&snapshot.window.class, &items);
                (items, truncated, retry)
            };
            if retry_needed {
                if let Some(delay) = delays
                    .next()
                    .filter(|delay| Instant::now() + *delay < deadline)
                {
                    snapshot.window.verify()?;
                    std::thread::sleep(delay);
                    snapshot.window.verify()?;
                    current = self.root(&snapshot.window)?;
                    self.check_protection(&current, &snapshot.window, true)?;
                    if !self.matches_saved(&current, &snapshot.root_id)? {
                        return Err(stale("等待控件时窗口根节点已更换"));
                    }
                    snapshot.entries.clear();
                    continue;
                }
                truncated = true;
            }
            if !browser_mode {
                snapshot.header = header::identify(&items);
                truncated |= compact(&mut items, limit);
                let kept: std::collections::HashSet<_> = items
                    .iter()
                    .map(|item| &item.element_ref.element_id)
                    .collect();
                snapshot.entries.retain(|id, _| kept.contains(id));
            }
            return Ok((items, truncated));
        }
    }

    fn collect(
        &mut self,
        root: &IUIAutomationElement,
        new_snapshot: &mut Snapshot,
        limit: usize,
        deadline: Instant,
    ) -> Result<(Vec<UiElementSummary>, bool), String> {
        let mut summaries = Vec::with_capacity(limit);
        let mut truncated = false;
        let mut prioritized_focus = None;
        if limit != 0 {
            if let Ok(focused) = self.focused() {
                if let Ok(edit_style) = self.verify_ancestry(&focused, root, &new_snapshot.window) {
                    match self.summarize(focused.clone(), new_snapshot, edit_style, true) {
                        Ok(Some(summary)) => {
                            summaries.push(summary);
                            prioritized_focus = Some(focused);
                        }
                        Ok(None) => {}
                        Err(_) => truncated = true,
                    }
                }
            }
        }
        let mut queue = VecDeque::from([(root.clone(), 0usize)]);
        let mut visits = 0;
        while let Some((element, depth)) = queue.pop_front() {
            new_snapshot.window.foreground()?;
            if visits >= MAX_VISITS || Instant::now() >= deadline {
                truncated = true;
                break;
            }
            visits += 1;
            if depth != 0 {
                self.enqueue(
                    &mut queue,
                    &element,
                    depth,
                    WalkEdge::Sibling,
                    &mut truncated,
                );
            }
            let edit_style = match self.check_protection(&element, &new_snapshot.window, depth == 0)
            {
                Ok(edit_style) => edit_style,
                Err(error) if error.starts_with("hard_forbidden:") => continue,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            if depth >= MAX_DEPTH {
                if !matches!(self.neighbor(&element, WalkEdge::Child), Ok(None)) {
                    truncated = true;
                }
            } else {
                self.enqueue(
                    &mut queue,
                    &element,
                    depth + 1,
                    WalkEdge::Child,
                    &mut truncated,
                );
            }
            let duplicate = prioritized_focus
                .as_ref()
                .is_some_and(|focused| self.same_element(&element, focused).unwrap_or(false));
            if !duplicate {
                match self.summarize(element, new_snapshot, edit_style, false) {
                    Ok(Some(summary)) => summaries.push(summary),
                    Ok(None) => {}
                    Err(error) if error.starts_with("hard_forbidden:") => {}
                    Err(_) => truncated = true,
                }
            }
        }
        Ok((summaries, truncated))
    }
}

#[cfg(test)]
mod tests;
