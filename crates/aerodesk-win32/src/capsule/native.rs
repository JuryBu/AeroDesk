use super::{paint::Layout, Button, Phase, View};
use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::time::Duration;
use windows::core::{w, Error, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, DeleteObject, EndPaint, GetMonitorInfoW, MonitorFromPoint,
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowDisplayAffinity,
    GetWindowLongPtrW, IsWindowVisible, LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW,
    RegisterClassW, SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos,
    UnregisterClassW, GWL_EXSTYLE, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA,
    MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_SHOWWINDOW, WDA_EXCLUDEFROMCAPTURE, WM_CANCELMODE, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_PAINT, WM_QUIT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("AeroDesk.SessionPanel");

thread_local! {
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
            if !matches!(drawn, Ok(true)) {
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
            PRESSED.set(hit(lparam));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let button = PRESSED.take();
            if button.is_some() && button == hit(lparam) {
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
}

impl Drop for Pane {
    fn drop(&mut self) {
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

    fn show(&self, view: &View) -> Result<(), String> {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if !(1..=960).contains(&dpi) {
            return Err("屏幕提示缩放无效".into());
        }
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err("无法确定主屏工作区".into());
        }
        let area = info.rcWork;
        let gap = (12 * dpi as i32 + 48) / 96;
        let space = area.right - area.left - 2 * gap;
        let layout = Layout::new(view, dpi, space.max(1));
        let (width, height, radius) = (layout.width, layout.height, layout.radius);
        if width <= 0 || width > space || height <= 0 || height > area.bottom - area.top - gap {
            return Err("当前工作区放不下控制提示".into());
        }
        let left = area.left + (area.right - area.left - width) / 2;
        let top = area.top + ((44 * dpi as i32 + 48) / 96).min(area.bottom - area.top - height);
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
        self.verify(true)
    }
}

#[derive(Default)]
pub(super) struct Window(Option<Pane>);

impl Window {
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
        if !relayout
            && CONTENT.with_borrow(|content| {
                content
                    .as_ref()
                    .is_some_and(|(previous, _)| previous == view)
            })
        {
            return Ok(());
        }
        self.0.as_ref().ok_or("没有可用的屏幕提示")?.show(view)
    }
}
