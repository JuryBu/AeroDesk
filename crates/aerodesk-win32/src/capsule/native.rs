use super::{paint::Layout, Button, Phase, View};
use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::time::{Duration, Instant};
use windows::core::{w, Error, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, DeleteObject, EndPaint, GetMonitorInfoW, MonitorFromWindow,
    RedrawWindow, SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, RDW_INVALIDATE,
    RDW_NOERASE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible,
    LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, UnregisterClassW,
    WindowFromPoint, GWL_EXSTYLE, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA,
    MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_SHOWWINDOW, WDA_EXCLUDEFROMCAPTURE, WM_CANCELMODE, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_PAINT, WM_QUIT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("AeroDesk.SessionPanel");

thread_local! {
    static PAINTED: Cell<bool> = const { Cell::new(false) };
    static CLICKS: Cell<(u32, u32, Option<Button>)> = const { Cell::new((0, 0, None)) };
    static CONTENT: RefCell<Option<(View, Layout)>> = const { RefCell::new(None) };
    static PRESSED: Cell<Option<Button>> = const { Cell::new(None) };
    static CLICK: Cell<Option<Button>> = const { Cell::new(None) };
    static CLOSED: Cell<bool> = const { Cell::new(false) };
    static RELAYOUT: Cell<bool> = const { Cell::new(false) };
    static FAILED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Default, Clone, Copy)]
pub(super) struct Interaction {
    pub(super) closed: bool,
    pub(super) pressing: bool,
    pub(super) button: Option<Button>,
    pub(super) relayout: bool,
}

pub(super) fn escape_down() -> bool {
    (unsafe { GetAsyncKeyState(VK_ESCAPE.0.into()) }) < 0
}

pub(super) fn input_held() -> bool {
    (1..=254).any(|key| (unsafe { GetAsyncKeyState(key) }) < 0)
}

pub(super) fn wait(event: HANDLE, timeout: Option<Duration>) -> Result<(), String> {
    let milliseconds = timeout.map_or(INFINITE, |duration| {
        duration.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32
    });
    if unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&[event]),
            milliseconds,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    } == WAIT_FAILED
    {
        return Err(format!("等待控制小窗失败：{}", Error::from_thread()));
    }
    Ok(())
}

fn interactive() -> bool {
    CONTENT.with_borrow(|data| {
        data.as_ref()
            .is_some_and(|(view, _)| view.phase == Phase::Request)
    })
}

fn hit(point: LPARAM) -> Option<Button> {
    let left = i32::from(point.0 as i16);
    let top = i32::from((point.0 >> 16) as i16);
    CONTENT.with_borrow(|data| {
        let (view, layout) = data.as_ref()?;
        if view.phase == Phase::Request {
            layout.hit(left, top)
        } else {
            None
        }
    })
}

unsafe extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let drawn = std::panic::catch_unwind(|| {
                CONTENT.with_borrow(|data| {
                    data.as_ref().is_some_and(|(view, layout)| {
                        !dc.is_invalid() && layout.draw(dc, view).is_ok()
                    })
                })
            });
            if matches!(drawn, Ok(true)) {
                PAINTED.set(true);
            } else {
                FAILED.set(true);
            }
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        },
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(if interactive() {
            HTCLIENT as isize
        } else {
            HTTRANSPARENT as isize
        }),
        WM_LBUTTONDOWN => {
            let (downs, ups, matched) = CLICKS.get();
            CLICKS.set((downs.saturating_add(1), ups, matched));
            PRESSED.set(hit(lparam));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let button = PRESSED.take();
            let (downs, ups, matched) = CLICKS.get();
            CLICKS.set((downs, ups.saturating_add(1), matched));
            if button.is_some() && button == hit(lparam) {
                CLICKS.set((downs, ups.saturating_add(1), button));
                CLICK.set(button);
            }
            LRESULT(0)
        }
        WM_CANCELMODE => {
            PRESSED.set(None);
            LRESULT(0)
        }
        WM_CLOSE => {
            CLOSED.set(true);
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            RELAYOUT.set(true);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

struct Pane {
    hwnd: HWND,
    instance: HINSTANCE,
    accepts_click: bool,
    shown: Cell<Option<Instant>>,
    next_check: Cell<Option<Instant>>,
    traced: bool,
}

impl Drop for Pane {
    fn drop(&mut self) {
        if self.traced && self.accepts_click {
            let (downs, ups, matched) = CLICKS.get();
            let shown_ms = self.shown.get().map(|since| since.elapsed().as_millis());
            eprintln!("[aerodesk-request] visible_ms={shown_ms:?} downs={downs} ups={ups} matched={matched:?}");
        }
        CLICKS.set((0, 0, None));
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(CLASS, Some(self.instance));
        }
        CONTENT.set(None);
        PRESSED.set(None);
        CLICK.set(None);
        CLOSED.set(false);
        RELAYOUT.set(false);
        FAILED.set(false);
    }
}

fn place(area: RECT, width: i32, height: i32, dpi: u32, request: bool) -> (i32, i32) {
    let left = area.left + (area.right - area.left - width) / 2;
    let room = area.bottom - area.top - height;
    let top = area.top
        + if request {
            room / 2
        } else {
            ((44 * dpi as i32 + 48) / 96).min(room)
        };
    (left, top)
}

fn request_uncovered(
    bounds: RECT,
    layout: &Layout,
    mut hits: impl FnMut(POINT) -> bool,
) -> Result<(), &'static str> {
    if bounds.right - bounds.left != layout.width || bounds.bottom - bounds.top != layout.height {
        return Err("size_changed");
    }
    let probes = layout.request_points().ok_or("missing_controls")?;
    for ((left, top), cause) in probes {
        if !hits(POINT { x: bounds.left + left, y: bounds.top + top }) {
            return Err(cause);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::SessionMode;
    use super::*;

    #[test]
    fn only_the_request_is_centered_in_the_current_work_area() {
        let area = RECT {
            left: -2560,
            top: -24,
            right: 0,
            bottom: 1516,
        };
        assert_eq!(place(area, 976, 126, 144, true), (-1768, 683));
        assert_eq!(place(area, 720, 159, 144, false), (-1640, 42));
    }

    #[test]
    fn even_one_obscured_button_or_wrong_size_fails_the_visible_check() {
        let mut view = View {
            phase: Phase::Request,
            takeover: crate::Takeover::default(),
            countdown: Some(super::super::COUNTDOWN_SECONDS),
            session_mode: SessionMode::Normal,
            expanded: true,
            caller: "测试".into(),
            summary: String::new(),
            step: String::new(),
        };
        for session_mode in [SessionMode::Normal, SessionMode::Turbo] {
            view.session_mode = session_mode;
            let layout = Layout::new(&view, 144, 1920);
            let mut bounds = RECT {
                left: -1420,
                top: 420,
                right: -1420 + layout.width,
                bottom: 420 + layout.height,
            };
            assert!(
                request_uncovered(bounds, &layout, |point| point.x < 0 && point.y >= 420)
                    .is_ok()
            );
            for ((left, top), cause) in layout.request_points().unwrap() {
                assert_eq!(
                    request_uncovered(bounds, &layout, |point| {
                        point.x != bounds.left + left || point.y != bounds.top + top
                    }),
                    Err(cause)
                );
            }
            bounds.right -= 1;
            assert_eq!(request_uncovered(bounds, &layout, |_| true), Err("size_changed"));
        }
    }
}

impl Pane {
    fn create(accepts_click: bool) -> Result<Self, String> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err("无法设置屏幕提示缩放".into());
        }
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|err| err.to_string())?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            hInstance: instance,
            lpfnWndProc: Some(panel_proc),
            lpszClassName: CLASS,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(|err| err.to_string())?,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(format!("无法注册操作提示：{}", Error::from_thread()));
        }
        let mut style = WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        if !accepts_click {
            style |= WS_EX_TRANSPARENT;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                style,
                CLASS,
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|err| {
            let _ = unsafe { UnregisterClassW(CLASS, Some(instance)) };
            err.to_string()
        })?;
        let pane = Self {
            hwnd,
            instance,
            accepts_click,
            shown: Cell::new(None),
            next_check: Cell::new(None),
            traced: std::env::var_os("AERODESK_TRACE_HANDOFF").as_deref()
                == Some(std::ffi::OsStr::new("1")),
        };
        unsafe {
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 247, LWA_ALPHA)
                .map_err(|err| err.to_string())?;
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
                .map_err(|err| format!("无法从抓图排除操作提示：{err}"))?;
        }
        pane.verify(false)?;
        Ok(pane)
    }

    fn verify(&self, visible: bool) -> Result<(), String> {
        let mut affinity = 0;
        unsafe { GetWindowDisplayAffinity(self.hwnd, &mut affinity) }
            .map_err(|err| err.to_string())?;
        let style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        if affinity != WDA_EXCLUDEFROMCAPTURE.0
            || style & WS_EX_NOACTIVATE.0 == 0
            || (style & WS_EX_TRANSPARENT.0 != 0) == self.accepts_click
            || (visible
                && (style & WS_EX_TOPMOST.0 == 0
                    || !unsafe { IsWindowVisible(self.hwnd) }.as_bool()))
        {
            return Err("状态提示未通过可见性、穿透或抓屏排除检查".into());
        }
        Ok(())
    }

    fn request_visible(&self, stage: &str) -> bool {
        match self.check_request() {
            Ok(()) => true,
            Err(cause) => {
                if self.traced {
                    let elapsed = self.shown.get().map(|since| since.elapsed().as_millis());
                    eprintln!("[aerodesk-request] stage={stage} cause={cause} elapsed_ms={elapsed:?}");
                }
                false
            }
        }
    }

    fn check_request(&self) -> Result<(), &'static str> {
        let mut bounds = RECT::default();
        let mut cloaked = 0u32;
        let foreground = unsafe { GetForegroundWindow() };
        if !PAINTED.get() {
            return Err("not_painted");
        }
        if unsafe { IsIconic(self.hwnd) }.as_bool() {
            return Err("minimized");
        }
        unsafe { GetWindowRect(self.hwnd, &mut bounds) }.map_err(|_| "bounds_unavailable")?;
        unsafe {
            DwmGetWindowAttribute(
                self.hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            )
        }
        .map_err(|_| "cloak_query_failed")?;
        if cloaked != 0 {
            return Err("cloaked");
        }
        if !foreground.is_invalid()
            && unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTOPRIMARY) }
                != unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTOPRIMARY) }
        {
            return Err("foreground_monitor_changed");
        }
        CONTENT.with_borrow(|content| {
            let (_, layout) = content.as_ref().ok_or("missing_layout")?;
            request_uncovered(bounds, layout, |point| unsafe { WindowFromPoint(point) } == self.hwnd)
        })
    }

    fn show(&self, view: &View) -> Result<(), String> {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if !(1..=960).contains(&dpi) {
            return Err("屏幕提示缩放无效".into());
        }
        let monitor = unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err("无法确定当前窗口所在屏幕的工作区".into());
        }
        let area = info.rcWork;
        let gap = (12 * dpi as i32 + 48) / 96;
        let space = area.right - area.left - 2 * gap;
        let layout = Layout::new(view, dpi, space.max(1));
        let (width, height, radius) = (layout.width, layout.height, layout.radius);
        if width <= 0 || width > space || height <= 0 || height > area.bottom - area.top - gap {
            return Err("当前工作区放不下控制提示".into());
        }
        let (left, top) = place(area, width, height, dpi, self.accepts_click);
        let probe_count = if self.traced && self.accepts_click {
            layout.request_points().map_or(0, |points| points.count())
        } else {
            0
        };
        PAINTED.set(false);
        CONTENT.set(Some((view.clone(), layout)));
        let region =
            unsafe { CreateRoundRectRgn(0, 0, width + 1, height + 1, radius * 2, radius * 2) };
        if region.is_invalid() {
            return Err("无法绘制状态提示外形".into());
        }
        if unsafe { SetWindowRgn(self.hwnd, Some(region), false) } == 0 {
            let _ = unsafe { DeleteObject(region.into()) };
            return Err("无法设置状态提示外形".into());
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                left,
                top,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
            .map_err(|err| err.to_string())?;
        }
        self.repaint("show")?;
        if self.accepts_click && self.shown.get().is_none() {
            self.shown.set(Some(Instant::now()));
            if self.traced {
                eprintln!("[aerodesk-request] ready dpi={dpi} size={width}x{height} painted=true reachable={probe_count}/{probe_count}");
            }
        }
        Ok(())
    }

    fn repaint(&self, stage: &str) -> Result<(), String> {
        PAINTED.set(false);
        unsafe {
            if !RedrawWindow(
                Some(self.hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW,
            )
            .as_bool()
                || FAILED.get()
            {
                return Err("状态提示绘制失败".into());
            }
            DwmFlush().map_err(|err| err.to_string())?;
        }
        self.verify(true)?;
        if self.accepts_click {
            if !self.request_visible(stage) {
                return Err("approval_unavailable:开跑请求未能保持完整可见，未接管电脑。请继续不占用桌面的工作。".into());
            }
            self.next_check
                .set(Some(Instant::now() + Duration::from_millis(200)));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Window(Option<Pane>);

impl Window {
    pub(super) fn request_input_pending(&self) -> bool {
        let mut message = MSG::default();
        [
            (WM_LBUTTONDOWN, WM_LBUTTONUP),
            (WM_CLOSE, WM_CLOSE),
            (WM_CANCELMODE, WM_CANCELMODE),
        ]
        .into_iter()
        .any(|(first, last)| unsafe {
            PeekMessageW(&mut message, None, first, last, PM_NOREMOVE).as_bool()
        })
    }

    pub(super) fn confirm_request_visible(&self) -> bool {
        self.0.as_ref().is_some_and(|pane| {
            pane.accepts_click && pane.verify(true).is_ok() && pane.request_visible("confirm")
        })
    }

    pub(super) fn clear(&mut self) {
        self.0.take();
    }

    pub(super) fn pump(&self) -> Result<Interaction, String> {
        let mut msg = MSG::default();
        for _ in 0..32 {
            if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                return Err("屏幕提示收到关闭请求".into());
            }
            unsafe { DispatchMessageW(&msg) };
        }
        if FAILED.get() {
            return Err("状态提示无法继续绘制".into());
        }
        Ok(Interaction {
            button: CLICK.take(),
            pressing: PRESSED.get().is_some(),
            closed: CLOSED.take(),
            relayout: RELAYOUT.take(),
        })
    }

    pub(super) fn display(&mut self, view: &View, relayout: bool) -> Result<(), String> {
        let wants_click = view.phase == Phase::Request;
        if self
            .0
            .as_ref()
            .is_some_and(|pane| pane.accepts_click != wants_click)
        {
            self.clear();
        }
        if self.0.is_none() {
            self.0 = Some(Pane::create(wants_click)?);
        }
        let pane = self.0.as_ref().ok_or("没有可用的屏幕提示")?;
        if wants_click && pane.shown.get().is_some() {
            let due = pane
                .next_check
                .get()
                .is_none_or(|next| Instant::now() >= next);
            if relayout || due {
                if !pane.request_visible("waiting") {
                    return Err("approval_unavailable:开始请求被遮挡或换屏，取消本次自动开始".into());
                }
                pane.next_check
                    .set(Some(Instant::now() + Duration::from_millis(200)));
            }
        }
        if !relayout
            && CONTENT.with_borrow(|content| {
                content
                    .as_ref()
                    .is_some_and(|(previous, _)| previous == view)
            })
        {
            return Ok(());
        }
        if wants_click && !relayout && pane.shown.get().is_some() {
            let refreshed = CONTENT.with_borrow_mut(|content| {
                let Some((previous, _)) = content.as_mut() else {
                    return false;
                };
                if !previous.same_request_layout(view) {
                    return false;
                }
                previous.clone_from(view);
                true
            });
            if refreshed {
                return pane.repaint("refresh");
            }
        }
        pane.show(view)
    }
}
