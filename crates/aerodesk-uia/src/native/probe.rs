use super::{
    current_name, editability, element_bounds, label, name_anchored, read_element_states,
    role_name, stale, ui_error, usable, NativeUia, NodeKey, RuntimeId, WindowKey,
};
use aerodesk_protocol::{ElementRef, UiElementSummary};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Accessibility::IUIAutomationElement;

impl NativeUia {
    pub(super) fn verify_center_hit(
        &self,
        snapshot: &super::Snapshot,
        entry: &super::Entry,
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
            let role = role_name(NodeKey::cached(&hit)?.role);
            if !matches!(role, "Text" | "Image") || self.same_element(&hit, &root)? {
                break;
            }
            hit = unsafe { self.walker.GetParentElementBuildCache(&hit, &self.cache) }
                .map_err(|error| ui_error("核对光标下的控件", error))?;
        }
        let reason = match role_name(entry.key.role) {
            "Button" | "Hyperlink" | "ListItem" => "控件中心命中其他控件，未按下。重新观察确认目标无误后，可对支持调用的控件使用 invoke，不要重复点中心",
            _ => "无法核实控件中心的归属，未按下。请重新观察，避开遮挡处",
        };
        Err(stale(reason))
    }

    pub(crate) fn probe(&self, point: Option<[i32; 2]>) -> Result<UiElementSummary, String> {
        let (window, _) = WindowKey::current()?;
        let root = self.root(&window)?;
        let root_id = RuntimeId::get(&root)?;
        let (element, edit_style) = self.hit_target(point, &root, &window)?;
        let key = NodeKey::cached(&element)?;
        let runtime = RuntimeId::get(&element)?;
        let bounds = hit_bounds(&element, point)?;
        let role = role_name(key.role);
        let (editable, focused) = editability(&element, role, edit_style, point.is_none())?;
        let states = read_element_states(&element, role, edit_style)?;
        if point.is_none() && !focused {
            return Err(stale("当前控件未确认聚焦"));
        }
        window.foreground()?;
        let name = if role == "Document" {
            None
        } else {
            Some(current_name(&element)?)
        };
        window.verify()?;
        let root = self.root(&window)?;
        if !self.matches_saved(&root, &root_id)? {
            return Err(stale("探测期间前台窗口 UIA 根节点已换代"));
        }
        let (current, _) = self.hit_target(point, &root, &window)?;
        if !self.matches_saved(&current, &runtime)?
            || NodeKey::cached(&current)? != key
            || hit_bounds(&current, point)? != bounds
        {
            return Err(stale("坐标或焦点对应的控件已改变"));
        }
        if let Some(saved_name) = name
            .as_ref()
            .filter(|_| name_anchored(key.role) || (role == "Group" && editable))
        {
            window.foreground()?;
            if &current_name(&current)? != saved_name {
                return Err(stale("坐标或焦点对应控件的名称已改变"));
            }
        }
        window.foreground()?;
        Ok(UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "probe".into(),
                element_id: "unbound".into(),
            },
            role: role.into(),
            name: name.as_deref().map(label).unwrap_or_default(),
            value_preview: None,
            editable,
            focused,
            enabled: states.enabled,
            selected: states.selected,
            checked: states.checked,
            expanded: states.expanded,
            aria_role: states.aria_role,
            bounds,
        })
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
    use super::inside;

    #[test]
    fn point_matching_uses_physical_bounds_with_exclusive_far_edge() {
        assert!(inside([-20, -10, 20, 10], [-20, -10]));
        assert!(!inside([-20, -10, 20, 10], [0, -10]));
        assert!(inside([i32::MAX - 1, 0, 2, 1], [i32::MAX, 0]));
    }
}
