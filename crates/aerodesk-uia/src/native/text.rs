use super::*;

fn suffix(text: &str) -> Option<&'static str> {
    ["\r\n", "\r", "\n"]
        .into_iter()
        .find(|end| text.ends_with(end))
}

fn without_proven_marker(mut text: String, empty_end: &str) -> String {
    if suffix(&text) == Some(empty_end) {
        text.truncate(text.len() - empty_end.len());
    }
    text
}

fn logical_text(
    element: &IUIAutomationElement,
    range: &IUIAutomationTextRange,
    text: String,
) -> String {
    if suffix(&text).is_none()
        || unsafe { element.CachedControlType() }.ok() != Some(UIA_GroupControlTypeId)
    {
        return text;
    }
    let end_text = unsafe {
        range.Clone().and_then(|tail| {
            tail.MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                range,
                TextPatternRangeEndpoint_End,
            )?;
            tail.GetText(3)
        })
    };
    match end_text {
        Ok(marker) => without_proven_marker(text, &marker.to_string()),
        Err(_) => text,
    }
}

pub(super) fn preview(element: &IUIAutomationElement) -> Result<Option<String>, String> {
    let result = unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .and_then(|pattern| pattern.DocumentRange())
            .and_then(|range| {
                let value = range.GetText(MAX_PREVIEW_UNITS as i32 + 1)?;
                Ok((range, value))
            })
    };
    match result {
        Ok((_, value)) if value.len() > MAX_PREVIEW_UNITS => {
            Ok(Some(bounded_text(&value, MAX_PREVIEW_UNITS)))
        }
        Ok((range, value)) => {
            let text = decode_full_text(&value)?;
            Ok(Some(logical_text(element, &range, text)))
        }
        Err(error) if error.code() == E_ACCESSDENIED => Err(ui_error("读取控件预览", error)),
        Err(_) => Ok(None),
    }
}

pub(super) fn full(element: &IUIAutomationElement) -> Result<String, String> {
    unsafe {
        match element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            Ok(pattern) => match pattern.CurrentValue() {
                Ok(value) => return decode_full_text(&value),
                Err(error) if missing_pattern(&error) => {}
                Err(error) => return Err(ui_error("读取 ValuePattern 全文", error)),
            },
            Err(error) if missing_pattern(&error) => {}
            Err(error) => return Err(ui_error("获取 ValuePattern", error)),
        }
        let pattern = element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .map_err(|error| text_pattern_error("获取 TextPattern", error))?;
        let range = pattern
            .DocumentRange()
            .map_err(|error| text_pattern_error("获取全文范围", error))?;
        let value = range
            .GetText(MAX_TEXT_UNITS as i32 + 1)
            .map_err(|error| text_pattern_error("读取 TextPattern 全文", error))?;
        let text = decode_full_text(&value)?;
        Ok(logical_text(element, &range, text))
    }
}

fn text_pattern_error(operation: &str, error: Error) -> String {
    if missing_pattern(&error) {
        "unsupported:控件不支持 TextPattern 全文读取".into()
    } else {
        ui_error(operation, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_pattern_absence_does_not_mask_permission_or_target_errors() {
        for (code, prefix) in [
            (E_NOINTERFACE, "unsupported:"),
            (E_ACCESSDENIED, "hard_forbidden:"),
            (HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32), "stale_ref:"),
            (HRESULT(UIA_E_TIMEOUT as i32), "busy:"),
        ] {
            assert!(text_pattern_error("全文读取", Error::from_hresult(code)).starts_with(prefix));
        }
    }

    #[test]
    fn a_collapsed_range_must_reproduce_the_marker_exactly() {
        for marker in ["\r", "\r\n", "\n"] {
            assert_eq!(without_proven_marker(marker.into(), marker), "");
            for real in [" ", "\t", "abc  ", "一行\n二行", "🪟", "一行\r\n"] {
                let with_marker = format!("{real}{marker}");
                assert_eq!(without_proven_marker(with_marker, marker), real);
            }
        }
        for original in [" ", "\t", "\r", "\n", "0\r\n", "正文\u{200b}"] {
            assert_eq!(without_proven_marker(original.into(), ""), original);
        }
        assert_eq!(without_proven_marker("草稿\r\n".into(), "\n"), "草稿\r\n");
    }
}
