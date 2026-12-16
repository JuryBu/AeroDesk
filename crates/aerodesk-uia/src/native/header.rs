use super::*;

pub(super) struct Header {
    title: String,
    editor: String,
}

fn above(editor: [i32; 4], button: [i32; 4]) -> bool {
    let [left, top, width, _] = editor.map(i64::from);
    let [button_left, button_top, button_width, button_height] = button.map(i64::from);
    button_width > 0
        && button_height > 0
        && button_top + button_height <= top
        && button_left >= left
        && button_left + button_width / 2 < left + width
}

pub(super) fn identify(items: &[UiElementSummary]) -> Option<Header> {
    let mut focused = items.iter().filter(|item| item.editable && item.focused);
    let editor = focused.next()?;
    if focused.next().is_some() || editor.role != "Group" || editor.name.is_empty() {
        return None;
    }
    let mut matching = items.iter().filter(|item| {
        item.role == "Button" && item.name == editor.name && above(editor.bounds, item.bounds)
    });
    let title = matching.next()?;
    matching.next().is_none().then(|| Header {
        title: title.element_ref.element_id.clone(),
        editor: editor.element_ref.element_id.clone(),
    })
}

fn unique_heading(entries: &[bool]) -> bool {
    matches!(entries, [true])
}

impl NativeUia {
    fn named_descendants(
        &self,
        window: &WindowKey,
        label: &BSTR,
    ) -> Result<IUIAutomationElementArray, String> {
        let root = self.root(window)?;
        let name = Property(VARIANT::from(label.clone()));
        let failure = |error| ui_error("核对相同名称的会话控件", error);
        unsafe {
            let condition = self
                .automation
                .CreatePropertyCondition(UIA_NamePropertyId, &name.0)
                .map_err(failure)?;
            root.FindAllBuildCache(TreeScope_Descendants, &condition, &self.cache)
                .map_err(failure)
        }
    }

    pub(super) fn check_heading(
        &self,
        snapshot: &Snapshot,
        title: &Entry,
        current: &IUIAutomationElement,
    ) -> Result<(), String> {
        let unmatched = || stale("会话标题缺失、重复或已改变");
        let label = title.anchor_name.as_ref().filter(|name| !name.is_empty()).ok_or_else(unmatched)?;
        if cached_aria_role_lower(current).as_deref() != Some("heading") {
            return Err(unmatched());
        }
        let matches = self.named_descendants(&snapshot.window, label)?;
        let failure = |error| ui_error("核对可见会话标题", error);
        let count = unsafe { matches.Length() }.map_err(failure)?;
        if !(1..=32).contains(&count) {
            return Err(unmatched());
        }
        let mut candidates = Vec::new();
        for index in 0..count {
            snapshot.window.foreground()?;
            let candidate = unsafe { matches.GetElement(index) }.map_err(failure)?;
            if unsafe { candidate.CachedIsOffscreen() }.map_err(failure)?.as_bool()
                || cached_aria_role_lower(&candidate).as_deref() != Some("heading")
            {
                continue;
            }
            candidates.push(self.matches_saved(&candidate, &title.runtime)?);
        }
        if !unique_heading(&candidates) {
            return Err(unmatched());
        }
        self.verify_target(snapshot, title, false, true)?;
        Ok(())
    }

    pub(super) fn check_header(
        &self,
        snapshot: &Snapshot,
        reference: &ElementRef,
    ) -> Result<(), String> {
        let unmatched = || stale("会话标题缺失、重复或已经改变，请重新观察");
        let pair = snapshot.header.as_ref().ok_or_else(unmatched)?;
        if pair.title != reference.element_id {
            return Err(unmatched());
        }
        let editor = snapshot.entries.get(&pair.editor).ok_or_else(unmatched)?;
        let title = snapshot.entries.get(&pair.title).ok_or_else(unmatched)?;
        let label = title.anchor_name.as_ref().ok_or_else(unmatched)?;
        if editor.anchor_name.as_ref() != Some(label) || editor.revoked.get() {
            return Err(unmatched());
        }
        let failure = |error| ui_error("核对相同名称的会话控件", error);
        let matches = self.named_descendants(&snapshot.window, label)?;
        let count = unsafe { matches.Length() }.map_err(failure)?;
        if !(1..=32).contains(&count) {
            return Err(unmatched());
        }
        let mut confirmed = false;
        for index in 0..count {
            snapshot.window.foreground()?;
            let current = unsafe { matches.GetElement(index) }.map_err(failure)?;
            if unsafe { current.CachedControlType() }.map_err(failure)? != UIA_ButtonControlTypeId
                || unsafe { current.CachedIsOffscreen() }
                    .map_err(failure)?
                    .as_bool()
                || !above(editor.bounds, element_bounds(&current)?)
            {
                continue;
            }
            if confirmed || !self.matches_saved(&current, &title.runtime)? {
                return Err(unmatched());
            }
            confirmed = true;
        }
        if !confirmed {
            return Err(unmatched());
        }
        self.verify_target(snapshot, editor, true, false)?;
        self.verify_target(snapshot, title, false, true)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::unique_heading;

    #[test]
    fn heading_requires_the_original_and_no_other_visible_match() {
        assert!(unique_heading(&[true]));
        for candidates in [&[][..], &[false], &[true, false], &[false, true], &[true, true]] {
            assert!(!unique_heading(candidates));
        }
    }
}
