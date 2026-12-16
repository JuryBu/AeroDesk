use super::*;
use std::collections::HashSet;
use std::time::Instant;

const BROWSER_PROCESSES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "chromium.exe",
];

const SHALLOW_MAX_DEPTH: usize = 16;
const SHALLOW_MAX_VISITS: usize = 260;
const ADDRESS_BAR_MAX_Y_OFFSET: i32 = 360;
const MAX_TOOLBAR_NODES: usize = 16;
const MAX_ADDRESS_BARS: usize = 2;
const MAX_BROWSER_TABS: usize = 6;
const MAX_SHELL_POPUPS: usize = 4;
const POPUP_MAX_DEPTH: usize = 12;
const POPUP_MAX_VISITS: usize = 48;
const WEB_DOC_MAX_DEPTH: usize = 32;
const WEB_DOC_MAX_VISITS: usize = 420;
const MAX_PLAIN_ANCHOR_TEXTS: usize = 24;
const MAX_PLAIN_IMAGES: usize = 8;

/// 仅对白名单内的真实 Chromium/Edge 浏览器启用零 CDP 网页语义提纯，
/// 避免把同为 `Chrome_WidgetWin_1` 的 QQ、CatLink、VSCode 等 Electron/桌面壳误判为浏览器。
pub(super) fn is_browser_process(process_name: &str) -> bool {
    let base = process_name
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("");
    BROWSER_PROCESSES
        .iter()
        .any(|candidate| base.eq_ignore_ascii_case(candidate))
}

fn mark_address_bar(snapshot: &mut Snapshot, summary: &UiElementSummary) {
    if summary.role != "Edit"
        || !summary.editable
        || summary.enabled == Some(false)
        || summary.aria_role.as_deref() == Some("searchbox")
        || !matches!(
            summary.name.trim().to_ascii_lowercase().as_str(),
            "地址和搜索栏" | "地址栏" | "搜索或输入网址"
                | "address and search bar" | "address bar" | "search or enter web address"
        )
    {
        return;
    }
    if let Some(entry) = snapshot.entries.get_mut(&summary.element_ref.element_id) {
        entry.address_bar = true;
        entry.anchor_name = Some(BSTR::from(summary.name.as_str()));
    }
}

pub(super) fn is_interactive_aria_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "option"
            | "switch"
            | "tab"
            | "combobox"
            | "searchbox"
            | "checkbox"
            | "radio"
            | "textbox"
            | "slider"
            | "spinbutton"
            | "treeitem"
    )
}

fn is_popup_aria_role(role: &str) -> bool {
    matches!(role, "menu" | "dialog" | "alertdialog" | "listbox")
}

fn rects_intersect(a: [i32; 4], b: [i32; 4]) -> bool {
    let [al, at, aw, ah] = a.map(i64::from);
    let [bl, bt, bw, bh] = b.map(i64::from);
    aw > 0
        && ah > 0
        && bw > 0
        && bh > 0
        && al < bl + bw
        && al + aw > bl
        && at < bt + bh
        && at + ah > bt
}

fn rect_intersection(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let [al, at, aw, ah] = a.map(i64::from);
    let [bl, bt, bw, bh] = b.map(i64::from);
    if aw <= 0 || ah <= 0 || bw <= 0 || bh <= 0 {
        return None;
    }
    let left = al.max(bl);
    let top = at.max(bt);
    let right = (al + aw).min(bl + bw);
    let bottom = (at + ah).min(bt + bh);
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some([
        left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width.min(i64::from(i32::MAX)) as i32,
        height.min(i64::from(i32::MAX)) as i32,
    ])
}

fn rect_contains(outer: [i32; 4], inner: [i32; 4]) -> bool {
    let [ol, ot, ow, oh] = outer.map(i64::from);
    let [il, it, iw, ih] = inner.map(i64::from);
    ow > 0
        && oh > 0
        && iw > 0
        && ih > 0
        && il >= ol
        && it >= ot
        && il + iw <= ol + ow
        && it + ih <= ot + oh
}

fn rect_area(bounds: [i32; 4]) -> i64 {
    let [_, _, w, h] = bounds.map(i64::from);
    if w > 0 && h > 0 {
        w.saturating_mul(h)
    } else {
        0
    }
}

fn normalize_match_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(part);
    }
    normalized
}

fn is_meaningful_anchor_text(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

fn is_web_interactive_summary(item: &UiElementSummary) -> bool {
    item.editable
        || item.invokable == Some(true)
        || matches!(
            item.role.as_str(),
            "Button"
                | "SplitButton"
                | "Hyperlink"
                | "Edit"
                | "ComboBox"
                | "MenuItem"
                | "CheckBox"
                | "RadioButton"
                | "TabItem"
                | "ListItem"
                | "TreeItem"
        )
        || item
            .aria_role
            .as_deref()
            .is_some_and(is_interactive_aria_role)
}

fn compute_redundant_mask(items: &[&UiElementSummary]) -> Vec<bool> {
    let interactive_parents: Vec<(usize, String)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_web_interactive_summary(item))
        .map(|(index, item)| (index, normalize_match_text(&item.name)))
        .filter(|(_, name)| !name.is_empty())
        .collect();
    if interactive_parents.is_empty() {
        return vec![false; items.len()];
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            if !matches!(item.role.as_str(), "Text" | "Image")
                || item.focused
                || item.editable
                || item.aria_role.is_some()
                || item.enabled == Some(false)
                || item.value_preview.is_some()
                || item.selected.is_some()
                || item.checked.is_some()
                || item.expanded.is_some()
                || item.invokable == Some(true)
            {
                return false;
            }
            let child_name = normalize_match_text(&item.name);
            if child_name.is_empty() {
                return false;
            }
            interactive_parents.iter().any(|(parent_idx, parent_name)| {
                *parent_idx != index
                    && *parent_name == child_name
                    && rect_contains(items[*parent_idx].bounds, item.bounds)
            })
        })
        .collect()
}

/// 折叠被已输出交互父节点矩形完全包含且重名的子 `Text`/`Image`，保留独立子控件与不同名/外部节点。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn fold_redundant_children(items: Vec<UiElementSummary>) -> Vec<UiElementSummary> {
    let refs: Vec<&UiElementSummary> = items.iter().collect();
    let redundant = compute_redundant_mask(&refs);
    items
        .into_iter()
        .zip(redundant)
        .filter_map(|(item, drop_it)| (!drop_it).then_some(item))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WebSource {
    Focused,
    Popup,
    Document,
    ActionMedia,
    AddressBar,
    BrowserTab,
}

#[derive(Clone)]
struct WebCandidate {
    summary: UiElementSummary,
    source: WebSource,
}

/// 浏览器语义提纯五档优先级：
/// 0 = 聚焦/编辑框；
/// 1 = 弹出 Menu/Dialog/ListBox 子项；
/// 2 = 网页主文档内可交互元素；
/// 3 = 页面标题/锚点文本；
/// 4 = 地址栏与顶部标签。
fn web_priority(candidate: &WebCandidate) -> (u8, u8) {
    let item = &candidate.summary;
    if item.focused {
        return (0, if item.editable { 0 } else { 1 });
    }
    match candidate.source {
        WebSource::Focused => (0, 1),
        WebSource::ActionMedia if item.selected == Some(true) => (1, 2),
        WebSource::ActionMedia => (2, 3),
        WebSource::Popup => {
            if item.editable {
                (0, 2)
            } else if is_web_interactive_summary(item) {
                (1, 0)
            } else {
                (1, 1)
            }
        }
        WebSource::Document => {
            if item.editable {
                (0, 3)
            } else if is_web_interactive_summary(item) {
                let sub = match item.role.as_str() {
                    "Button" | "SplitButton" | "Edit" | "ComboBox" | "MenuItem" => 0,
                    "CheckBox" | "RadioButton" | "TabItem" => 1,
                    "Hyperlink" => 2,
                    _ => 3,
                };
                (2, sub)
            } else if item.aria_role.as_deref() == Some("heading") {
                (3, 0)
            } else if item.role == "Text" {
                (3, 1)
            } else {
                (3, 2)
            }
        }
        WebSource::AddressBar => (4, 0),
        WebSource::BrowserTab => (4, if item.selected == Some(true) { 1 } else { 2 }),
    }
}

fn card_controls(candidates: &[WebCandidate]) -> (HashSet<usize>, HashSet<usize>) {
    let mut cards = HashSet::new();
    let mut helpers = HashSet::new();
    let mut nested = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let item = &candidate.summary;
        if candidate.source != WebSource::Document
            || item.focused
            || item.selected == Some(true)
            || item.enabled == Some(false)
            || !matches!(item.role.as_str(), "Button" | "SplitButton" | "MenuItem" | "Edit")
        {
            continue;
        }
        let area = rect_area(item.bounds);
        if area == 0 {
            continue;
        }
        let parent = candidates.iter().enumerate().filter(|(_, outer)| {
            let main = &outer.summary;
            outer.source == WebSource::Document
                && !main.name.trim().is_empty()
                && !main.editable
                && main.enabled != Some(false)
                && (matches!(main.role.as_str(), "Button" | "Hyperlink")
                    || main.aria_role.as_deref() == Some("button"))
                && rect_area(main.bounds) / 4 >= area
                && rect_contains(main.bounds, item.bounds)
        }).min_by_key(|(_, outer)| rect_area(outer.summary.bounds));
        if let Some((parent_index, _)) = parent {
            nested.push((parent_index, index));
        }
    }
    for &(parent, child) in &nested {
        let main = &candidates[parent].summary;
        let item = &candidates[child].summary;
        let menu = item.expanded.is_some()
            || matches!(item.role.as_str(), "MenuItem" | "SplitButton")
            || item.aria_role.as_deref() == Some("menuitem");
        let paired = nested.iter().any(|&(other_parent, other_child)| {
            let peer = &candidates[other_parent].summary;
            let other = &candidates[other_child].summary;
            parent != other_parent
                && main.role == peer.role
                && main.bounds[2..] == peer.bounds[2..]
                && !rects_intersect(main.bounds, peer.bounds)
                && item.role == other.role
                && (menu || !item.name.trim().is_empty() && item.name == other.name)
        });
        if paired {
            cards.insert(parent);
            helpers.insert(child);
        }
    }
    (cards, helpers)
}

fn compact_web(candidates: Vec<WebCandidate>, limit: usize) -> (Vec<UiElementSummary>, bool) {
    if limit == 0 {
        return (Vec::new(), !candidates.is_empty());
    }
    let refs: Vec<&UiElementSummary> = candidates.iter().map(|c| &c.summary).collect();
    let redundant = compute_redundant_mask(&refs);
    let filtered: Vec<WebCandidate> = candidates
        .into_iter()
        .zip(redundant)
        .filter_map(|(candidate, drop_it)| {
            (!drop_it || candidate.source == WebSource::ActionMedia).then_some(candidate)
        })
        .collect();

    let first_heading = filtered.iter().position(|candidate| {
        candidate.source == WebSource::Document
            && candidate.summary.aria_role.as_deref() == Some("heading")
            && !candidate.summary.name.trim().is_empty()
    });
    let (cards, helpers) = card_controls(&filtered);
    let mut ranked: Vec<_> = filtered.into_iter().enumerate().map(|(index, candidate)| {
        let summary = &candidate.summary;
        let priority = if candidate.source != WebSource::Document || summary.focused {
            web_priority(&candidate)
        } else if first_heading == Some(index) || summary.selected == Some(true) {
            (1, 2)
        } else if cards.contains(&index) {
            (1, 3)
        } else if helpers.contains(&index) {
            (2, 0)
        } else {
            web_priority(&candidate)
        };
        (priority, candidate)
    }).collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    let shortened = ranked.len() > limit;
    if shortened && limit >= 4 {
        if let Some(address) = ranked.iter()
            .position(|(_, candidate)| candidate.source == WebSource::AddressBar)
            .filter(|position| *position >= limit)
        {
            if let Some(replace) = ranked[..limit].iter().rposition(|(rank, _)| {
                *rank >= (1, 3) || *rank == (0, 3)
            }) {
                ranked.swap(replace, address);
                ranked[..limit].sort_by_key(|(rank, _)| *rank);
            }
        }
    }
    ranked.truncate(limit);
    let items = ranked.into_iter().map(|(_, candidate)| candidate.summary).collect();
    (items, shortened)
}

struct ShallowShell {
    largest_doc: Option<(IUIAutomationElement, i64, [i32; 4])>,
    address_bars: Vec<IUIAutomationElement>,
    tabs: Vec<IUIAutomationElement>,
    popups: Vec<IUIAutomationElement>,
}

pub(super) fn has_web_action_pattern(element: &IUIAutomationElement) -> bool {
    [
        UIA_IsInvokePatternAvailablePropertyId,
        UIA_IsSelectionItemPatternAvailablePropertyId,
        UIA_IsTogglePatternAvailablePropertyId,
        UIA_IsExpandCollapsePatternAvailablePropertyId,
    ]
    .into_iter()
    .any(|property| property_flag(element, property))
        || (property_flag(element, UIA_IsValuePatternAvailablePropertyId)
            && read_cached_bool(element, UIA_ValueIsReadOnlyPropertyId) == Ok(Some(false)))
        || property_flag(element, UIA_IsTextEditPatternAvailablePropertyId)
}

fn is_shell_popup_container(
    role: &str,
    raw_aria: Option<&str>,
    depth: usize,
    bounds: [i32; 4],
    window_bounds: [i32; 4],
) -> bool {
    if depth == 0 {
        return false;
    }
    if role == "Menu" || role == "List" || raw_aria.is_some_and(is_popup_aria_role) {
        return true;
    }
    if role == "Window" {
        let win_area = rect_area(window_bounds);
        let area = rect_area(bounds);
        return win_area > 0 && area > 0 && area.saturating_mul(100) < win_area.saturating_mul(92);
    }
    false
}

fn is_doc_popup_container(role: &str, raw_aria: Option<&str>) -> bool {
    role == "Menu" || raw_aria.is_some_and(is_popup_aria_role)
}

fn is_meaningless_web_shell(
    element: &IUIAutomationElement,
    role: &str,
    raw_aria: Option<&str>,
) -> bool {
    if matches!(
        role,
        "Document" | "Window" | "ScrollBar" | "Thumb" | "TitleBar" | "Tab" | "List" | "Menu" | "Tree"
    ) {
        return !raw_aria.is_some_and(is_interactive_aria_role);
    }
    if matches!(role, "Pane" | "Group" | "Custom" | "ToolBar") {
        let focused = read_cached_bool(element, UIA_HasKeyboardFocusPropertyId) == Ok(Some(true));
        if focused || raw_aria.is_some_and(is_interactive_aria_role) || has_web_action_pattern(element)
        {
            return false;
        }
        return true;
    }
    false
}

fn plain_media(role: &str, aria: Option<&str>, in_popup: bool, actionable: impl FnOnce() -> bool) -> bool {
    !in_popup
        && matches!(role, "Text" | "Image")
        && aria != Some("heading")
        && !aria.is_some_and(is_interactive_aria_role)
        && !actionable()
}

fn should_keep_summarized_web_item(summary: &UiElementSummary, source: WebSource) -> bool {
    if source == WebSource::ActionMedia || summary.focused || summary.editable || summary.invokable == Some(true) {
        return true;
    }
    match summary.role.as_str() {
        "Text" => is_meaningful_anchor_text(&summary.name),
        "Image" => !summary.name.trim().is_empty(),
        "ListItem" | "TreeItem" => {
            !summary.name.trim().is_empty()
                || summary.selected.is_some()
                || summary.checked.is_some()
                || summary.expanded.is_some()
                || summary.aria_role.is_some()
                || source == WebSource::Popup
        }
        "Pane" | "Group" | "Custom" | "ToolBar" => {
            !summary.name.trim().is_empty()
                || summary.selected.is_some()
                || summary.checked.is_some()
                || summary.expanded.is_some()
                || summary
                    .aria_role
                    .as_deref()
                    .is_some_and(is_interactive_aria_role)
        }
        _ => true,
    }
}

impl NativeUia {
    pub(super) fn scan_browser(
        &mut self,
        root: &IUIAutomationElement,
        window_bounds: [i32; 4],
        snapshot: &mut Snapshot,
        limit: usize,
        deadline: Instant,
    ) -> Result<(Vec<UiElementSummary>, bool, bool), String> {
        let mut candidates: Vec<WebCandidate> = Vec::with_capacity(limit.saturating_mul(2));
        let mut truncated = false;
        let mut prioritized_focus: Option<IUIAutomationElement> = None;
        let mut focused_doc: Option<(IUIAutomationElement, [i32; 4])> = None;

        if let Ok(focused) = self.focused() {
            if let Ok(edit_style) = self.verify_ancestry(&focused, root, &snapshot.window) {
                focused_doc = self.find_ancestor_document(&focused, root, &snapshot.window, window_bounds);
                match self.summarize(focused.clone(), snapshot, edit_style, true) {
                    Ok(Some(summary)) if summary.role == "Document" && !summary.editable => {
                        snapshot.entries.remove(&summary.element_ref.element_id);
                    }
                    Ok(Some(summary)) => {
                        let source = if summary.role == "Edit"
                            && summary.bounds[1]
                                < window_bounds[1].saturating_add(ADDRESS_BAR_MAX_Y_OFFSET)
                            && focused_doc.is_none()
                        {
                            WebSource::AddressBar
                        } else {
                            WebSource::Focused
                        };
                        candidates.push(WebCandidate { summary, source });
                        prioritized_focus = Some(focused);
                    }
                    Ok(None) => {}
                    Err(_) => truncated = true,
                }
            }
        }

        let shell = self.scan_browser_shell(
            root,
            window_bounds,
            &snapshot.window,
            deadline,
            &mut truncated,
        )?;

        let main_doc = focused_doc.or_else(|| shell.largest_doc.map(|(el, _, bounds)| (el, bounds)));
        let found_document = main_doc.is_some();

        for popup in &shell.popups {
            if Instant::now() >= deadline {
                truncated = true;
                break;
            }
            self.scan_popup_subtree(
                popup,
                window_bounds,
                snapshot,
                prioritized_focus.as_ref(),
                deadline,
                &mut candidates,
                &mut truncated,
            )?;
        }

        if let Some((doc, doc_bounds)) = main_doc {
            let viewport = rect_intersection(doc_bounds, window_bounds).unwrap_or(window_bounds);
            self.scan_web_document(
                &doc,
                viewport,
                window_bounds,
                snapshot,
                prioritized_focus.as_ref(),
                deadline,
                &mut candidates,
                &mut truncated,
            )?;
        }

        for addr in shell.address_bars {
            snapshot.window.foreground()?;
            if Instant::now() >= deadline {
                truncated = true;
                break;
            }
            if prioritized_focus
                .as_ref()
                .is_some_and(|focused| self.same_element(&addr, focused).unwrap_or(false))
            {
                if let Some(candidate) = candidates.first() {
                    if candidate.source == WebSource::AddressBar {
                        mark_address_bar(snapshot, &candidate.summary);
                    }
                }
                continue;
            }
            let edit_style = match self.check_protection(&addr, &snapshot.window, false) {
                Ok(style) => style,
                Err(error) if error.starts_with("hard_forbidden:") => continue,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            let addr_preview = read_text_preview(&addr).ok().flatten();
            match self.summarize(addr, snapshot, edit_style, false) {
                Ok(Some(mut summary)) => {
                    if summary.value_preview.is_none() {
                        summary.value_preview = addr_preview;
                    }
                    mark_address_bar(snapshot, &summary);
                    candidates.push(WebCandidate {
                        summary,
                        source: WebSource::AddressBar,
                    });
                }
                Ok(None) => {}
                Err(error) if error.starts_with("hard_forbidden:") => {}
                Err(_) => truncated = true,
            }
        }

        for tab in shell.tabs {
            snapshot.window.foreground()?;
            if Instant::now() >= deadline {
                truncated = true;
                break;
            }
            if prioritized_focus
                .as_ref()
                .is_some_and(|focused| self.same_element(&tab, focused).unwrap_or(false))
            {
                continue;
            }
            let edit_style = match self.check_protection(&tab, &snapshot.window, false) {
                Ok(style) => style,
                Err(error) if error.starts_with("hard_forbidden:") => continue,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            match self.summarize(tab, snapshot, edit_style, false) {
                Ok(Some(summary)) => candidates.push(WebCandidate {
                    summary,
                    source: WebSource::BrowserTab,
                }),
                Ok(None) => {}
                Err(error) if error.starts_with("hard_forbidden:") => {}
                Err(_) => truncated = true,
            }
        }

        let (items, compacted) = compact_web(candidates, limit);
        truncated |= compacted;
        let kept: HashSet<&str> = items
            .iter()
            .map(|item| item.element_ref.element_id.as_str())
            .collect();
        snapshot.entries.retain(|id, _| kept.contains(id.as_str()));
        Ok((items, truncated, found_document))
    }

    fn find_ancestor_document(
        &self,
        focused: &IUIAutomationElement,
        root: &IUIAutomationElement,
        window: &WindowKey,
        window_bounds: [i32; 4],
    ) -> Option<(IUIAutomationElement, [i32; 4])> {
        let mut current = focused.clone();
        let mut best: Option<(IUIAutomationElement, i64, [i32; 4])> = None;
        for _ in 0..MAX_ANCESTORS {
            if self.same_element(&current, root).unwrap_or(false) {
                break;
            }
            let control_type = unsafe { current.CachedControlType() }.ok();
            if control_type == Some(UIA_DocumentControlTypeId) {
                let offscreen = unsafe { current.CachedIsOffscreen() }
                    .map(|flag| flag.as_bool())
                    .unwrap_or(true);
                if !offscreen {
                    if let Ok(bounds) = element_bounds(&current) {
                        let area = rect_area(bounds);
                        if area > 0
                            && rects_intersect(bounds, window_bounds)
                            && self.check_protection(&current, window, false).is_ok()
                            && best.as_ref().is_none_or(|(_, best_area, _)| area >= *best_area)
                        {
                            best = Some((current.clone(), area, bounds));
                        }
                    }
                }
            }
            let parent = unsafe {
                self.control_walker
                    .GetParentElementBuildCache(&current, &self.cache)
            }
            .or_else(|_| unsafe {
                self.walker
                    .GetParentElementBuildCache(&current, &self.cache)
            });
            match parent {
                Ok(next) => current = next,
                Err(_) => break,
            }
        }
        best.map(|(doc, _, bounds)| (doc, bounds))
    }

    fn scan_browser_shell(
        &self,
        root: &IUIAutomationElement,
        window_bounds: [i32; 4],
        window: &WindowKey,
        deadline: Instant,
        truncated: &mut bool,
    ) -> Result<ShallowShell, String> {
        let mut shell = ShallowShell {
            largest_doc: None,
            address_bars: Vec::with_capacity(MAX_ADDRESS_BARS),
            tabs: Vec::with_capacity(MAX_BROWSER_TABS),
            popups: Vec::with_capacity(MAX_SHELL_POPUPS),
        };
        let addr_limit_y = window_bounds[1].saturating_add(ADDRESS_BAR_MAX_Y_OFFSET);
        let mut queue = VecDeque::from([(root.clone(), 0usize)]);
        let mut visits = 0usize;
        let mut toolbar_buttons_seen = 0usize;

        while let Some((element, depth)) = queue.pop_front() {
            window.foreground()?;
            if visits >= SHALLOW_MAX_VISITS || Instant::now() >= deadline {
                *truncated = true;
                break;
            }
            visits += 1;

            let control_type = match unsafe { element.CachedControlType() } {
                Ok(value) => value,
                Err(_) => {
                    *truncated = true;
                    continue;
                }
            };
            let role = role_name(control_type);

            if depth != 0 {
                // 已集满可见标签或书签/工具栏按钮超过上限后，停止同层兄弟链消耗浅层预算
                let skip_more_tabs =
                    control_type == UIA_TabItemControlTypeId && shell.tabs.len() >= MAX_BROWSER_TABS;
                let skip_more_toolbar_btns =
                    role == "Button" && toolbar_buttons_seen >= MAX_TOOLBAR_NODES;
                if !skip_more_tabs && !skip_more_toolbar_btns {
                    self.enqueue_with(
                        &self.control_walker,
                        &mut queue,
                        &element,
                        depth,
                        WalkEdge::Sibling,
                        truncated,
                    );
                }
            }
            if role == "Button" {
                toolbar_buttons_seen += 1;
            }

            if let Err(error) = self.check_protection(&element, window, depth == 0) {
                if !error.starts_with("hard_forbidden:") {
                    *truncated = true;
                }
                continue;
            }

            let offscreen = unsafe { element.CachedIsOffscreen() }
                .map(|flag| flag.as_bool())
                .unwrap_or(false);
            if depth > 0 && offscreen {
                continue;
            }

            let bounds = element_bounds(&element).unwrap_or([0, 0, 0, 0]);
            let visible_bounds = usable(bounds) && rects_intersect(bounds, window_bounds);

            if control_type == UIA_DocumentControlTypeId {
                if visible_bounds {
                    let area = rect_area(bounds);
                    if shell
                        .largest_doc
                        .as_ref()
                        .is_none_or(|(_, best_area, _)| area > *best_area)
                    {
                        shell.largest_doc = Some((element, area, bounds));
                    }
                }
                // 浅层壳扫描绝不深入 Document 子树，主文档留给后续专门扫描
                continue;
            }

            if control_type == UIA_TabItemControlTypeId {
                if visible_bounds && shell.tabs.len() < MAX_BROWSER_TABS {
                    shell.tabs.push(element);
                }
                // 不深入标签页内部关闭按钮等子节点，保留预算给地址栏、菜单与 Document
                continue;
            }

            if control_type == UIA_EditControlTypeId {
                if visible_bounds
                    && bounds[1] < addr_limit_y
                    && shell.address_bars.len() < MAX_ADDRESS_BARS
                {
                    shell.address_bars.push(element);
                }
                continue;
            }

            let raw_aria = cached_aria_role_lower(&element);
            if visible_bounds
                && is_shell_popup_container(role, raw_aria.as_deref(), depth, bounds, window_bounds)
            {
                if shell.popups.len() < MAX_SHELL_POPUPS
                    && !shell
                        .popups
                        .iter()
                        .any(|existing| self.same_element(existing, &element).unwrap_or(false))
                {
                    shell.popups.push(element);
                }
                continue;
            }

            if role == "Button" {
                // 浏览器壳内按钮（扩展、书签等）无需钻入内部子图标/文本节点，保留预算给主文档与地址栏
                continue;
            }

            if depth < SHALLOW_MAX_DEPTH {
                self.enqueue_with(
                    &self.control_walker,
                    &mut queue,
                    &element,
                    depth + 1,
                    WalkEdge::Child,
                    truncated,
                );
            }
        }

        Ok(shell)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_popup_subtree(
        &mut self,
        popup_root: &IUIAutomationElement,
        window_bounds: [i32; 4],
        snapshot: &mut Snapshot,
        prioritized_focus: Option<&IUIAutomationElement>,
        deadline: Instant,
        candidates: &mut Vec<WebCandidate>,
        truncated: &mut bool,
    ) -> Result<(), String> {
        let mut queue = VecDeque::from([(popup_root.clone(), 0usize)]);
        let mut visits = 0usize;
        while let Some((element, depth)) = queue.pop_front() {
            snapshot.window.foreground()?;
            if visits >= POPUP_MAX_VISITS || Instant::now() >= deadline {
                *truncated = true;
                break;
            }
            visits += 1;
            if depth != 0 {
                self.enqueue_with(
                    &self.control_walker,
                    &mut queue,
                    &element,
                    depth,
                    WalkEdge::Sibling,
                    truncated,
                );
            }
            let edit_style = match self.check_protection(&element, &snapshot.window, false) {
                Ok(style) => style,
                Err(error) if error.starts_with("hard_forbidden:") => continue,
                Err(_) => {
                    *truncated = true;
                    continue;
                }
            };
            let offscreen = unsafe { element.CachedIsOffscreen() }
                .map(|flag| flag.as_bool())
                .unwrap_or(false);
            if offscreen {
                continue;
            }
            let bounds = element_bounds(&element).unwrap_or([0, 0, 0, 0]);
            if usable(bounds) && !rects_intersect(bounds, window_bounds) {
                continue;
            }
            if depth < POPUP_MAX_DEPTH {
                self.enqueue_with(
                    &self.control_walker,
                    &mut queue,
                    &element,
                    depth + 1,
                    WalkEdge::Child,
                    truncated,
                );
            }
            if depth == 0 {
                continue;
            }
            let duplicate = prioritized_focus
                .is_some_and(|focused| self.same_element(&element, focused).unwrap_or(false));
            if duplicate {
                continue;
            }
            let control_type = match unsafe { element.CachedControlType() } {
                Ok(value) => value,
                Err(_) => continue,
            };
            let role = role_name(control_type);
            let raw_aria = cached_aria_role_lower(&element);
            if is_meaningless_web_shell(&element, role, raw_aria.as_deref()) {
                continue;
            }
            match self.summarize(element, snapshot, edit_style, false) {
                Ok(Some(summary)) => {
                    if should_keep_summarized_web_item(&summary, WebSource::Popup) {
                        candidates.push(WebCandidate {
                            summary,
                            source: WebSource::Popup,
                        });
                    } else {
                        snapshot.entries.remove(&summary.element_ref.element_id);
                    }
                }
                Ok(None) => {}
                Err(error) if error.starts_with("hard_forbidden:") => {}
                Err(_) => *truncated = true,
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_web_document(
        &mut self,
        doc_root: &IUIAutomationElement,
        viewport: [i32; 4],
        window_bounds: [i32; 4],
        snapshot: &mut Snapshot,
        prioritized_focus: Option<&IUIAutomationElement>,
        deadline: Instant,
        candidates: &mut Vec<WebCandidate>,
        truncated: &mut bool,
    ) -> Result<(), String> {
        let mut queue: VecDeque<(IUIAutomationElement, usize, bool)> = VecDeque::new();
        let mut popup_queue: VecDeque<(IUIAutomationElement, usize, bool)> = VecDeque::new();
        match self.control_neighbor(doc_root, WalkEdge::Child) {
            Ok(Some(first_child)) => queue.push_back((first_child, 1, false)),
            Ok(None) => return Ok(()),
            Err(_) => {
                *truncated = true;
                return Ok(());
            }
        }
        let mut visits = 0usize;
        let mut plain_texts = 0usize;
        let mut plain_images = 0usize;

        while let Some((element, depth, in_popup)) =
            popup_queue.pop_front().or_else(|| queue.pop_front())
        {
            snapshot.window.foreground()?;
            if visits >= WEB_DOC_MAX_VISITS || Instant::now() >= deadline {
                *truncated = true;
                break;
            }
            visits += 1;

            match self.control_neighbor(&element, WalkEdge::Sibling) {
                Ok(Some(sibling)) => {
                    if in_popup {
                        popup_queue.push_back((sibling, depth, true));
                    } else {
                        queue.push_back((sibling, depth, false));
                    }
                }
                Ok(None) => {}
                Err(_) => *truncated = true,
            }

            let edit_style = match self.check_protection(&element, &snapshot.window, false) {
                Ok(style) => style,
                Err(error) if error.starts_with("hard_forbidden:") => continue,
                Err(_) => {
                    *truncated = true;
                    continue;
                }
            };

            let offscreen = unsafe { element.CachedIsOffscreen() }
                .map(|flag| flag.as_bool())
                .unwrap_or(false);
            if offscreen {
                continue;
            }

            let control_type = match unsafe { element.CachedControlType() } {
                Ok(value) => value,
                Err(_) => {
                    *truncated = true;
                    continue;
                }
            };
            let role = role_name(control_type);
            let raw_aria = cached_aria_role_lower(&element);
            let enters_popup = !in_popup && is_doc_popup_container(role, raw_aria.as_deref());
            let child_in_popup = in_popup || enters_popup;

            let bounds = element_bounds(&element).unwrap_or([0, 0, 0, 0]);
            if usable(bounds) {
                let clip = if child_in_popup { window_bounds } else { viewport };
                if !rects_intersect(bounds, clip) {
                    continue;
                }
            }

            if depth >= WEB_DOC_MAX_DEPTH {
                if !matches!(self.control_neighbor(&element, WalkEdge::Child), Ok(None)) {
                    *truncated = true;
                }
            } else {
                match self.control_neighbor(&element, WalkEdge::Child) {
                    Ok(Some(child)) => {
                        // 网页内嵌弹出菜单/模态框（React/Vue portal 等）整棵子树独立入 popup_queue 优先扫描
                        if child_in_popup {
                            popup_queue.push_back((child, depth + 1, true));
                        } else {
                            queue.push_back((child, depth + 1, false));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => *truncated = true,
                }
            }

            let duplicate = prioritized_focus
                .is_some_and(|focused| self.same_element(&element, focused).unwrap_or(false));
            if duplicate || enters_popup {
                continue;
            }
            if is_meaningless_web_shell(&element, role, raw_aria.as_deref()) {
                continue;
            }
            let plain = plain_media(role, raw_aria.as_deref(), child_in_popup, || {
                property_flag(&element, UIA_HasKeyboardFocusPropertyId)
                    || property_flag(&element, UIA_IsKeyboardFocusablePropertyId)
                    || has_web_action_pattern(&element)
            });
            if plain && ((role == "Text" && plain_texts >= MAX_PLAIN_ANCHOR_TEXTS)
                || (role == "Image" && plain_images >= MAX_PLAIN_IMAGES))
            {
                *truncated = true;
                continue;
            }

            let source = if child_in_popup {
                WebSource::Popup
            } else if !plain && matches!(role, "Text" | "Image") && raw_aria.as_deref() != Some("heading") {
                WebSource::ActionMedia
            } else {
                WebSource::Document
            };
            match self.summarize(element, snapshot, edit_style, false) {
                Ok(Some(summary)) => {
                    if should_keep_summarized_web_item(&summary, source) {
                        if plain && summary.role == "Text" {
                            plain_texts += 1;
                        } else if plain && summary.role == "Image" {
                            plain_images += 1;
                        }
                        candidates.push(WebCandidate { summary, source });
                    } else {
                        snapshot.entries.remove(&summary.element_ref.element_id);
                    }
                }
                Ok(None) => {}
                Err(error) if error.starts_with("hard_forbidden:") => {}
                Err(_) => *truncated = true,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(index: usize, role: &str, name: &str, bounds: [i32; 4]) -> UiElementSummary {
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
            bounds,
        }
    }

    #[test]
    fn browser_whitelist_distinguishes_real_browsers_from_electron_and_im_shells() {
        for browser in [
            "chrome.exe",
            "Chrome.EXE",
            "msedge.exe",
            "MSEdge.exe",
            "brave.exe",
            "vivaldi.exe",
            "opera.exe",
            "chromium.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ] {
            assert!(is_browser_process(browser), "应识别为浏览器: {browser}");
        }
        for non_browser in [
            "QQ.exe",
            "CatLink.exe",
            "Code.exe",
            "electron.exe",
            "msedgewebview2.exe",
            "chrome_proxy.exe",
            "notepad.exe",
            "Chrome_WidgetWin_1",
            "",
        ] {
            assert!(
                !is_browser_process(non_browser),
                "不应误判为浏览器: {non_browser}"
            );
        }
    }

    #[test]
    fn interactive_parent_folds_duplicate_text_and_image_children_while_keeping_distinct_controls()
    {
        let parent_button = sample(1, "Button", "提交", [100, 200, 120, 40]);
        let dup_text = sample(2, "Text", " 提交 ", [112, 210, 60, 20]);
        let dup_image = sample(3, "Image", "提交", [104, 208, 16, 16]);
        let distinct_sub_button = sample(4, "Button", "展开选项", [190, 204, 24, 32]);
        let same_name_sub_checkbox = sample(5, "CheckBox", "提交", [106, 206, 18, 18]);
        let distinct_inner_text = sample(6, "Text", "快捷键 Ctrl+Enter", [110, 224, 90, 14]);
        let outside_same_name_text = sample(7, "Text", "提交", [320, 200, 60, 20]);

        let folded = fold_redundant_children(vec![
            parent_button,
            dup_text,
            dup_image,
            distinct_sub_button,
            same_name_sub_checkbox,
            distinct_inner_text,
            outside_same_name_text,
        ]);
        let kept_ids: Vec<&str> = folded
            .iter()
            .map(|item| item.element_ref.element_id.as_str())
            .collect();
        assert_eq!(kept_ids, vec!["e1", "e4", "e5", "e6", "e7"]);
    }

    #[test]
    fn same_label_does_not_hide_a_heading_disabled_state_or_separate_action() {
        let button = sample(1, "Button", "同一标题", [10, 10, 150, 80]);
        let mut heading = sample(2, "Text", "同一标题", [12, 12, 48, 28]);
        heading.aria_role = Some("heading".into());
        let mut disabled = sample(3, "Image", "同一标题", [20, 14, 18, 18]);
        disabled.enabled = Some(false);
        let mut checked = sample(4, "Text", "同一标题", [25, 20, 44, 24]);
        checked.checked = Some("off".into());
        let other = sample(5, "Button", "同一标题", [10, 98, 150, 80]);
        let mut action = sample(6, "Text", "同一标题", [31, 20, 38, 24]);
        action.invokable = Some(true);
        let kept = fold_redundant_children(vec![button, heading, disabled, checked, other, action]);
        assert_eq!(kept.len(), 6);
    }

    #[test]
    fn focusable_media_keeps_its_own_reference_without_faking_invoke_or_focus() {
        let parent = sample(10, "Button", "选项", [0, 0, 100, 70]);
        let child = sample(11, "Text", "选项", [10, 10, 30, 20]);
        let sibling = sample(12, "Text", "选项", [20, 40, 30, 20]);
        assert!(!plain_media("Text", None, false, || true));
        assert!(should_keep_summarized_web_item(&child, WebSource::ActionMedia));
        let items = vec![
            WebCandidate { summary: parent, source: WebSource::Document },
            WebCandidate { summary: child.clone(), source: WebSource::ActionMedia },
            WebCandidate { summary: sibling, source: WebSource::Document },
        ];
        let (kept, _) = compact_web(items, 8);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1], child);
    }

    #[test]
    fn interaction_and_popup_items_survive_the_decorative_media_limit() {
        for (role, limit) in [("Text", MAX_PLAIN_ANCHOR_TEXTS), ("Image", MAX_PLAIN_IMAGES)] {
            let mut items = Vec::new();
            for index in 0..=limit {
                let mut item = sample(index, role, "正文", [20, 30 * index as i32, 110, 26]);
                item.invokable = Some(index == limit);
                if items.len() >= limit && plain_media(role, None, false, || item.invokable == Some(true)) {
                    continue;
                }
                items.push(WebCandidate { summary: item, source: WebSource::Document });
            }
            let (kept, _) = compact_web(items, 8);
            assert_eq!(kept[0].element_ref.element_id, format!("e{limit}"));
            assert_eq!(kept[0].invokable, Some(true));
            assert!(plain_media(role, None, false, || false));
            assert!(!plain_media(role, Some("button"), false, || false));
            assert!(!plain_media(role, Some("heading"), false, || false));
            assert!(!plain_media(role, None, true, || false));
        }
    }

    #[test]
    fn card_controls_prefer_primary_actions_without_displacing_protected_targets() {
        let mut items = Vec::new();
        for index in 0..3 {
            let left = 240 * index as i32;
            let mut field = sample(10 + index, "Edit", "显示名称", [left + 20, 82, 130, 24]);
            field.editable = true;
            items.push(WebCandidate { summary: field, source: WebSource::Document });
            let mut menu = sample(20 + index, "Button", &format!("选项 {index}"), [left + 160, 85, 30, 30]);
            menu.expanded = Some(false);
            items.push(WebCandidate { summary: menu, source: WebSource::Document });
            let card = sample(30 + index, "Button", &format!("面板 {index}"), [left, 80, 200, 200]);
            items.push(WebCandidate { summary: card, source: WebSource::Document });
        }
        let mut heading = sample(40, "Text", "标题", [10, 40, 120, 25]);
        heading.aria_role = Some("heading".into());
        items.push(WebCandidate { summary: heading, source: WebSource::Document });
        let mut selected = sample(41, "RadioButton", "已选内容", [5, 320, 90, 24]);
        selected.selected = Some(true);
        items.push(WebCandidate { summary: selected, source: WebSource::Document });
        let mut focus = sample(42, "Edit", "关键词", [20, 5, 100, 20]);
        focus.editable = true;
        focus.focused = true;
        items.push(WebCandidate { summary: focus, source: WebSource::Focused });
        items.push(WebCandidate {
            summary: sample(43, "MenuItem", "选择", [5, 40, 100, 24]),
            source: WebSource::Popup,
        });
        items.push(WebCandidate {
            summary: sample(44, "Edit", "地址栏", [80, 0, 500, 24]),
            source: WebSource::AddressBar,
        });
        let (brief, shortened) = compact_web(items.clone(), 8);
        assert!(shortened);
        let ids: Vec<_> = brief.iter().map(|item| item.element_ref.element_id.as_str()).collect();
        assert_eq!(ids, ["e42", "e43", "e40", "e41", "e30", "e31", "e32", "e44"]);
        let (full, shortened) = compact_web(items, 96);
        assert!(!shortened);
        assert_eq!(full.len(), 14);
        assert_eq!(&full[..7], &brief[..7]);
    }

    #[test]
    fn unrelated_edits_and_overlapping_panels_do_not_identify_cards() {
        let mut candidates = Vec::new();
        for index in 0..2 {
            let left = index as i32 * 240;
            let main = sample(index, "Button", "项目", [left, 0, 200, 180]);
            let mut field = sample(index + 2, "Edit", &format!("属性 {index}"), [left, 0, 80, 30]);
            field.editable = true;
            candidates.push(WebCandidate { summary: main, source: WebSource::Document });
            candidates.push(WebCandidate { summary: field, source: WebSource::Document });
        }
        assert!(card_controls(&candidates).0.is_empty());
        candidates[3].summary.name = candidates[1].summary.name.clone();
        candidates[3].summary.focused = true;
        assert!(card_controls(&candidates).0.is_empty());
        candidates[3].summary.focused = false;
        candidates[3].summary.bounds[0] = 450;
        assert!(card_controls(&candidates).0.is_empty());
        candidates[2].summary.bounds[0] = 160;
        candidates[3].summary.bounds[0] = 220;
        assert!(card_controls(&candidates).0.is_empty());
    }

    #[test]
    fn web_compaction_keeps_priority_order_address_bar_and_popup_within_normal_budget() {
        let mut candidates = Vec::new();
        for i in 0..40 {
            candidates.push(WebCandidate {
                summary: sample(
                    100 + i,
                    "Hyperlink",
                    &format!("文章链接 {i}"),
                    [40, 260 + (i as i32) * 28, 280, 24],
                ),
                source: WebSource::Document,
            });
            // 每个链接带一个同位置重名子 Text，应先被折叠掉
            candidates.push(WebCandidate {
                summary: sample(
                    300 + i,
                    "Text",
                    &format!("文章链接 {i}"),
                    [44, 262 + (i as i32) * 28, 240, 20],
                ),
                source: WebSource::Document,
            });
        }
        let mut heading = sample(10, "Text", "今日热门", [40, 180, 200, 32]);
        heading.aria_role = Some("heading".into());
        candidates.push(WebCandidate {
            summary: heading,
            source: WebSource::Document,
        });

        let mut addr = sample(20, "Edit", "地址和搜索栏", [180, 56, 720, 34]);
        addr.editable = true;
        candidates.push(WebCandidate {
            summary: addr,
            source: WebSource::AddressBar,
        });

        let mut tab = sample(21, "TabItem", "GitHub", [40, 8, 180, 34]);
        tab.selected = Some(true);
        candidates.push(WebCandidate {
            summary: tab,
            source: WebSource::BrowserTab,
        });

        let mut popup_item = sample(30, "MenuItem", "新建无痕式窗口", [920, 140, 180, 32]);
        popup_item.aria_role = Some("menuitem".into());
        candidates.push(WebCandidate {
            summary: popup_item,
            source: WebSource::Popup,
        });

        let mut focused_input = sample(40, "Edit", "站内搜索", [300, 200, 260, 34]);
        focused_input.editable = true;
        focused_input.focused = true;
        focused_input.aria_role = Some("searchbox".into());
        candidates.push(WebCandidate {
            summary: focused_input,
            source: WebSource::Focused,
        });

        let (brief, brief_truncated) = compact_web(candidates.clone(), 8);
        assert!(brief_truncated);
        assert_eq!(brief.len(), 8);
        for expected in ["e40", "e30", "e10", "e20"] {
            assert!(brief.iter().any(|item| item.element_ref.element_id == expected));
        }
        let (selected, truncated) = compact_web(candidates, 24);
        assert!(truncated);
        assert_eq!(selected.len(), 24);
        assert_eq!(selected[0].element_ref.element_id, "e40");
        assert_eq!(selected[1].element_ref.element_id, "e30");
        assert!(
            selected.iter().any(|item| item.element_ref.element_id == "e20"),
            "Normal 档截断时不能丢掉地址栏"
        );
        assert!(
            !selected
                .iter()
                .any(|item| item.role == "Text" && item.name.starts_with("文章链接")),
            "重名子 Text 应被完全折叠"
        );
        let json_bytes = serde_json::to_vec(&selected).unwrap().len();
        assert!(
            (1500..=4500).contains(&json_bytes),
            "Normal 档输出应紧凑（当前 {json_bytes} 字节）"
        );
    }
}
