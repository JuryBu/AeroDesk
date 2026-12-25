use super::*;
use crate::input::Gesture;

fn center([left, top, width, height]: [i32; 4]) -> Option<[i32; 2]> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some([left.checked_add(width / 2)?, top.checked_add(height / 2)?])
}

fn requested_point(known: &Snapshot, target: &ResolvedTarget) -> Option<[i32; 2]> {
    match target {
        ResolvedTarget::Element(reference) => known
            .elements
            .iter()
            .find(|element| element.element_ref == *reference)
            .and_then(|element| center(element.bounds)),
        ResolvedTarget::ScreenPoint(point) if known.has_image(&point.snapshot_id, known.epoch) => {
            Some([point.x, point.y])
        }
        ResolvedTarget::Window { window_id } if window_id == &known.target.window.window_id => {
            center(known.target.window.bounds)
        }
        _ => None,
    }
}

fn resolve(known: &Snapshot, target: &ResolvedTarget) -> Result<[i32; 2], ResultStep> {
    let point = requested_point(known, target).ok_or_else(stale)?;
    if !known.target.hit(point) {
        return Err(explain_blocked(stale(), || known.target.obstruction_at(point)));
    }
    Ok(point)
}

fn explain_blocked(result: ResultStep, find: impl FnOnce() -> Option<String>) -> ResultStep {
    let mut result = result;
    if let ResultStep::StaleRef { reason } | ResultStep::FailedNoEffect { reason } = &mut result {
        if let Some(detail) = find() {
            reason.push_str("。");
            reason.push_str(&detail);
        }
    }
    result
}

fn element_check(require_focus: bool, before_press: bool) -> &'static str {
    match (require_focus, before_press) {
        (true, _) => "check_focused",
        (false, true) => "check_at",
        (false, false) => "check",
    }
}

fn editor_at(item: &UiElementSummary, [horizontal, vertical]: [i32; 2]) -> bool {
    let [left, top, width, height] = item.bounds;
    item.editable
        && item.enabled != Some(false)
        && (0..i64::from(width)).contains(&(i64::from(horizontal) - i64::from(left)))
        && (0..i64::from(height)).contains(&(i64::from(vertical) - i64::from(top)))
}

fn same_focused_editor(
    window: &str,
    point: [i32; 2],
    before: &UiElementSummary,
    after: &UiElementSummary,
    focused: &UiElementSummary,
) -> bool {
    let Some(original) = intent::probe_control_key(before, window) else {
        return false;
    };
    focused.focused
        && [before, after, focused].into_iter().all(|item| {
            item.role == before.role
                && editor_at(item, point)
                && intent::probe_control_key(item, window) == Some(original)
        })
}

fn pixel_focus_result(
    reader: &mut impl Accessibility,
    known: &Snapshot,
    point: [i32; 2],
    before: &UiElementSummary,
    deadline: Instant,
    active: &impl Fn() -> bool,
) -> Option<Target> {
    let window_id = &known.target.window.window_id;
    if !editor_at(before, point) || intent::probe_control_key(before, window_id).is_none() {
        return None;
    }
    let deadline = deadline.min(Instant::now() + Duration::from_millis(300));
    let probe_budget = || {
        let remaining = deadline.saturating_duration_since(Instant::now());
        (!remaining.is_zero() && active() && known.target.hit(point))
            .then_some(remaining.min(intent::PROBE_BUDGET))
    };
    loop {
        let after = reader.probe(Some(point), probe_budget()?).ok()?;
        if !editor_at(&after, point)
            || intent::probe_control_key(&after, window_id) != intent::probe_control_key(before, window_id)
        {
            return None;
        }
        let focused = reader.probe(None, probe_budget()?).ok()?;
        if same_focused_editor(window_id, point, before, &after, &focused) {
            break;
        }
        if !active() || !intent::stable_point(&focused) {
            return None;
        }
        std::thread::sleep(probe_budget()?.min(Duration::from_millis(15)));
    }
    let actual = Target::foreground().ok()?;
    (active()
        && Instant::now() < deadline
        && actual.window.window_id == *window_id
        && actual.current(true)
        && actual.hit(point))
    .then_some(actual)
}

fn validate(
    reader: &mut impl Accessibility,
    known: &Snapshot,
    target: Option<&ResolvedTarget>,
    before: Option<&BeforeCondition>,
    require_focus: bool,
    active: &impl Fn() -> bool,
) -> Result<(), ResultStep> {
    if before
        .and_then(|value| value.window_focused.as_deref())
        .is_some_and(|name| name != known.target.window.window_id || !known.target.window.focused)
    {
        return Err(ResultStep::PreconditionFailed {
            actual_preview: "窗口未聚焦".into(),
        });
    }
    if let Some(ResolvedTarget::Element(reference)) = target {
        let item = known
            .elements
            .iter()
            .find(|item| item.element_ref == *reference)
            .ok_or_else(stale)?;
        if require_focus && !item.focused {
            return Err(stale());
        }
        reader
            .control(
                reference,
                (element_check(require_focus, false), None),
                before,
                None,
                CONTROL_BUDGET,
                &|| active() && known.target.current(false),
            )
            .map_err(reject_inspection)?;
    } else if before.is_some_and(|condition| {
        condition.element_selected.is_some()
            || condition.value_equals.is_some()
            || condition.value_contains.is_some()
    }) {
        return Err(ResultStep::Unsupported {
            reason: "检查控件内容或选中状态需要控件引用".into(),
        });
    }
    Ok(())
}

fn verify_result(
    reader: &mut impl Accessibility,
    known: &mut Snapshot,
    target: Option<&ResolvedTarget>,
    expect: Option<&ExpectCondition>,
    step: &Step,
    active: impl Fn() -> bool,
    checked: &intent::Inspection,
) -> ResultStep {
    let reference = match target {
        Some(ResolvedTarget::Element(reference)) => Some(reference),
        _ => None,
    };
    let expected_window = expect.and_then(|condition| condition.window_focused.as_deref());
    let confirm_focus_change = matches!(
        step,
        Step::Click {
            button: MouseButton::Left,
            count: 1,
            ..
        }
    ) && reference.is_some_and(|reference| {
        known
            .elements
            .iter()
            .any(|item| item.element_ref == *reference && item.editable)
    });
    let deadline = Instant::now() + Duration::from_millis(660);
    while active() && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if window_matches(expected_window) {
            if expect.is_some_and(element_condition) {
                let Some(reference) = reference else {
                    return uncertain();
                };
                match reader.control(
                    reference,
                    ("readback", None),
                    None,
                    expect,
                    remaining,
                    &active,
                ) {
                    Ok(evidence) if evidence.matched == Some(true) => {
                        return ResultStep::Confirmed { evidence }
                    }
                    Err(reason) if reason.starts_with("precondition_failed:") => {}
                    _ => return uncertain(),
                }
            } else if expected_window.is_some_and(|window| window != known.target.window.window_id)
            {
                return ResultStep::Confirmed {
                    evidence: evidence("window_focused"),
                };
            } else if let Some(reference) = reference.filter(|_| confirm_focus_change) {
                let focus_verified = match reader.read(reference, true, remaining) {
                    Ok(_) => true,
                    Err(reason) if reason.starts_with("stale_ref:") => false,
                    Err(_) => return uncertain(),
                };
                if focus_verified && known.target.current(false) {
                    let Ok(actual) = Target::foreground() else {
                        return uncertain();
                    };
                    if actual.window.window_id != known.target.window.window_id
                        || !actual.current(true)
                    {
                        return uncertain();
                    }
                    known.target = actual;
                    for item in &mut known.elements {
                        item.focused = item.element_ref == *reference;
                    }
                    return ResultStep::Confirmed {
                        evidence: evidence("edit_focused"),
                    };
                }
            } else if let (Some(ResolvedTarget::ScreenPoint(point)), Some(editor)) = (
                target.filter(|_| intent::single_pixel_click(step)),
                checked.pointed.as_ref(),
            ) {
                if let Some(actual) =
                    pixel_focus_result(reader, known, [point.x, point.y], editor, deadline, &active)
                {
                    known.target = actual;
                    return ResultStep::Confirmed {
                        evidence: evidence("edit_focused"),
                    };
                }
                return submitted(step.action_name());
            } else {
                return submitted(step.action_name());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    uncertain()
}

pub(super) fn perform(
    reader: &mut impl Accessibility,
    known: &mut Snapshot,
    step: &Step,
    cancel: &AtomicBool,
    active: impl Fn() -> bool,
    checked: &intent::Inspection,
    pictures: &Pictures,
) -> ResultStep {
    let (before, expect) = match step {
        Step::Click { before, expect, .. }
        | Step::Hotkey { before, expect, .. }
        | Step::Scroll { before, expect, .. }
        | Step::Drag { before, expect, .. } => (before.as_ref(), expect.as_ref()),
        _ => {
            return ResultStep::Unsupported {
                reason: "该动作没有键鼠路径".into(),
            }
        }
    };
    let primary = step.primary_target();
    let keyboard = matches!(step, Step::Hotkey { .. });
    if let Err(failure) = validate(reader, known, primary.as_ref(), before, keyboard, &active) {
        return failure;
    }
    if expect.is_some_and(element_condition) && !matches!(primary, Some(ResolvedTarget::Element(_)))
    {
        return ResultStep::Unsupported {
            reason: "核实控件内容或选择结果需要控件引用".into(),
        };
    }
    let action = match step {
        Step::Click {
            target,
            button,
            count,
            ..
        } => {
            if *count > 1 {
                if checked.info.critical_action.is_some() {
                    return ResultStep::Unsupported {
                        reason: "需要单独确认的动作只能单击一次".into(),
                    };
                }
                if !matches!(target, ResolvedTarget::Element(_)) && !checked.has_control() {
                    return ResultStep::Unsupported {
                        reason: "连击需要能逐次复核的控件，请单击或重新获取控件引用".into(),
                    };
                }
            }
            let at = match resolve(known, target) {
                Ok(at) => at,
                Err(reason) => return reason,
            };
            Gesture::Click {
                at,
                button: *button,
                count: *count,
            }
        }
        Step::Hotkey { keys, target, .. } => {
            match target {
                Some(ResolvedTarget::Window { window_id })
                    if window_id != &known.target.window.window_id =>
                {
                    return stale()
                }
                Some(ResolvedTarget::ScreenPoint(point)) => {
                    if !known.has_image(&point.snapshot_id, known.epoch)
                        || !known.target.hit([point.x, point.y])
                    {
                        return stale();
                    }
                    let Ok(focused) = reader.probe(None, Duration::from_millis(450)) else {
                        return stale();
                    };
                    let [left, top, width, height] = focused.bounds;
                    if !point
                        .x
                        .checked_sub(left)
                        .is_some_and(|offset| (0..width).contains(&offset))
                        || !point
                            .y
                            .checked_sub(top)
                            .is_some_and(|offset| (0..height).contains(&offset))
                    {
                        return stale();
                    }
                }
                _ => {}
            }
            Gesture::Hotkey { keys: keys.clone() }
        }
        Step::Scroll {
            target,
            delta_x,
            delta_y,
            ..
        } => {
            let at = match target.as_ref().map(|item| resolve(known, item)).transpose() {
                Ok(at) => at,
                Err(reason) => return reason,
            };
            Gesture::Scroll {
                at,
                delta_x: *delta_x,
                delta_y: *delta_y,
            }
        }
        Step::Drag {
            from,
            to,
            button,
            steps,
            ..
        } => {
            if let Err(failure) = validate(reader, known, Some(to), None, false, &active) {
                return failure;
            }
            let (from, to) = match resolve(known, from)
                .and_then(|start| resolve(known, to).map(|end| (start, end)))
            {
                Ok(pair) => pair,
                Err(reason) => return reason,
            };
            Gesture::Drag {
                from,
                to,
                button: *button,
                steps: *steps,
            }
        }
        _ => return stale(),
    };
    if !active() || !known.target.current(keyboard) {
        return stale();
    }
    if let Some(ResolvedTarget::Element(reference)) = primary.as_ref() {
        if expect.is_some_and(element_condition) {
            match reader.control(
                reference,
                ("check", None),
                None,
                expect,
                CONTROL_BUDGET,
                &active,
            ) {
                Ok(_) => {
                    return ResultStep::PreconditionFailed {
                        actual_preview: "目标已经满足预期，不重复执行".into(),
                    }
                }
                Err(reason) if reason.starts_with("precondition_failed:") => {}
                Err(reason) => return reject_inspection(reason),
            }
        }
    }
    let mut points = Vec::new();
    if let Some(ResolvedTarget::ScreenPoint(point)) = primary.as_ref() {
        points.push([point.x, point.y]);
    }
    if let Step::Drag {
        to: ResolvedTarget::ScreenPoint(point),
        ..
    } = step
    {
        points.push([point.x, point.y]);
    }
    let stamp = known.image_at;
    let obstruction = std::cell::OnceCell::new();
    let hit = |point| {
        let matched = known.target.hit(point);
        if !matched && active() && obstruction.get().is_none() {
            if let Some(hint) = known.target.obstruction_at(point) {
                let _ = obstruction.set(hint);
            }
        }
        matched
    };
    let check_picture = |compare| -> Result<(), String> {
        if points.is_empty() {
            return Ok(());
        }
        if !stamp.is_some_and(|start| start.elapsed() < crate::capture::FRAME_LIFETIME) {
            return Err("stale_ref:原始画面已过期".into());
        }
        if compare {
            let matches = pictures.matches_original(known.epoch, &known.id, &points);
            if matches.as_ref() != Ok(&true) {
                for &point in &points {
                    if !hit(point) {
                        break;
                    }
                }
                return Err(matches.err().unwrap_or_else(|| "stale_ref:原图中要操作的位置已经改变".into()));
            }
        }
        if points.iter().any(|&point| !hit(point)) {
            return Err("stale_ref:原图点位不再命中目标窗口".into());
        }
        Ok(())
    };
    let before_move = || check_picture(true);
    let before_press = |compare_picture: bool| -> Result<(), String> {
        if !active() || !known.target.current(keyboard) {
            return Err("stale_ref:输入前目标或控制已改变".into());
        }
        check_picture(compare_picture)?;
        if !active() {
            return Err("stale_ref:复核期间控制已结束".into());
        }
        if let Some(ResolvedTarget::Element(reference)) = primary.as_ref() {
            let verification = element_check(keyboard, true);
            if !keyboard {
                let point = primary.as_ref().and_then(|item| requested_point(known, item));
                if !point.is_some_and(hit) {
                    return Err("stale_ref:按下前控件中心未命中原窗".into());
                }
            }
            reader
                .control(
                    reference,
                    (verification, None),
                    before,
                    None,
                    CONTROL_BUDGET,
                    &active,
                )
                .map_err(inspection_error)?;
        }
        if let Step::Drag {
            to: ResolvedTarget::Element(reference),
            ..
        } = step
        {
            reader
                .control(
                    reference,
                    ("check_at", None),
                    None,
                    None,
                    CONTROL_BUDGET,
                    &active,
                )
                .map_err(inspection_error)?;
        }
        if keyboard
            || (checked.has_control()
                && matches!(
                    step,
                    Step::Click {
                        target: ResolvedTarget::ScreenPoint(_),
                        ..
                    }
                ))
        {
            let point = if keyboard {
                None
            } else {
                points.first().copied()
            };
            let live = reader
                .probe(point, Duration::from_millis(450))
                .map_err(inspection_error)?;
            if !checked.same_control(&live, !keyboard && !compare_picture) {
                return Err("stale_ref:按下前控件已变化".into());
            }
        }
        check_picture(false)
    };
    if let Err(reason) = input::gesture(
        cancel,
        action,
        &active,
        || known.target.current(keyboard),
        hit,
        before_move,
        before_press,
    ) {
        return explain_blocked(reject(reason), || {
            obstruction.into_inner().filter(|_| active())
        });
    }
    verify_result(
        reader,
        known,
        primary.as_ref(),
        expect,
        step,
        active,
        checked,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obstruction_is_diagnostic_only_and_never_relabels_a_submitted_action() {
        let hidden = || Some("窗口遮挡".to_string());
        assert!(matches!(
            explain_blocked(stale(), hidden),
            ResultStep::StaleRef { reason } if reason.ends_with("。窗口遮挡") && reason.contains("原目标")
        ));
        assert!(matches!(
            explain_blocked(stale(), || None),
            ResultStep::StaleRef { reason } if !reason.contains("窗口遮挡")
        ));
        for outcome in [
            uncertain(),
            submitted("mouse_click"),
            handed_off_before_input(),
            ResultStep::HardForbidden { reason: "受保护".into() },
        ] {
            let original = std::mem::discriminant(&outcome);
            let kept = explain_blocked(outcome, || panic!("不应探测新窗口"));
            assert_eq!(std::mem::discriminant(&kept), original);
        }
    }

    #[test]
    fn keyboard_checks_focus_both_times_while_pointer_requires_a_fresh_hit() {
        assert_eq!(element_check(true, false), "check_focused");
        assert_eq!(element_check(true, true), "check_focused");
        assert_eq!(element_check(false, false), "check");
        assert_eq!(element_check(false, true), "check_at");
    }

    #[test]
    fn center_is_physical_and_rejects_bad_geometry() {
        assert_eq!(center([-500, 64, 121, 31]), Some([-440, 79]));
        assert_eq!(center([i32::MAX, 0, 3, 2]), None);
        assert_eq!(center([0, 0, 0, 10]), None);
    }

    fn editor() -> UiElementSummary {
        UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "probe".into(),
                element_id: "unbound-w500/00000001/00000002".into(),
            },
            role: "Edit".into(),
            name: "搜索".into(),
            value_preview: None,
            editable: true,
            focused: false,
            enabled: Some(true),
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [-20, 5, 40, 24],
        }
    }

    #[test]
    fn pixel_focus_requires_the_same_editor_under_the_point_and_actual_focus() {
        let before = editor();
        let point = [-18, 7];
        let mut after = before.clone();
        after.bounds[2] += 10;
        let mut focused = after.clone();
        focused.name.clear();
        focused.focused = true;
        assert!(same_focused_editor(
            "w500", point, &before, &after, &focused
        ));
        assert!(!same_focused_editor(
            "w501", point, &before, &after, &focused
        ));
        assert!(!same_focused_editor(
            "w500",
            [-20, 29],
            &before,
            &after,
            &focused
        ));

        let mut changed_hit = after.clone();
        changed_hit.element_ref.element_id.push('3');
        assert!(!same_focused_editor(
            "w500",
            point,
            &before,
            &changed_hit,
            &focused
        ));
        changed_hit = after.clone();
        changed_hit.element_ref.snapshot_id = "probe-drift".into();
        assert!(!same_focused_editor(
            "w500",
            point,
            &before,
            &changed_hit,
            &focused
        ));
        let mut changed_focus = focused.clone();
        changed_focus.element_ref.element_id = "unbound-w500/00000003/00000002".into();
        assert!(!same_focused_editor(
            "w500",
            point,
            &before,
            &after,
            &changed_focus
        ));
        focused.focused = false;
        assert!(!same_focused_editor(
            "w500", point, &before, &after, &focused
        ));
    }
}
