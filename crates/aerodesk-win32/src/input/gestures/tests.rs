use super::*;
use crate::input::parse_hotkey;
use std::cell::{Cell, RefCell};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_KEYBOARD, INPUT_MOUSE, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, VK_K,
    VK_LCONTROL, VK_LSHIFT, VK_RCONTROL,
};

fn run_pointer(
    action: Gesture,
    live: &dyn Fn(bool) -> Result<(), String>,
    hit: &dyn Fn(Point) -> bool,
    cursor: &dyn Fn() -> Result<Point, String>,
    send: &mut dyn FnMut(&[Event]) -> usize,
) -> Result<(), String> {
    let mut sequence = Sequence::new(live, hit, cursor, send);
    let result = pointer::execute(&mut sequence, action, Ok);
    sequence.finish(result)
}

fn chord(tokens: &[&str]) -> Result<keys::Chord, String> {
    let tokens = tokens
        .iter()
        .map(|token| token.to_string())
        .collect::<Vec<_>>();
    keys::Chord::parse(&tokens, parse_hotkey("").unwrap())
}

#[test]
fn only_hover_keeps_the_specific_reason_for_not_pressing() {
    for reason in ["busy:短暂让手", "hard_forbidden:拒绝", "text_limit:超限", "unsupported:无此能力"] {
        for pressed in [false, true] {
            let mut emit = |events: &[Event]| events.len();
            let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &|| Ok([9, 3]), &mut emit);
            sequence.sent = true;
            sequence.sent_action = pressed;
            let error = sequence.finish(Err(reason.into())).unwrap_err();
            assert_eq!(error.starts_with("unknown:"), pressed);
            assert_eq!(error == reason, !pressed);
        }
    }
}

#[test]
fn replacement_after_hover_rejects_the_first_or_second_press_without_clicking_the_replacement() {
    for accepted in 0..=2 {
        let trace = RefCell::new(Vec::new());
        let mut sent = Vec::new();
        let mut emit = |events: &[Event]| {
            trace
                .borrow_mut()
                .push(if matches!(events, [Event::Move(_)]) {
                    "move"
                } else {
                    "click"
                });
            sent.extend_from_slice(events);
            events.len()
        };
        let calls = Cell::new(0);
        let mut before_move = || {
            trace.borrow_mut().push("original");
            Ok(())
        };
        let mut before_press = |compare_picture: bool| {
            let attempt = calls.replace(calls.get() + 1);
            assert_eq!(compare_picture, attempt == 0);
            trace.borrow_mut().push(if compare_picture {
                "visual_and_control"
            } else {
                "control_only"
            });
            if attempt == accepted {
                return Err("stale_ref:悬停后原列表项被替换".into());
            }
            Ok(())
        };
        let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &|| Ok([9, 3]), &mut emit);
        sequence.before_move = Some(&mut before_move);
        sequence.before_press = Some(&mut before_press);
        let click = Gesture::Click {
            at: [9, 3],
            button: MouseButton::Left,
            count: 2,
        };
        let result = pointer::execute(&mut sequence, click, Ok);
        let result = sequence.finish(result);
        let trace = trace.borrow();
        match accepted {
            0 => {
                assert!(result.unwrap_err().starts_with("stale_ref:"));
                assert_eq!(trace.as_slice(), ["original", "move", "visual_and_control"]);
            }
            1 | 2 => {
                if accepted == 1 {
                    assert!(result.unwrap_err().starts_with("unknown:"));
                } else {
                    assert!(result.is_ok());
                }
                let expected = [
                    "original",
                    "move",
                    "visual_and_control",
                    "click",
                    "control_only",
                    "click",
                ];
                assert_eq!(trace.as_slice(), &expected[..4 + accepted]);
            }
            _ => unreachable!(),
        }
        assert_eq!(
            sent.iter()
                .filter(|event| matches!(event, Event::Down(_)))
                .count(),
            accepted
        );
    }
}

#[test]
fn stale_original_prevents_even_the_first_cursor_move() {
    let at = [-27, 13];
    let mut send = |_: &[Event]| -> usize { panic!("旧图不能触发任何输入") };
    let mut before_move = || Err("stale_ref:原始画面与当前画面不合".into());
    let cursor = || Ok(at);
    let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &cursor, &mut send);
    sequence.before_move = Some(&mut before_move);
    let result = pointer::execute(
        &mut sequence,
        Gesture::Click {
            at,
            button: MouseButton::Left,
            count: 1,
        },
        Ok,
    );
    assert!(sequence
        .finish(result)
        .unwrap_err()
        .starts_with("stale_ref:"));
}

#[test]
fn human_takeover_during_any_verification_does_not_send_the_next_event() {
    let at = [-27, 13];
    let press = Press::Button(MouseButton::Left);
    for stop_phase in 0..=2 {
        let stopped = Cell::new(false);
        let live = |_| {
            if stopped.get() {
                Err("真人已接手".into())
            } else {
                Ok(())
            }
        };
        let mut before_move = || {
            if stop_phase == 0 {
                stopped.set(true);
            }
            Ok(())
        };
        let mut before_press = |compare_picture: bool| {
            let press_phase = if compare_picture { 1 } else { 2 };
            if stop_phase == press_phase {
                stopped.set(true);
            }
            Ok(())
        };
        let mut sent = Vec::new();
        let mut emit = |events: &[Event]| {
            sent.extend_from_slice(events);
            events.len()
        };
        let cursor = || Ok(at);
        let mut sequence = Sequence::new(&live, &|_| true, &cursor, &mut emit);
        sequence.before_move = Some(&mut before_move);
        sequence.before_press = Some(&mut before_press);
        let result = pointer::execute(
            &mut sequence,
            Gesture::Click {
                at,
                button: MouseButton::Left,
                count: 2,
            },
            Ok,
        );
        assert!(sequence.finish(result).unwrap_err().contains("真人已接手"));
        let expected = [Event::Move(at), Event::Down(press), Event::Up(press)];
        assert_eq!(sent.as_slice(), &expected[..[0, 1, 3][stop_phase]]);
    }
}

#[test]
fn overlay_covering_a_negative_point_after_verification_stops_the_press() {
    let at = [-27, -13];
    let covered = Cell::new(false);
    let hit = |point| point == at && !covered.get();
    let cursor = || Ok(at);
    let mut before_press = |compare_picture: bool| {
        assert!(compare_picture);
        covered.set(true);
        Ok(())
    };
    let mut sent = Vec::new();
    let mut emit = |events: &[Event]| {
        sent.extend_from_slice(events);
        events.len()
    };
    let mut sequence = Sequence::new(&|_| Ok(()), &hit, &cursor, &mut emit);
    sequence.before_press = Some(&mut before_press);
    let result = pointer::execute(
        &mut sequence,
        Gesture::Click {
            at,
            button: MouseButton::Left,
            count: 1,
        },
        Ok,
    );
    assert!(sequence.finish(result).unwrap_err().contains("目标已变化"));
    assert_eq!(sent, [Event::Move(at)]);
}

#[test]
fn every_wheel_segment_checks_the_target_without_repeating_an_accepted_segment() {
    let at = [-120, 250];
    let comparisons = Cell::new(0);
    let moves = Cell::new(0);
    let mut before_move = || {
        moves.set(moves.get() + 1);
        Ok(())
    };
    let mut before_press = |compare_picture: bool| {
        assert!(compare_picture);
        if comparisons.replace(comparisons.get() + 1) == 0 {
            Ok(())
        } else {
            Err("stale_ref:滚动后原目标已改变".into())
        }
    };
    let mut sent = Vec::new();
    let mut emit = |events: &[Event]| {
        sent.extend_from_slice(events);
        events.len()
    };
    let hit = |point| point == at;
    let cursor = || Ok(at);
    let mut sequence = Sequence::new(&|_| Ok(()), &hit, &cursor, &mut emit);
    sequence.before_move = Some(&mut before_move);
    sequence.before_press = Some(&mut before_press);
    let result = pointer::execute(
        &mut sequence,
        Gesture::Scroll {
            at: Some(at),
            delta_x: 120,
            delta_y: -240,
        },
        Ok,
    );
    assert!(sequence.finish(result).unwrap_err().starts_with("unknown:"));
    assert_eq!(sent, [Event::Move(at), Event::Vertical(-240)]);
    assert_eq!(moves.get(), 1);
    assert_eq!(comparisons.get(), 2);
}

#[test]
fn focus_switch_after_primary_keeps_release_and_verification_reachable() {
    let chord = chord(&["Ctrl", "K"]).unwrap();
    let focused = Cell::new(true);
    let mut sent = Vec::new();
    let mut emit = |events: &[Event]| {
        sent.extend_from_slice(events);
        if events.contains(&Event::Down(Press::Key(VK_K))) {
            focused.set(false);
        }
        events.len()
    };
    let current = || focused.get();
    let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &|| Ok([0, 0]), &mut emit);
    sequence.target = Some(&current);
    let result = chord.execute(&mut sequence);
    assert!(sequence.finish(result).is_ok());
    assert!(!focused.get());
    assert_eq!(sent.last(), Some(&Event::Up(Press::Key(VK_LCONTROL))));
    assert_eq!(sent.len(), 4);
}

#[test]
fn old_focus_lost_before_primary_only_releases_the_owned_modifier() {
    let chord = chord(&["Ctrl", "K"]).unwrap();
    let sent = RefCell::new(Vec::new());
    let mut emit = |events: &[Event]| {
        sent.borrow_mut().extend_from_slice(events);
        events.len()
    };
    let focused = || sent.borrow().is_empty();
    let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &|| Ok([0, 0]), &mut emit);
    sequence.target = Some(&focused);
    let result = chord.execute(&mut sequence);
    assert!(sequence.finish(result).unwrap_err().starts_with("unknown:"));
    let ctrl = Press::Key(VK_LCONTROL);
    assert_eq!(sent.into_inner(), [Event::Down(ctrl), Event::Up(ctrl)]);
}

#[test]
fn drag_takeover_stops_at_the_accepted_move_and_only_releases_its_button() {
    let stopped = Cell::new(false);
    let cursor = Cell::new([0, 0]);
    let hits = RefCell::new(Vec::new());
    let mut sent = Vec::new();
    let from = [-25, 10];
    let to = [-10, 10];
    let middle = [-20, 10];
    let result = run_pointer(
        Gesture::Drag {
            from,
            to,
            button: MouseButton::Right,
            steps: Some(3),
        },
        &|_| {
            if stopped.get() {
                Err("已接管".into())
            } else {
                Ok(())
            }
        },
        &|at| {
            hits.borrow_mut().push(at);
            true
        },
        &|| Ok(cursor.get()),
        &mut |events| {
            sent.extend_from_slice(events);
            if let [Event::Move(at)] = events {
                cursor.set(*at);
                if *at == middle {
                    stopped.set(true);
                }
            }
            events.len()
        },
    );
    let press = Press::Button(MouseButton::Right);
    assert!(result.unwrap_err().starts_with("unknown:"));
    assert_eq!(
        sent,
        [
            Event::Move(from),
            Event::Down(press),
            Event::Move(middle),
            Event::Up(press)
        ]
    );
    assert_eq!(hits.into_inner(), [from, from, middle]);
}

#[test]
fn cancelled_chord_never_sends_the_next_key_and_releases_its_first_modifier() {
    let chord = chord(&["K", "Shift", "Ctrl"]).unwrap();
    let stopped = Cell::new(false);
    let mut sent = Vec::new();
    let mut send = |events: &[Event]| {
        sent.extend_from_slice(events);
        stopped.set(true);
        events.len()
    };
    let check = |_| {
        if stopped.get() {
            Err("已断开".into())
        } else {
            Ok(())
        }
    };
    let mut sequence = Sequence::new(
        &check,
        &|_| panic!("热键不能使用鼠标命中"),
        &|| panic!("热键不能读取光标"),
        &mut send,
    );
    let result = chord.execute(&mut sequence);
    assert!(sequence.finish(result).unwrap_err().starts_with("unknown:"));
    let shift = Press::Key(VK_LSHIFT);
    assert_eq!(sent, [Event::Down(shift), Event::Up(shift)]);
}

#[test]
fn partial_chord_releases_only_accepted_downs_in_reverse_order() {
    let chord = chord(&["Ctrl", "Shift", "k"]).unwrap();
    let mut sent = Vec::new();
    let mut send = |events: &[Event]| {
        sent.push(events.to_vec());
        1
    };
    let mut sequence = Sequence::new(&|_| Ok(()), &|_| true, &|| Ok([0, 0]), &mut send);
    let result = chord.execute(&mut sequence);
    assert!(sequence.finish(result).unwrap_err().starts_with("unknown:"));
    let ctrl = Press::Key(VK_LCONTROL);
    let shift = Press::Key(VK_LSHIFT);
    let primary = Press::Key(VK_K);
    assert_eq!(
        sent,
        [
            vec![Event::Down(ctrl)],
            vec![Event::Down(shift)],
            vec![Event::Down(primary), Event::Up(primary)],
            vec![Event::Up(primary)],
            vec![Event::Up(shift)],
            vec![Event::Up(ctrl)],
        ]
    );
}

#[test]
fn disconnect_after_a_full_chord_does_not_replay_any_release() {
    let chord = chord(&["Ctrl", "K"]).unwrap();
    let ctrl = Press::Key(VK_LCONTROL);
    let primary = Press::Key(VK_K);
    let live = Cell::new(true);
    let mut sent = Vec::new();
    let mut send = |events: &[Event]| {
        sent.extend_from_slice(events);
        if events == &[Event::Up(ctrl)] {
            live.set(false);
        }
        events.len()
    };
    let check = |_| {
        if live.get() {
            Ok(())
        } else {
            Err("已断开".into())
        }
    };
    let mut sequence = Sequence::new(&check, &|_| true, &|| Ok([0, 0]), &mut send);
    let result = chord.execute(&mut sequence);
    assert!(result.is_ok());
    assert!(sequence.finish(result).unwrap_err().starts_with("unknown:"));
    assert_eq!(
        sent,
        [
            Event::Down(ctrl),
            Event::Down(primary),
            Event::Up(primary),
            Event::Up(ctrl)
        ]
    );
}

#[test]
fn a_short_click_does_not_run_next_click_or_replay_a_down() {
    let at = [20, 10];
    let press = Press::Button(MouseButton::Middle);
    let mut sent = Vec::new();
    let error = run_pointer(
        Gesture::Click {
            at,
            button: MouseButton::Middle,
            count: 2,
        },
        &|_| Ok(()),
        &|_| true,
        &|| Ok(at),
        &mut |events| {
            sent.push(events.to_vec());
            if sent.len() == 3 {
                0
            } else {
                1
            }
        },
    )
    .unwrap_err();
    assert!(error.starts_with("unknown:"));
    assert!(error.contains("键钮抬起未入队"));
    assert_eq!(
        sent,
        [
            vec![Event::Move(at)],
            vec![Event::Down(press), Event::Up(press)],
            vec![Event::Up(press)]
        ]
    );
}

#[test]
fn a_move_counts_as_unknown_even_without_a_button_event() {
    let at = [1, 2];
    let visits = Cell::new(0);
    let mut sent = Vec::new();
    let result = run_pointer(
        Gesture::Click {
            at,
            button: MouseButton::Left,
            count: 1,
        },
        &|_| Ok(()),
        &|_| {
            visits.set(visits.get() + 1);
            visits.get() == 1
        },
        &|| Ok(at),
        &mut |events| {
            sent.extend_from_slice(events);
            events.len()
        },
    );
    assert!(result.unwrap_err().starts_with("unknown:"));
    assert_eq!(sent, [Event::Move(at)]);
}

#[test]
fn first_rejected_event_is_not_unknown_and_releases_nothing() {
    let at = [1, 2];
    let mut sent = Vec::new();
    let result = run_pointer(
        Gesture::Click {
            at,
            button: MouseButton::Left,
            count: 1,
        },
        &|_| Ok(()),
        &|_| true,
        &|| Ok(at),
        &mut |events| {
            sent.extend_from_slice(events);
            0
        },
    );
    assert!(!result.unwrap_err().starts_with("unknown:"));
    assert_eq!(sent, [Event::Move(at)]);
}

#[test]
fn connection_invalidated_during_hit_prevents_the_first_event() {
    let live = Cell::new(true);
    let error = run_pointer(
        Gesture::Click {
            at: [1, 2],
            button: MouseButton::Left,
            count: 1,
        },
        &|_| {
            if live.get() {
                Ok(())
            } else {
                Err("控制代次已变".into())
            }
        },
        &|_| {
            live.set(false);
            true
        },
        &|| Ok([1, 2]),
        &mut |_| panic!("不能发送输入"),
    )
    .unwrap_err();
    assert_eq!(error, "控制代次已变");
}

#[test]
fn scroll_at_current_cursor_keeps_signed_deltas_without_moving() {
    let at = [-120, 250];
    let hits = RefCell::new(Vec::new());
    let mut sent = Vec::new();
    run_pointer(
        Gesture::Scroll {
            at: None,
            delta_x: 32_767,
            delta_y: -240,
        },
        &|_| Ok(()),
        &|point| {
            hits.borrow_mut().push(point);
            point == at
        },
        &|| Ok(at),
        &mut |events| {
            sent.extend_from_slice(events);
            events.len()
        },
    )
    .unwrap();
    assert_eq!(
        sent,
        [
            Event::Vertical(-240),
            Event::Horizontal(32_760),
            Event::Horizontal(7)
        ]
    );
    assert_eq!(hits.into_inner(), [at, at, at]);
}

#[test]
fn unsupported_conflicting_and_system_keys_fail_before_building_a_chord() {
    for tokens in [
        &["Ctrl", "unknown"][..],
        &[],
        &["AltGr", "E"],
        &["Ctrl", "F25"],
        &["Ctrl", "Control", "S"],
        &["LShift", "RShift", "S"],
        &["Ctrl", "A", "B"],
        &["PrintScreen"],
    ] {
        let error = chord(tokens).err().unwrap();
        assert!(!error.starts_with("unknown:"));
    }
    for tokens in [
        &["Delete", "RControl", "Alt"][..],
        &["Escape", "Shift", "Alt", "Ctrl"],
        &["Del", "Ctrl", "RMenu"],
        &["Super", "L"],
    ] {
        assert!(chord(tokens).err().unwrap().starts_with("hard_forbidden:"));
    }
    for tokens in [
        &["F4", "Alt"][..],
        &["Tab", "Shift", "Alt"],
        &["Space", "RAlt"],
        &["RMenu", "Space"],
        &["Win", "Left"],
        &["RWin", "Right"],
    ] {
        assert!(chord(tokens).is_ok(), "{tokens:?}");
    }
    let emergency = parse_hotkey("Ctrl+Shift+F9").unwrap();
    let tokens = ["F9".into(), "Control".into(), "RShift".into()];
    assert!(keys::Chord::parse(&tokens, emergency)
        .err()
        .unwrap()
        .starts_with("hard_forbidden:"));
    assert!(chord(&["Ctrl", "S"]).is_ok());
}

#[test]
fn native_payloads_keep_the_marker_flags_and_signed_wheel_delta() {
    let marker = 117;
    let move_event = Event::Move([200, 800]).native(marker);
    assert_eq!(move_event.r#type, INPUT_MOUSE);
    let movement = unsafe { move_event.Anonymous.mi };
    assert_eq!([movement.dx, movement.dy], [200, 800]);
    assert_eq!(movement.dwExtraInfo, marker);
    assert!(movement
        .dwFlags
        .contains(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK));
    for (event, flag, delta) in [
        (Event::Vertical(-240), MOUSEEVENTF_WHEEL, -240),
        (Event::Horizontal(120), MOUSEEVENTF_HWHEEL, 120),
    ] {
        let event = event.native(marker);
        assert_eq!(event.r#type, INPUT_MOUSE);
        let wheel = unsafe { event.Anonymous.mi };
        assert_eq!(wheel.mouseData as i32, delta);
        assert_eq!(wheel.dwFlags, flag);
        assert_eq!(wheel.dwExtraInfo, marker);
    }
    let key = Event::Up(Press::Key(VK_RCONTROL)).native(marker);
    assert_eq!(key.r#type, INPUT_KEYBOARD);
    let key = unsafe { key.Anonymous.ki };
    assert_eq!(key.wVk, VK_RCONTROL);
    assert_eq!(key.dwExtraInfo, marker);
    assert_eq!(key.dwFlags, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP);
}
