use super::*;
use crate::input::Gesture;

fn center([left, top, width, height]: [i32; 4]) -> Option<[i32; 2]> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some([left.checked_add(width / 2)?, top.checked_add(height / 2)?])
}

fn resolve(known: &Snapshot, target: &ResolvedTarget) -> Result<[i32; 2], ResultStep> {
    let point = match target {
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
    };
    point
        .filter(|point| known.target.hit(*point))
        .ok_or_else(stale)
}

fn element_check(require_focus: bool, before_press: bool) -> &'static str {
    match (require_focus, before_press) {
        (true, _) => "check_focused",
        (false, true) => "check_at",
        (false, false) => "check",
    }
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
            .map_err(reject)?;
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
                if reader.read(reference, true, remaining).is_ok() && known.target.current(false) {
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
            let Ok(at) = resolve(known, target) else {
                return stale();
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
            let Ok(at) = target.as_ref().map(|item| resolve(known, item)).transpose() else {
                return stale();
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
            let (Ok(from), Ok(to)) = (resolve(known, from), resolve(known, to)) else {
                return stale();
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
                Err(reason) => return reject(reason),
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
    let check_picture = |compare| -> Result<(), String> {
        if points.is_empty() {
            return Ok(());
        }
        if !stamp.is_some_and(|start| start.elapsed() < crate::capture::FRAME_LIFETIME) {
            return Err("stale_ref:原始画面已过期".into());
        }
        if compare && !pictures.matches_original(known.epoch, &known.id, &points)? {
            return Err("stale_ref:原图中要操作的位置已经改变".into());
        }
        if points.iter().any(|&point| !known.target.hit(point)) {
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
            reader.control(
                reference,
                (verification, None),
                before,
                None,
                CONTROL_BUDGET,
                &active,
            )?;
        }
        if let Step::Drag {
            to: ResolvedTarget::Element(reference),
            ..
        } = step
        {
            reader.control(
                reference,
                ("check_at", None),
                None,
                None,
                CONTROL_BUDGET,
                &active,
            )?;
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
            let live = reader.probe(point, Duration::from_millis(450))?;
            if !checked.same_control(&live) {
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
        |point| known.target.hit(point),
        before_move,
        before_press,
    ) {
        return reject(reason);
    }
    verify_result(reader, known, primary.as_ref(), expect, step, active)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
