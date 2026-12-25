use super::*;

fn ticket(epoch: u64) -> VisualBannerUpdate {
    VisualBannerUpdate {
        epoch,
        caller_label: "试用助手".into(),
        task_summary: "浏览测试页面".into(),
        step_note: None,
        session_mode: SessionMode::Normal,
        preauthorized: false,
        require_approval: None,
        expanded_panel: None,
        disconnect: DisconnectSignal::new(),
    }
}

#[test]
fn banner_updates_preserve_the_hosts_actual_key_for_the_whole_session() {
    let key = Takeover::parse("hotkey", "Ctrl+Alt+P").unwrap();
    let host = OverlayHost::default().with_takeover(key);
    host.update(ticket(2));
    assert_eq!(host.ticket(2).unwrap().view.takeover, key);
    let mut refresh = ticket(2);
    refresh.step_note = Some("继续核对".into());
    host.update(refresh);
    assert_eq!(host.ticket(2).unwrap().view.takeover.label(), "Ctrl+Alt+P");
}

#[test]
fn explicit_regrant_overrides_preauthorization_and_stays_manual() {
    let host = OverlayHost::default();
    let mut request = ticket(8);
    request.preauthorized = true;
    request.session_mode = SessionMode::Turbo;
    host.update(request.clone());
    request.require_approval = Some(true);
    host.update(request.clone());
    request.require_approval = None;
    host.update(request);
    let actual = host.ticket(8).unwrap();
    assert!(actual.ask);
    assert_eq!(actual.view.countdown, None);
    assert_eq!(actual.view.visible_mode(), Some(SessionMode::Turbo));
}

#[test]
fn banner_mode_stays_with_its_session_through_refresh_and_rebind() {
    let host = OverlayHost::default();
    let mut requested = ticket(7);
    requested.session_mode = SessionMode::Turbo;
    host.update(requested.clone());
    host.update(ticket(7));
    let pending = host.ticket(7).unwrap();
    assert!(pending.ask);
    assert_eq!(pending.view.visible_mode(), Some(SessionMode::Turbo));
    {
        let mut current = host.current.lock().unwrap();
        current.live = Some(Arc::new(|| panic!("不得丢失控制")));
        current.ticket.as_mut().unwrap().view.phase = Phase::Active;
    }
    assert!(host.try_rebind(7, 8, || true));
    let mut refresh = ticket(8);
    refresh.step_note = Some("核对新步骤".into());
    host.update(refresh);
    let active = host.ticket(8).unwrap().view;
    assert_eq!(active.visible_mode(), Some(SessionMode::Turbo));
    assert_eq!(active.step, "核对新步骤");

    host.finish_before(9, true);
    host.update(requested.clone());
    assert!(host.ticket(7).is_err());
    assert!(host.ticket(8).is_err());
    host.update(ticket(9));
    host.update(requested);
    let next = host.ticket(9).unwrap().view;
    assert_eq!(next.phase, Phase::Request);
    assert_eq!(next.visible_mode(), Some(SessionMode::Normal));
}

#[test]
fn only_live_connected_ticket_migrates_twice_without_showing_another_request() {
    let host = OverlayHost::default();
    let mut request = ticket(3);
    request.disconnect = DisconnectSignal::with_probe(|| panic!("不应在迁移时请求管道 IO"));
    let disconnected = request.disconnect.clone();
    host.update(request);
    assert!(!host.try_rebind(3, 4, || panic!()));
    {
        let mut state = host.current.lock().unwrap();
        assert!(!host.try_rebind(3, 4, || panic!()));
        state.live = Some(Arc::new(|| panic!()));
        state.ticket.as_mut().unwrap().view.phase = Phase::Active;
    }
    assert!(!host.try_rebind(3, 4, || false));
    assert!(!host.try_rebind(3, 5, || panic!()));
    assert!(host.try_rebind(3, 4, || true));
    host.update(ticket(3));
    assert!(host.ticket(3).is_err());
    assert!(host.try_rebind(4, 5, || true));
    assert_eq!(host.ticket(5).unwrap().view.phase, Phase::Active);
    assert!(!host.try_rebind(4, 5, || panic!()));
    disconnected.trigger();
    assert!(!host.try_rebind(5, 6, || panic!()));
}

#[test]
fn late_hide_cannot_darken_a_new_request_or_a_rebound_live_session() {
    let host = OverlayHost::default();
    let style = std::cell::Cell::new(2);
    let hide = || host.clear_light_if_idle(|| style.set(0));
    host.update(ticket(7));
    hide();
    assert_eq!(style.get(), 2);
    {
        let mut current = host.current.lock().unwrap();
        hide();
        current.ticket.as_mut().unwrap().view.phase = Phase::Active;
        current.live = Some(Arc::new(|| panic!()));
    }
    assert!(host.try_rebind(7, 8, || true));
    hide();
    assert_eq!(style.get(), 2);
    let view = host.current.lock().unwrap().finish_before(9, true).unwrap();
    assert_eq!(view.phase, Phase::Stopped);
    hide();
    assert_eq!(style.get(), 0);
}

#[test]
fn release_takeover_and_remote_hold_disallow_migration() {
    for reason in ["release", "takeover", "remote"] {
        let host = OverlayHost::default();
        host.update(ticket(9));
        {
            let mut state = host.current.lock().unwrap();
            state.live = Some(Arc::new(|| panic!()));
            state.ticket.as_mut().unwrap().view.phase = Phase::Active;
        }
        match reason {
            "release" => host.mark_release(9),
            "takeover" => host.takeover_signal(Arc::new(AtomicU64::new(9)), |_| {})(9),
            _ => host.set_hold(true),
        }
        assert!(!host.try_rebind(9, 10, || panic!()));
    }
}

#[test]
fn start_policy_is_evaluated_once_per_existing_session() {
    let mut request = ticket(3);
    let options = VisualOptions::default();
    assert!(Ticket::from_update(request.clone(), options).ask);
    request.preauthorized = true;
    let host = OverlayHost::default();
    host.update(request.clone());
    assert_eq!(host.approve(3, || true).unwrap(), None);
    request.preauthorized = false;
    request.step_note = Some("第二次观察".into());
    host.update(request);
    assert!(!host.ticket(3).unwrap().ask);
    host.update(ticket(4));
    assert!(host.ticket(4).unwrap().ask);
    assert!(host.ticket(3).is_err());
}

#[test]
fn physical_handoff_survives_dead_bridge_until_a_fresh_start_is_confirmed() {
    let host = OverlayHost::new(VisualOptions {
        require_approval: false,
        ..Default::default()
    });
    let active = Arc::new(AtomicU64::new(5));
    let seen = Arc::new(AtomicU64::new(0));
    let pending = seen.clone();
    let signal = host.takeover_signal(active.clone(), move |epoch| {
        pending.store(epoch, Ordering::Release);
    });
    let offered = |epoch| {
        let mut request = ticket(epoch);
        request.caller_label = format!("测试调用方 {epoch}");
        request.preauthorized = true;
        request.require_approval = Some(false);
        host.update(request);
    };
    offered(5);
    assert_eq!(host.approve(5, || true).unwrap(), None);
    signal(5);
    assert_eq!(seen.load(Ordering::Acquire), 5);
    assert!(host.ticket(5).is_err());
    host.finish_before(6, true);
    active.store(7, Ordering::Release);
    offered(7);
    assert!(host.ticket(7).unwrap().ask);
    assert_eq!(host.ticket(7).unwrap().view.countdown, None);
    host.confirm_started(7, false);
    assert!(host.ticket(7).unwrap().ask);
    host.finish_before(8, true);
    active.store(9, Ordering::Release);
    offered(9);
    assert!(host.ticket(9).unwrap().ask);
    host.confirm_started(9, true);
    signal(5);
    assert!(!host.ticket(9).unwrap().ask);
    host.mark_release(9);
    host.finish_before(10, false);
    active.store(11, Ordering::Release);
    offered(11);
    assert_eq!(host.approve(11, || true).unwrap(), None);
}

#[test]
fn late_start_confirmation_cannot_consume_a_new_takeover() {
    let host = OverlayHost::new(VisualOptions {
        require_approval: false,
        ..Default::default()
    });
    let active = Arc::new(AtomicU64::new(12));
    let signal = host.takeover_signal(active.clone(), |_| {});
    host.update(ticket(12));
    signal(12);
    host.confirm_started(12, true);
    host.finish_before(13, true);
    active.store(14, Ordering::Release);
    host.update(ticket(14));
    assert!(host.ticket(14).unwrap().ask);
    signal(14);
    host.confirm_started(13, true);
    host.finish_before(15, true);
    host.update(ticket(16));
    assert!(host.ticket(16).unwrap().ask);
}

#[test]
fn cancellation_and_late_response_never_start_a_new_control_session() {
    let timeout = Ticket::from_update(ticket(1), VisualOptions::default()).view.timeout_reason();
    let (sender, receiver) = mpsc::sync_channel(1);
    sender
        .send(Ok(Ready {
            expanded: true,
            toggled: false,
            approval: Some(Approval::Quiet(2)),
        }))
        .unwrap();
    let called = std::cell::Cell::new(false);
    assert!(
        wait_for(receiver, Instant::now() + Duration::from_secs(1), timeout, || {
            !called.replace(true)
        })
        .is_err()
    );
    let (reply, receiver) = mpsc::sync_channel(1);
    assert!(wait_for(receiver, Instant::now(), timeout, || true)
        .unwrap_err()
        .starts_with("approval_unavailable:"));
    assert!(reply
        .send(Ok(Ready {
            expanded: true,
            toggled: false,
            approval: None
        }))
        .is_err());
    let host = OverlayHost::default();
    let update = ticket(1);
    update.disconnect.trigger();
    host.update(update);
    assert!(host.approve(1, || true).is_err());
}

#[test]
fn deadline_preserves_a_queued_refusal_but_never_accepts_a_late_approval() {
    let mut request = Ticket::from_update(ticket(1), VisualOptions::default()).view;
    request.countdown = None;
    let timeout = request.timeout_reason();
    assert!(timeout.contains("明确点击") && timeout.contains("无自动倒计时"));
    for reason in [DECLINED, "approval_unavailable:请求被遮挡"] {
        let (sender, receiver) = mpsc::channel();
        sender.send(Err(reason.into())).unwrap();
        assert_eq!(wait_for(receiver, Instant::now(), timeout, || true).unwrap_err(), reason);
    }
    let (sender, receiver) = mpsc::channel();
    sender.send(Ok(Ready {
        expanded: false,
        toggled: false,
        approval: Some(Approval::ClickReleased),
    })).unwrap();
    assert_eq!(wait_for(receiver, Instant::now(), timeout, || true).unwrap_err(), timeout);
    let (_sender, receiver) = mpsc::channel();
    assert_eq!(wait_for(receiver, Instant::now(), timeout, || true).unwrap_err(), timeout);
    request.countdown = Some(15);
    assert!(!request.timeout_reason().contains("明确点击"));
}

#[test]
fn second_request_cannot_replace_the_pending_confirmation_or_its_disconnect() {
    let host = OverlayHost::default();
    let first = ticket(8);
    host.update(first.clone());
    let _pending = host.reserve().unwrap();
    let mut other = ticket(8);
    other.preauthorized = true;
    other.task_summary = "不相关的操作".into();
    other.disconnect.trigger();
    host.update(other);
    assert!(host.connected(8));
    let saved = host.ticket(8).unwrap();
    assert!(saved.ask);
    assert_eq!(saved.view.summary, first.task_summary);
    first.disconnect.trigger();
    assert!(!host.connected(8));
}

#[test]
fn remote_hold_and_stale_release_cannot_rearm_old_epoch() {
    let host = OverlayHost::default();
    host.update(ticket(12));
    let pending = host.reserve().unwrap();
    assert!(host.reserve().is_err());
    host.set_hold(true);
    host.finish_before(13, true);
    assert!(!host.allowed(13));
    host.set_hold(false);
    host.update(ticket(12));
    assert!(host.ticket(12).is_err());
    drop(pending);
    host.update(ticket(14));
    host.mark_release(12);
    host.finish_before(13, false);
    assert!(host.ticket(14).is_ok());
    assert!(!host.current.lock().unwrap().releasing);
    assert!(host.reserve().is_ok());
}

#[test]
fn only_a_live_explicit_release_can_report_a_normal_end() {
    for (live, release, interrupted, phase) in [
        (false, true, false, Phase::Stopped),
        (true, true, true, Phase::Stopped),
        (true, false, false, Phase::Stopped),
        (true, true, false, Phase::Released),
    ] {
        let mut update = ticket(10);
        update.session_mode = SessionMode::Turbo;
        let mut current = Current {
            ticket: Some(Ticket::from_update(update, VisualOptions::default())),
            releasing: release,
            live: if live { Some(Arc::new(|| {})) } else { None },
        };
        let returned = current.finish_before(11, interrupted).unwrap();
        assert_eq!(returned.phase, phase);
        assert_eq!(returned.visible_mode(), None);
        assert!(current.finish_before(11, false).is_none());
    }
}

#[test]
fn visual_fields_are_bounded_single_line_and_not_direction_overrides() {
    assert_eq!(label("\t甲\u{202e}\n乙丙", "默认", 2), "甲乙");
    assert_eq!(label("\n\r ", "默认", 16), "默认");
}

#[test]
fn countdown_does_not_reposition_an_existing_request() {
    let first = Ticket::from_update(ticket(42), VisualOptions::default()).view;
    let mut next = first.clone();
    next.countdown = Some(12);
    assert!(first.same_request_layout(&next));
    next.expanded = !next.expanded;
    assert!(first.same_request_layout(&next));
    next.countdown = None;
    assert!(!first.same_request_layout(&next));
    next.countdown = first.countdown;
    next.caller.push('甲');
    assert!(!first.same_request_layout(&next));
    next.caller = first.caller.clone();
    next.session_mode = SessionMode::Turbo;
    assert!(!first.same_request_layout(&next));
    next.session_mode = first.session_mode;
    next.phase = Phase::Active;
    assert!(!first.same_request_layout(&next));
}

#[test]
fn dialog_signature_keeps_the_host_and_the_end_of_the_conversation_name() {
    let mut update = ticket(23);
    update.caller_label = format!("Desktop Assistant · {}尾", "甲".repeat(27));
    let request = Ticket::from_update(update, VisualOptions::default()).view;
    assert_eq!(request.caller.chars().count(), 48);
    assert!(request.caller.ends_with('尾'));
    assert!(request.caller.starts_with("Desktop Assistant · "));
    assert_eq!(label(&"乙".repeat(50), "默认", 48).chars().count(), 48);
}

#[test]
fn render_real_layout_into_memory_without_a_desktop_window() {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    };
    let mut view = ticket(23);
    view.caller_label = "Desktop Assistant · 周报整理对话 · 核对本周新增条目".into();
    view.task_summary = "查看指定页面并整理截图".into();
    view.step_note = Some("核对窗口与本次截图".into());
    let mut view = Ticket::from_update(view, VisualOptions::default()).view;
    use SessionMode::{Normal, Turbo};
    for (name, phase, expanded, session_mode) in [
        ("request", Phase::Request, true, Normal),
        ("ready", Phase::Settling, true, Normal),
        ("active", Phase::Active, true, Normal),
        ("compact", Phase::Active, false, Normal),
        ("released", Phase::Released, false, Normal),
        ("stopped", Phase::Stopped, false, Normal),
        ("turbo-request", Phase::Request, true, Turbo),
        ("turbo-ready", Phase::Settling, true, Turbo),
        ("turbo-active", Phase::Active, true, Turbo),
        ("turbo-compact", Phase::Active, false, Turbo),
        ("turbo-released", Phase::Released, false, Turbo),
        ("turbo-stopped", Phase::Stopped, false, Turbo),
    ] {
        view.phase = phase;
        view.expanded = expanded;
        view.session_mode = session_mode;
        let layout = paint::Layout::new(&view, 144, 1920);
        let (width, height) = (layout.width, layout.height);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let (draw, mut pixels) = unsafe {
            let memory = CreateCompatibleDC(None);
            assert!(!memory.is_invalid());
            let mut pointer = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut pointer, None, 0)
                    .unwrap();
            assert!(!pointer.is_null());
            let length = (width * height * 4) as usize;
            std::ptr::write_bytes(pointer.cast::<u8>(), 240, length);
            let previous = SelectObject(memory, HGDIOBJ(bitmap.0));
            assert!(!previous.is_invalid());
            let draw = layout.draw(memory, &view);
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts(pointer.cast::<u8>(), length).to_vec();
            SelectObject(memory, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            (draw, pixels)
        };
        draw.unwrap();
        assert!(
            pixels
                .chunks_exact(4)
                .filter(|pixel| pixel[1] < 160)
                .count()
                > 20,
            "{name}"
        );
        assert_eq!(
            pixels.chunks_exact(4).any(|pixel| pixel[..3] == [112, 58, 123]),
            view.visible_mode() == Some(Turbo),
            "{name}"
        );
        if let Some(folder) = std::env::var_os("AERODESK_LAYOUT_PROOFS") {
            use std::io::Write;
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            let encoded =
                crate::capture::test_png(width as u32, height as u32, &pixels, width as usize * 4)
                    .unwrap();
            let path = std::path::Path::new(&folder).join(format!("{name}.png"));
            std::fs::File::create_new(path)
                .unwrap()
                .write_all(&encoded)
                .unwrap();
        }
    }
}
