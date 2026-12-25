use super::{
    cached_invokable, current_name, editability, element_bounds, label, name_anchored,
    read_cached_bool, read_element_states, role_name, stale, ui_error, usable, NativeUia, NodeKey,
    RuntimeId, WindowKey,
};
use aerodesk_protocol::{ElementRef, UiElementSummary};
use std::fmt::Write;
use windows::core::BSTR;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, UIA_IsEnabledPropertyId, UIA_IsKeyboardFocusablePropertyId,
};
use windows::Win32::System::Ole::{
    SafeArrayGetElement, SafeArrayGetElemsize, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayGetVartype,
};
use windows::Win32::System::Variant::VT_I4;
use windows::Win32::UI::WindowsAndMessaging::{GetClassLongW, GCW_ATOM};

fn runtime_key(runtime: &RuntimeId) -> Option<String> {
    let mut result = String::new();
    unsafe {
        if SafeArrayGetElemsize(runtime.0) != std::mem::size_of::<i32>() as u32
            || SafeArrayGetVartype(runtime.0).ok()? != VT_I4
        {
            return None;
        }
        let lower = SafeArrayGetLBound(runtime.0, 1).ok()?;
        let upper = SafeArrayGetUBound(runtime.0, 1).ok()?;
        for index in lower..=upper {
            let mut part = 0_i32;
            SafeArrayGetElement(runtime.0, &index, (&mut part as *mut i32).cast()).ok()?;
            write!(result, "{part:08x}").ok()?;
        }
    }
    Some(result)
}

fn probe_key(window: &WindowKey, root: &RuntimeId, element: &RuntimeId) -> Option<String> {
    let root = runtime_key(root)?;
    let element = runtime_key(element)?;
    let class_atom = unsafe { GetClassLongW(window.hwnd, GCW_ATOM) };
    if class_atom == 0 {
        return None;
    }
    Some(format!(
        "unbound-w{:x}-{:x}-{:x}-{:x}-{class_atom:x}/{root}/{element}",
        window.pid, window.hwnd.0 as usize, window.thread, window.started
    ))
}

fn passive_child(role: &str, same_process: bool, actionable: bool, aria: Option<&str>) -> bool {
    same_process
        && matches!(role, "Text" | "Image")
        && !actionable
        && !aria.is_some_and(super::web::is_interactive_aria_role)
}

fn covered_message(invokable: bool) -> &'static str {
    if invokable {
        "中心被其他控件遮挡，未按下。原控件支持 invoke，核对目标后可直接调用它"
    } else {
        "无法核实控件中心，未按下。请用 both 重看控件和画面，选择可见位置"
    }
}

fn verify_probe_identity(
    same_runtime: bool,
    same_node: impl FnOnce() -> Result<bool, String>,
    same_bounds: impl FnOnce() -> Result<bool, String>,
) -> Result<(), String> {
    if !same_runtime {
        return Err(stale("复核时目标控件已换代，请重新观察目标窗口"));
    }
    if !same_node()? {
        return Err(stale("复核时控件所属窗口、类型或标识已改变，请重新观察目标窗口"));
    }
    if !same_bounds()? {
        return Err(stale("复核时控件位置或大小已改变，待界面稳定后重新观察"));
    }
    Ok(())
}

impl NativeUia {
    pub(super) fn verify_center_hit(
        &self,
        snapshot: &super::Snapshot,
        entry: &super::Entry,
        current: &IUIAutomationElement,
    ) -> Result<(), String> {
        let [left, top, width, height] = entry.bounds;
        let point = [
            left.checked_add(width / 2)
                .ok_or_else(|| stale("横坐标溢出"))?,
            top.checked_add(height / 2)
                .ok_or_else(|| stale("纵坐标溢出"))?,
        ];
        let root = self.root(&snapshot.window)?;
        let mut hit = self.probe_element(Some(point))?;
        self.verify_ancestry(&hit, &root, &snapshot.window)?;
        for _ in 0..super::MAX_ANCESTORS {
            if self.matches_saved(&hit, &entry.runtime)? {
                return snapshot.window.foreground();
            }
            let key = NodeKey::cached(&hit)?;
            if self.same_element(&hit, &root)?
                || !passive_child(
                    role_name(key.role),
                    key.pid == entry.key.pid,
                    super::web::has_web_action_pattern(&hit)
                        || super::property_flag(&hit, UIA_IsKeyboardFocusablePropertyId),
                    super::cached_aria_role_lower(&hit).as_deref(),
                )
            {
                break;
            }
            hit_bounds(&hit, Some(point))?;
            hit = unsafe { self.walker.GetParentElementBuildCache(&hit, &self.cache) }
                .map_err(|error| ui_error("核对光标下的控件", error))?;
        }
        let enabled = read_cached_bool(current, UIA_IsEnabledPropertyId)
            .ok()
            .flatten();
        let invokable = cached_invokable(current, enabled) == Ok(Some(true));
        Err(stale(covered_message(invokable)))
    }

    pub(crate) fn probe(&self, point: Option<[i32; 2]>) -> Result<UiElementSummary, String> {
        let (window, _) = WindowKey::current()?;
        let root = self.root(&window)?;
        let root_id = RuntimeId::get(&root)?;
        let (element, edit_style) = self.hit_target(point, &root, &window)?;
        let key = NodeKey::cached(&element)?;
        let runtime = RuntimeId::get(&element)?;
        let (mut summary, name) = probe_summary(&element, &key, edit_style, point)?;
        window.verify()?;
        let root = self.root(&window)?;
        if !self.matches_saved(&root, &root_id)? {
            return Err(stale("探测期间前台窗口 UIA 根节点已换代"));
        }
        let (current, current_style) = self.hit_target(point, &root, &window)?;
        let current_id = RuntimeId::get(&current)?;
        let same_runtime = unsafe { self.automation.CompareRuntimeIds(current_id.0, runtime.0) }
            .map_err(|error| ui_error("比对 UIA 控件身份", error))?
            .as_bool();
        let drift = point.is_some() && !same_runtime;
        verify_probe_identity(
            same_runtime || drift,
            || Ok(NodeKey::cached(&current)? == key),
            || Ok(hit_bounds(&current, point)? == summary.bounds),
        )?;
        if drift {
            let (fresh, fresh_name) = probe_summary(&current, &key, current_style, point)?;
            if !same_point_semantics(&summary, &name, &fresh, &fresh_name) {
                return Err(stale("坐标对应控件的名称或状态已改变"));
            }
            summary.element_ref.snapshot_id = "probe-drift".into();
        } else if let Some(saved_name) = name
            .as_ref()
            .filter(|_| name_anchored(key.role) || (summary.role == "Group" && summary.editable))
        {
            window.foreground()?;
            if &current_name(&current)? != saved_name {
                return Err(stale("坐标或焦点对应控件的名称已改变"));
            }
        }
        if let Some(identity) = probe_key(&window, &root_id, &current_id) {
            summary.element_ref.element_id = identity;
        } else if drift {
            return Err(stale("无法保存待重新核对的控件身份"));
        }
        window.foreground()?;
        Ok(summary)
    }

    fn hit_target(
        &self,
        point: Option<[i32; 2]>,
        root: &IUIAutomationElement,
        window: &WindowKey,
    ) -> Result<(IUIAutomationElement, Option<i32>), String> {
        let leaf = self.probe_element(point)?;
        let style = self.verify_ancestry(&leaf, root, window)?;
        let Some(point) = point else {
            return Ok((leaf, style));
        };
        let mut current = leaf.clone();
        for _ in 0..4 {
            let role = role_name(NodeKey::cached(&current)?.role);
            if !matches!(role, "Text" | "Image") || self.same_element(&current, root)? {
                break;
            }
            hit_bounds(&current, Some(point))?;
            current = unsafe {
                self.walker
                    .GetParentElementBuildCache(&current, &self.cache)
            }
            .map_err(|error| ui_error("复核图标或文字所在按钮", error))?;
            let parent_role = role_name(NodeKey::cached(&current)?.role);
            if matches!(
                parent_role,
                "Button" | "SplitButton" | "MenuItem" | "Hyperlink"
            ) {
                let parent_style = self.verify_ancestry(&current, root, window)?;
                hit_bounds(&current, Some(point))?;
                return Ok((current, parent_style));
            }
        }
        Ok((leaf, style))
    }

    fn probe_element(&self, point: Option<[i32; 2]>) -> Result<IUIAutomationElement, String> {
        match point {
            Some([horizontal, vertical]) => unsafe {
                self.automation.ElementFromPointBuildCache(
                    POINT {
                        x: horizontal,
                        y: vertical,
                    },
                    &self.cache,
                )
            }
            .map_err(|error| ui_error("获取物理坐标下的控件", error)),
            None => self.focused(),
        }
    }
}

fn probe_summary(
    element: &IUIAutomationElement,
    key: &NodeKey,
    edit_style: Option<i32>,
    point: Option<[i32; 2]>,
) -> Result<(UiElementSummary, Option<BSTR>), String> {
    let bounds = hit_bounds(element, point)?;
    let role = role_name(key.role);
    let (editable, focused) = editability(element, role, edit_style, point.is_none())?;
    let states = read_element_states(element, role, edit_style)?;
    let enabled = if point.is_some() {
        read_cached_bool(element, UIA_IsEnabledPropertyId)?.or(states.enabled)
    } else {
        states.enabled
    };
    if point.is_none() && !focused {
        return Err(stale("当前控件未确认聚焦"));
    }
    let name = if role == "Document" {
        None
    } else {
        Some(current_name(element)?)
    };
    Ok((
        UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "probe".into(),
                element_id: "unbound".into(),
            },
            role: role.into(),
            name: name.as_deref().map(label).unwrap_or_default(),
            value_preview: None,
            editable,
            focused,
            enabled,
            selected: states.selected,
            checked: states.checked,
            expanded: states.expanded,
            aria_role: states.aria_role,
            invokable: states.invokable,
            bounds,
        },
        name,
    ))
}

fn same_point_semantics(
    first: &UiElementSummary,
    first_name: &Option<BSTR>,
    next: &UiElementSummary,
    next_name: &Option<BSTR>,
) -> bool {
    first == next && first_name == next_name
}

fn hit_bounds(element: &IUIAutomationElement, point: Option<[i32; 2]>) -> Result<[i32; 4], String> {
    let bounds = element_bounds(element)?;
    if unsafe { element.CachedIsOffscreen() }
        .map_err(|error| ui_error("核对探测控件可见性", error))?
        .as_bool()
        || !usable(bounds)
        || point.is_some_and(|point| !inside(bounds, point))
    {
        return Err(stale("控件不可见或不在探测的物理位置"));
    }
    Ok(bounds)
}

fn inside([left, top, width, height]: [i32; 4], [horizontal, vertical]: [i32; 2]) -> bool {
    let offset_x = i64::from(horizontal) - i64::from(left);
    let offset_y = i64::from(vertical) - i64::from(top);
    (0..i64::from(width)).contains(&offset_x) && (0..i64::from(height)).contains(&offset_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_drift_distinguishes_identity_from_layout_and_keeps_read_errors() {
        let unexpected = || -> Result<bool, String> { panic!("must stop at first difference") };
        let runtime = verify_probe_identity(false, unexpected, unexpected).unwrap_err();
        let node = verify_probe_identity(true, || Ok(false), unexpected).unwrap_err();
        let bounds = verify_probe_identity(true, || Ok(true), || Ok(false)).unwrap_err();
        for (error, reason) in [(runtime, "换代"), (node, "标识"), (bounds, "位置或大小")] {
            assert!(error.starts_with("stale_ref:") && error.contains(reason));
        }
        assert_eq!(
            verify_probe_identity(true, || Err("unavailable".into()), unexpected),
            Err("unavailable".to_string())
        );
        assert!(verify_probe_identity(true, || Ok(true), || Ok(true)).is_ok());
    }

    #[test]
    fn card_hit_cannot_be_inherited_through_an_interactive_or_foreign_child() {
        for role in ["Image", "Text"] {
            assert!(passive_child(role, true, false, None));
            assert!(!passive_child(role, false, false, None));
            assert!(!passive_child(role, true, true, None));
            assert!(!passive_child(role, true, false, Some("link")));
            assert!(!passive_child(role, true, false, Some("button")));
        }
        for role in ["Button", "Custom", "Pane", "MenuItem", "Hyperlink"] {
            assert!(!passive_child(role, true, false, None));
        }
        assert!(covered_message(true).contains("invoke"));
        assert!(!covered_message(false).contains("invoke"));
    }

    #[test]
    fn point_matching_uses_physical_bounds_with_exclusive_far_edge() {
        assert!(inside([-20, -10, 20, 10], [-20, -10]));
        assert!(!inside([-20, -10, 20, 10], [0, -10]));
        assert!(inside([i32::MAX - 1, 0, 2, 1], [i32::MAX, 0]));
    }

    #[test]
    fn leaf_drift_with_changed_raw_name_or_state_does_not_qualify_for_recheck() {
        let first = UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "probe".into(),
                element_id: "unbound".into(),
            },
            role: "Button".into(),
            name: "说明".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: Some(true),
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: Some(true),
            bounds: [0, 0, 10, 10],
        };
        let raw_name = Some(BSTR::from("说明"));
        assert!(same_point_semantics(&first, &raw_name, &first, &raw_name));
        assert!(!same_point_semantics(
            &first,
            &raw_name,
            &first,
            &Some(BSTR::from("发送"))
        ));
        let mut disabled = first.clone();
        disabled.enabled = Some(false);
        assert!(!same_point_semantics(&first, &raw_name, &disabled, &raw_name));
    }
}
