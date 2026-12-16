use super::{
    decode_full_text, missing_pattern, read_full_text, stale, ui_error, unknown, NativeUia,
    MAX_TEXT_UNITS,
};
use aerodesk_protocol::{BeforeCondition, ElementRef, Evidence, ExpectCondition};
use std::time::Instant;
use windows::core::{Interface, BSTR};
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationInvokePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, ToggleState, ToggleState_On,
    UIA_InvokePatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
    UIA_PATTERN_ID,
};

#[derive(Clone, Copy)]
enum Action<'a> {
    Check,
    Invoke,
    Select,
    SetValue(&'a str),
}

impl<'a> Action<'a> {
    fn parse(action: &str, value: Option<&'a str>) -> Result<Self, String> {
        match (action, value) {
            ("check" | "check_at" | "check_focused" | "readback" | "readback_value", None) => {
                Ok(Self::Check)
            }
            ("invoke", None) => Ok(Self::Invoke),
            ("select", None) => Ok(Self::Select),
            ("set_value", Some(value))
                if !value.contains('\0')
                    && value.encode_utf16().take(MAX_TEXT_UNITS + 1).count() <= MAX_TEXT_UNITS =>
            {
                Ok(Self::SetValue(value))
            }
            ("set_value", _) => Err(unsupported("set_value 缺少值或值超过可核对长度")),
            _ => Err(unsupported("控件动作或参数不受支持")),
        }
    }
}

enum Prepared {
    Invoke(IUIAutomationInvokePattern),
    Select(IUIAutomationSelectionItemPattern),
    SetValue(IUIAutomationValuePattern, BSTR),
}

impl Prepared {
    fn new(element: &IUIAutomationElement, action: Action<'_>) -> Result<Self, String> {
        if !unsafe { element.CurrentIsEnabled() }
            .map_err(|error| ui_error("核对控件是否启用", error))?
            .as_bool()
        {
            return Err(unsupported("控件未启用"));
        }
        match action {
            Action::Invoke => {
                pattern(element, UIA_InvokePatternId, "InvokePattern").map(Self::Invoke)
            }
            Action::Select => selection_pattern(element).map(Self::Select),
            Action::SetValue(value) => {
                let pattern = value_pattern(element)?;
                if unsafe { pattern.CurrentIsReadOnly() }
                    .map_err(|error| ui_error("核对控件是否只读", error))?
                    .as_bool()
                {
                    return Err(unsupported("控件值是只读的"));
                }
                let input = BSTR::from(value);
                if input.is_empty() && !value.is_empty() {
                    return Err(unsupported("无法构造控件值"));
                }
                Ok(Self::SetValue(pattern, input))
            }
            Action::Check => Err(unsupported("只读核对不执行控件动作")),
        }
    }

    fn execute(self) -> Result<&'static str, String> {
        let (result, check) = unsafe {
            match self {
                Self::Invoke(pattern) => (pattern.Invoke(), "uia_invoke"),
                Self::Select(pattern) => (pattern.Select(), "uia_selection"),
                Self::SetValue(pattern, value) => (pattern.SetValue(&value), "uia_value"),
            }
        };
        result.map(|()| check).map_err(|error| {
            unknown(format!(
                "控件调用返回错误（0x{:08x}），效果未核实",
                error.code().0 as u32
            ))
        })
    }
}

#[derive(Default)]
struct Conditions<'a> {
    equals: Option<&'a str>,
    contains: Option<&'a str>,
    selected: Option<bool>,
}

impl Conditions<'_> {
    fn needs_value(&self) -> bool {
        self.equals.is_some() || self.contains.is_some()
    }

    fn mismatch(&self, observed: &Observed) -> Option<&'static str> {
        let value = observed.value.as_deref();
        if self.equals.is_some_and(|expected| value != Some(expected)) {
            Some("控件值不等于指定内容")
        } else if self
            .contains
            .is_some_and(|expected| !value.is_some_and(|value| value.contains(expected)))
        {
            Some("控件值不包含指定内容")
        } else if self
            .selected
            .is_some_and(|expected| observed.selected != Some(expected))
        {
            Some("控件选中状态不符")
        } else {
            None
        }
    }

    fn verify_invocation(&self, initial: &Observed) -> Result<(), String> {
        if self.mismatch(initial).is_none() {
            return Err(unknown("Invoke 已调用，但没有新满足的控件预期可证明结果"));
        }
        Ok(())
    }
}

struct Observed {
    value: Option<String>,
    selected: Option<bool>,
}

impl Observed {
    fn read(
        element: &IUIAutomationElement,
        needs_value: bool,
        needs_selection: bool,
        value_pattern_only: bool,
    ) -> Result<Self, String> {
        let value = if needs_value && value_pattern_only {
            let pattern = value_pattern(element)?;
            let value =
                unsafe { pattern.CurrentValue() }.map_err(|error| ui_error("读回控件值", error))?;
            Some(decode_full_text(&value)?)
        } else if needs_value {
            Some(read_full_text(element)?)
        } else {
            None
        };
        let selected = if needs_selection {
            Some(read_selected_or_toggled(element)?)
        } else {
            None
        };
        Ok(Self { value, selected })
    }
}

fn needs_original_bounds(action: &str, address_bar: bool, exact_value: bool) -> bool {
    match action {
        "readback" | "readback_value" => false,
        "check_focused" if address_bar && exact_value => false,
        _ => true,
    }
}

fn same_address_row(original: [i32; 4], current: [i32; 4]) -> bool {
    original[1] == current[1]
        && original[3] == current[3]
        && original[2] > 0
        && current[2] > 0
        && original[0].max(current[0])
            < original[0].saturating_add(original[2]).min(current[0].saturating_add(current[2]))
}

impl NativeUia {
    pub(crate) fn control(
        &self,
        target: &ElementRef,
        action: &str,
        value: Option<&str>,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        allow_write: impl FnOnce() -> Result<Instant, String>,
    ) -> Result<Evidence, String> {
        let header_check = action == "check_header";
        let action = if header_check { "check" } else { action };
        let check_at = action == "check_at";
        let check_focused = action == "check_focused";
        let value_readback = action == "readback_value";
        let parsed = Action::parse(action, value)?;
        let (snapshot, entry) = self.resolve(target)?;
        let same_bounds = needs_original_bounds(
            action,
            entry.address_bar,
            before.is_some_and(|condition| condition.value_equals.is_some()),
        );
        let action = parsed;
        let verify = || {
            let current = self.verify_target(snapshot, entry, check_focused, same_bounds)?;
            if check_focused && !same_bounds && !same_address_row(entry.bounds, super::element_bounds(&current)?) {
                entry.revoked.set(true);
                return Err(stale("地址栏位置已改变，请重新观察"));
            }
            Ok(current)
        };
        let current = verify()?;
        if header_check {
            self.check_header(snapshot, target)?;
        }
        let before = before.map_or_else(Conditions::default, |condition| Conditions {
            equals: condition.value_equals.as_deref(),
            contains: condition.value_contains.as_deref(),
            selected: condition.element_selected,
        });
        let mut expected = expect.map_or_else(Conditions::default, |condition| Conditions {
            equals: condition.value_equals.as_deref(),
            contains: condition.value_contains.as_deref(),
            selected: condition.element_selected,
        });
        let check_only = matches!(action, Action::Check);
        let invocation = matches!(action, Action::Invoke);
        let reads_expectation = check_only || invocation;
        let needs_value = before.needs_value() || (reads_expectation && expected.needs_value());
        let needs_selection =
            before.selected.is_some() || (reads_expectation && expected.selected.is_some());
        let initial = Observed::read(&current, needs_value, needs_selection, value_readback)?;
        if let Some(reason) = before.mismatch(&initial) {
            return Err(precondition_failed(reason));
        }
        if check_only {
            if let Some(reason) = expected.mismatch(&initial) {
                if value_readback
                    && expected.equals.is_some()
                    && initial.value.is_some()
                    && initial.value.as_deref() != expected.equals
                    && expected
                        .selected
                        .is_none_or(|selected| initial.selected == Some(selected))
                {
                    verify()?;
                    return Ok(Evidence {
                        check: Some("uia_value_differs".into()),
                        matched: Some(false),
                        ..Evidence::default()
                    });
                }
                return Err(precondition_failed(reason));
            }
            if needs_value || needs_selection {
                verify()?;
            }
            if check_at {
                self.verify_center_hit(snapshot, entry)?;
            }
            return Ok(evidence("uia_target"));
        }
        match action {
            Action::Select if expected.selected == Some(false) => {
                return Err(unsupported("select 的预期不能要求控件未选中"));
            }
            Action::Select => expected.selected = Some(true),
            Action::SetValue(value) => {
                if expected.equals.is_some_and(|target| target != value)
                    || expected.contains.is_some_and(|part| !value.contains(part))
                {
                    return Err(unsupported("要写入的值和核对条件不一致"));
                }
                expected.equals = Some(value);
            }
            _ => {}
        }
        let write = Prepared::new(&current, action)?;
        self.verify_target(snapshot, entry, false, true)?;
        let deadline = allow_write()?;
        if !self.matches_saved(&current, &entry.runtime)? {
            return Err(stale("原控件已改变"));
        }
        snapshot.window.verify()?;
        if Instant::now() >= deadline {
            return Err(unknown("控件写入许可已超时"));
        }
        let check = write.execute()?;
        if invocation && !expected.needs_value() && expected.selected.is_none() {
            return Ok(Evidence {
                check: Some("uia_invoke_submitted".into()),
                ..Evidence::default()
            });
        }
        let current = self
            .verify_target(snapshot, entry, false, false)
            .map_err(after_write)?;
        let actual = Observed::read(
            &current,
            expected.needs_value(),
            expected.selected.is_some(),
            matches!(action, Action::SetValue(_)),
        )
        .map_err(after_write)?;
        self.verify_target(snapshot, entry, false, false)
            .map_err(after_write)?;
        if let Some(reason) = expected.mismatch(&actual) {
            if matches!(action, Action::SetValue(_)) && actual.value.as_deref() != expected.equals {
                return Ok(Evidence {
                    check: Some("uia_value_pending".into()),
                    matched: Some(false),
                    ..Evidence::default()
                });
            }
            return Err(after_write(reason));
        }
        if invocation {
            expected.verify_invocation(&initial)?;
        }
        Ok(evidence(check))
    }
}

fn pattern<Pattern: Interface>(
    element: &IUIAutomationElement,
    id: UIA_PATTERN_ID,
    name: &str,
) -> Result<Pattern, String> {
    unsafe { element.GetCurrentPatternAs::<Pattern>(id) }.map_err(|error| {
        if missing_pattern(&error) {
            unsupported(&format!("控件不支持 {name}"))
        } else {
            ui_error(name, error)
        }
    })
}

fn selection_pattern(
    element: &IUIAutomationElement,
) -> Result<IUIAutomationSelectionItemPattern, String> {
    pattern(element, UIA_SelectionItemPatternId, "SelectionItemPattern")
}

fn toggle_state_is_selected(state: ToggleState) -> bool {
    state == ToggleState_On
}

fn read_selected_or_toggled(element: &IUIAutomationElement) -> Result<bool, String> {
    match unsafe {
        element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
    } {
        Ok(pattern) => Ok(unsafe { pattern.CurrentIsSelected() }
            .map_err(|error| ui_error("读回控件的选中状态", error))?
            .as_bool()),
        Err(error) if missing_pattern(&error) => {
            match unsafe {
                element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            } {
                Ok(toggle) => {
                    let state = unsafe { toggle.CurrentToggleState() }
                        .map_err(|error| ui_error("读回控件的勾选状态", error))?;
                    Ok(toggle_state_is_selected(state))
                }
                Err(toggle_error) if missing_pattern(&toggle_error) => Err(unsupported(
                    "控件不支持 SelectionItemPattern 或 TogglePattern",
                )),
                Err(toggle_error) => Err(ui_error("TogglePattern", toggle_error)),
            }
        }
        Err(error) => Err(ui_error("SelectionItemPattern", error)),
    }
}

fn value_pattern(element: &IUIAutomationElement) -> Result<IUIAutomationValuePattern, String> {
    pattern(element, UIA_ValuePatternId, "ValuePattern")
}

fn evidence(check: &str) -> Evidence {
    Evidence {
        check: Some(check.into()),
        matched: Some(true),
        ..Evidence::default()
    }
}

fn unsupported(reason: &str) -> String {
    format!("unsupported:{reason}")
}

fn precondition_failed(reason: &str) -> String {
    format!("precondition_failed:{reason}")
}

fn after_write(reason: impl AsRef<str>) -> String {
    unknown(format!("控件调用后未能核实效果：{}", reason.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_focused_address_bar_with_exact_value_can_resize_before_a_key() {
        assert!(!needs_original_bounds("check_focused", true, true));
        assert!(needs_original_bounds("check_focused", true, false));
        assert!(needs_original_bounds("check_focused", false, true));
        for action in ["check_at", "check", "set_value", "select", "invoke"] {
            assert!(needs_original_bounds(action, true, true));
        }
    }

    #[test]
    fn address_bar_must_remain_on_the_same_row_and_overlap() {
        let original = [90, 70, 1923, 40];
        assert!(same_address_row(original, [90, 70, 2012, 40]));
        assert!(!same_address_row(original, [90, 71, 2012, 40]));
        assert!(!same_address_row(original, [90, 70, 2012, 41]));
        assert!(!same_address_row(original, [2013, 70, 30, 40]));
    }

    #[test]
    fn conditions_require_each_requested_property_and_preserve_text_exactly() {
        let expected = Conditions {
            equals: Some(" 春天 "),
            contains: Some("春天"),
            selected: Some(false),
        };
        let mut actual = Observed {
            value: Some(" 春天 ".into()),
            selected: None,
        };
        assert!(expected.mismatch(&actual).is_some());
        actual.selected = Some(false);
        assert_eq!(expected.mismatch(&actual), None);
        actual.value = Some("春天".into());
        assert!(expected.mismatch(&actual).is_some());
    }

    #[test]
    fn invocation_needs_more_than_a_postcondition_that_was_already_true() {
        let initial = Observed {
            value: None,
            selected: Some(false),
        };
        let unchanged = Conditions {
            selected: Some(false),
            ..Conditions::default()
        };
        assert!(unchanged
            .verify_invocation(&initial)
            .unwrap_err()
            .starts_with("unknown:"));
        let changed = Conditions {
            selected: Some(true),
            ..Conditions::default()
        };
        assert!(changed.verify_invocation(&initial).is_ok());
    }

    #[test]
    fn toggle_pattern_fallback_maps_only_on_state_to_selected() {
        use windows::Win32::UI::Accessibility::{ToggleState_Indeterminate, ToggleState_Off};
        assert!(toggle_state_is_selected(ToggleState_On));
        assert!(!toggle_state_is_selected(ToggleState_Off));
        assert!(!toggle_state_is_selected(ToggleState_Indeterminate));
    }
}
