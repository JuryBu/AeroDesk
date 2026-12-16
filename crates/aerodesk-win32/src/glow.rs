use std::cell::Cell;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, Error, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, TRUE, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC, DeleteObject,
    EndPaint, EnumDisplayMonitors, FillRect, RedrawWindow, SelectObject, UpdateWindow,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
    HBITMAP, HDC, HGDIOBJ, HMONITOR, PAINTSTRUCT, RDW_INVALIDATE, RDW_NOERASE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowDisplayAffinity,
    GetWindowLongPtrW, MsgWaitForMultipleObjectsEx, PeekMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
    UnregisterClassW, UpdateLayeredWindow, GWLP_USERDATA, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA,
    MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, GWL_EXSTYLE};

mod flow;
mod frame;

use self::flow::{FlowStrip, PaintRegistration, Side};
use self::frame::{wait_millis, FrameClock};

const CLASS_NAME: PCWSTR = w!("AeroDesk.Glow.Border");
const MAX_STRIP_PIXELS: usize = 4 * 1024 * 1024;

thread_local! {
    static LAYOUT_CHANGED: Cell<bool> = const { Cell::new(false) };
    static PAINT_FAILED: Cell<bool> = const { Cell::new(false) };
}

pub struct Glow {
    requested: Arc<Requested>,
    worker: Option<JoinHandle<()>>,
    finished: mpsc::Receiver<()>,
}

impl Glow {
    pub fn start(
        cancel: Arc<AtomicBool>,
        flowing: bool,
        on_loss: impl FnOnce() + Send + 'static,
    ) -> Result<Self, String> {
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| format!("创建荧光唤醒事件失败：{error}"))?;
        let requested = Arc::new(Requested {
            wake: unsafe { OwnedHandle::from_raw_handle(event.0) },
            closed: AtomicBool::new(false),
            cancel,
        });
        let worker_request = Arc::clone(&requested);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("aerodesk-glow".into())
            .spawn(move || {
                let mut ready = Some(ready_tx);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let class = WindowClass::register()?;
                    run(&class, &worker_request, flowing, &mut ready)
                }))
                .unwrap_or_else(|_| Err("荧光线程异常退出".into()));
                if let Some(channel) = ready {
                    let _ =
                        channel.send(Err(result.err().unwrap_or_else(|| "亮边前已取消".into())));
                } else if worker_request.visible() {
                    on_loss();
                    if let Err(error) = result {
                        eprintln!("屏幕边缘提示已停止：{error}");
                    }
                }
                let _ = finish.send(());
            })
            .map_err(|error| format!("启动荧光线程失败：{error}"))?;
        let glow = Self {
            requested,
            worker: Some(worker),
            finished,
        };
        wait_for_border(&ready_rx, &glow.requested.cancel, Duration::from_secs(2))?;
        Ok(glow)
    }

    pub fn hide(&self) -> Result<(), String> {
        self.requested.closed.store(true, Ordering::Release);
        unsafe { SetEvent(self.requested.handle()) }
            .map_err(|error| format!("唤醒荧光线程失败：{error}"))
    }
}

impl Drop for Glow {
    fn drop(&mut self) {
        let _ = self.hide();
        if let Some(worker) = self.worker.take() {
            if self.finished.recv_timeout(Duration::from_millis(250))
                != Err(mpsc::RecvTimeoutError::Timeout)
            {
                let _ = worker.join();
            }
        }
    }
}

struct Requested {
    wake: OwnedHandle,
    closed: AtomicBool,
    cancel: Arc<AtomicBool>,
}

impl Requested {
    fn handle(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn visible(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.cancel.load(Ordering::Acquire)
    }
}

fn wait_for_border(
    ready: &mpsc::Receiver<Result<(), String>>,
    cancel: &AtomicBool,
    budget: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    while !cancel.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("未等到荧光边条完成显示，本次不操作桌面".into());
        }
        match ready.recv_timeout(remaining.min(Duration::from_millis(10))) {
            Ok(result) if !cancel.load(Ordering::Acquire) => return result,
            Ok(_) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("亮边前绘制线程已退出".into()),
        }
    }
    Err("等待荧光边条时控制已结束".into())
}

fn verify_borders<Border>(
    windows: &[Border],
    present: impl FnOnce() -> Result<(), String>,
    verify: impl Fn(&Border) -> Result<(), String>,
) -> Result<(), String> {
    if windows.is_empty() {
        return Err("没有可见的荧光边条".into());
    }
    present()?;
    windows.iter().try_for_each(verify)
}

fn run(
    class: &WindowClass,
    requested: &Requested,
    flowing: bool,
    ready: &mut Option<mpsc::Sender<Result<(), String>>>,
) -> Result<(), String> {
    let mut windows = Vec::new();
    let handles = [requested.handle()];
    let mut clock = flowing.then(|| FrameClock::new(Instant::now()));
    while requested.visible() {
        if !dispatch_messages() {
            return Err("荧光窗口已被关闭".into());
        }
        if !requested.visible() {
            return Ok(());
        }
        let layout_changed = LAYOUT_CHANGED.with(Cell::take);
        if windows.is_empty() || layout_changed {
            if let Some(clock) = &clock {
                flow::set_elapsed(clock.elapsed_at(Instant::now()));
            }
            let replacement = show_borders(class, requested, flowing)?;
            if !requested.visible() {
                return Ok(());
            }
            verify_borders(
                &replacement,
                || unsafe { DwmFlush() }.map_err(|error| format!("荧光画面尚未提交：{error}")),
                BorderWindow::verify_visible,
            )?;
            windows = replacement;
            if !requested.visible() {
                return Ok(());
            }
            if let Some(clock) = &mut clock {
                clock.drawn(Instant::now());
            }
            if let Some(channel) = ready.take() {
                if channel.send(Ok(())).is_err() {
                    return Ok(());
                }
            }
        } else if let Some(clock) = &mut clock {
            let elapsed = clock.elapsed_at(Instant::now());
            if clock.due(elapsed) {
                flow::set_elapsed(elapsed);
                for window in &windows {
                    if !requested.visible() {
                        return Ok(());
                    }
                    window.repaint()?;
                }
                clock.drawn(Instant::now());
            }
        }
        if PAINT_FAILED.with(Cell::take) {
            return Err("荧光窗口绘制失败".into());
        }
        if !requested.visible() {
            return Ok(());
        }
        let timeout = wait_millis(clock.as_ref(), Instant::now);
        let wake = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wake == WAIT_FAILED {
            return Err(format!("等待荧光消息失败：{}", Error::from_thread()));
        }
        if wake == WAIT_TIMEOUT && flowing {
            continue;
        }
        if wake.0 > WAIT_OBJECT_0.0 + 1 {
            return Err(format!("意外的荧光等待结果：{}", wake.0));
        }
    }
    Ok(())
}

fn dispatch_messages() -> bool {
    let mut message = MSG::default();
    for _ in 0..32 {
        if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            break;
        }
        if message.message == WM_QUIT {
            return false;
        }
        unsafe { DispatchMessageW(&message) };
    }
    true
}

unsafe extern "system" fn border_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut paint);
            let color = GetWindowLongPtrW(window, GWLP_USERDATA);
            if color == flow::PAINT_SLOT {
                if dc.is_invalid() || !flow::paint(window, dc) {
                    PAINT_FAILED.with(|failed| failed.set(true));
                }
            } else if color != 0 {
                let brush = CreateSolidBrush(COLORREF(color as u32));
                if dc.is_invalid() || brush.is_invalid() || FillRect(dc, &paint.rcPaint, brush) == 0
                {
                    PAINT_FAILED.with(|failed| failed.set(true));
                }
                if !brush.is_invalid() {
                    let _ = DeleteObject(brush.into());
                }
            }
            let _ = EndPaint(window, &paint);
            LRESULT(0)
        },
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            LAYOUT_CHANGED.with(|changed| changed.set(true));
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

struct WindowClass(HINSTANCE);

impl WindowClass {
    fn register() -> Result<Self, String> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(format!("设置荧光线程 DPI 失败：{}", Error::from_thread()));
        }
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|error| format!("查找荧光窗口模块失败：{error}"))?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(border_proc),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(format!("注册荧光窗口类失败：{}", Error::from_thread()));
        }
        Ok(Self(instance))
    }

    fn create(&self, origin: POINT) -> Result<BorderWindow, String> {
        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW,
                CLASS_NAME,
                PCWSTR::null(),
                WS_POPUP,
                origin.x,
                origin.y,
                1,
                1,
                None,
                None,
                Some(self.0),
                None,
            )
        }
        .map_err(|error| format!("创建荧光边条失败：{error}"))?;
        Ok(BorderWindow(window, None))
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(CLASS_NAME, Some(self.0)) };
    }
}

struct BorderWindow(HWND, Option<PaintRegistration>);

impl BorderWindow {
    fn attach_flow(&mut self, strip: FlowStrip) -> Result<(), String> {
        self.1 = Some(PaintRegistration::new(self.0, strip));
        unsafe { SetWindowLongPtrW(self.0, GWLP_USERDATA, flow::PAINT_SLOT) };
        if unsafe { GetWindowLongPtrW(self.0, GWLP_USERDATA) } != flow::PAINT_SLOT {
            return Err("设置流光边条绘制数据失败".into());
        }
        Ok(())
    }

    fn repaint(&self) -> Result<(), String> {
        if !unsafe {
            RedrawWindow(
                Some(self.0),
                None,
                None,
                RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW,
            )
        }
        .as_bool()
        {
            return Err("未能刷新流光边条".into());
        }
        Ok(())
    }

    fn exclude_from_capture(&self) -> Result<(), String> {
        unsafe { SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE) }
            .map_err(|error| format!("设置荧光边条抓屏排除失败：{error}"))?;
        self.check_affinity()
    }

    fn check_affinity(&self) -> Result<(), String> {
        let mut affinity = 0;
        unsafe { GetWindowDisplayAffinity(self.0, &mut affinity) }
            .map_err(|error| format!("核对荧光边条抓屏排除失败：{error}"))?;
        if affinity != WDA_EXCLUDEFROMCAPTURE.0 {
            return Err(format!("荧光边条抓屏排除未生效：{affinity:#x}"));
        }
        Ok(())
    }

    fn show(&self) -> Result<(), String> {
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
        }
        .map_err(|error| format!("显示荧光边条失败：{error}"))?;
        if unsafe { GetWindowLongPtrW(self.0, GWLP_USERDATA) } != 0
            && !unsafe { UpdateWindow(self.0) }.as_bool()
        {
            return Err("未能刷新荧光边条".into());
        }
        Ok(())
    }

    fn verify_visible(&self) -> Result<(), String> {
        let style = unsafe { GetWindowLongPtrW(self.0, GWL_EXSTYLE) } as u32;
        if PAINT_FAILED.with(Cell::get)
            || !unsafe { IsWindowVisible(self.0) }.as_bool()
            || style & WS_EX_TOPMOST.0 == 0
        {
            return Err("荧光边条未能置顶显示".into());
        }
        self.check_affinity()
    }
}

impl Drop for BorderWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn show_borders(
    class: &WindowClass,
    requested: &Requested,
    flowing: bool,
) -> Result<Vec<BorderWindow>, String> {
    if flowing {
        return uniform_borders(class, requested, true);
    }
    match per_pixel_borders(class, requested) {
        Err(error) if error.starts_with("设置荧光边条抓屏排除失败") => {
            uniform_borders(class, requested, false)
        }
        other => other,
    }
}

fn band_thickness(depth: i32, core: i32, inset: i32) -> i32 {
    if inset == 0 {
        core
    } else {
        ((depth - core + 11) / 12).min(depth - 1 - inset)
    }
}

fn uniform_borders(
    class: &WindowClass,
    requested: &Requested,
    flowing: bool,
) -> Result<Vec<BorderWindow>, String> {
    let mut windows = Vec::new();
    for screen in monitors()? {
        let probe = class.create(POINT {
            x: screen.left,
            y: screen.top,
        })?;
        let dpi = unsafe { GetDpiForWindow(probe.0) };
        let palette = palette_at_dpi(dpi)?;
        drop(probe);
        let depth = palette.len() as i32;
        let core = core_width(dpi) as i32;
        let mut inset = 0;
        while inset < depth - 1 {
            if !requested.visible() {
                return Ok(Vec::new());
            }
            let inner = Screen {
                left: screen.left + inset,
                top: screen.top + inset,
                width: screen.width - 2 * inset,
                height: screen.height - 2 * inset,
            };
            if inner.width <= 0 || inner.height <= 0 {
                break;
            }
            let size = band_thickness(depth, core, inset);
            let color = if inset == 0 { 0x00a098e5 } else { 0x00c4bcf5 };
            let opacity = (palette[(inset + (size - 1) / 2) as usize] >> 24) as u8;
            for (side, strip) in [Side::Top, Side::Bottom, Side::Left, Side::Right]
                .into_iter()
                .zip(inner.strips(size))
            {
                if strip.width == 0 || strip.height == 0 || opacity == 0 {
                    continue;
                }
                if flowing && !requested.visible() {
                    return Ok(Vec::new());
                }
                let origin = inner.origin(strip);
                let mut window = class.create(origin)?;
                if flowing {
                    window.attach_flow(FlowStrip::new(screen, side, strip, inset, depth))?;
                } else {
                    unsafe { SetWindowLongPtrW(window.0, GWLP_USERDATA, color) };
                }
                unsafe {
                    SetWindowPos(
                        window.0,
                        Some(HWND_TOPMOST),
                        origin.x,
                        origin.y,
                        strip.width,
                        strip.height,
                        SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    )
                    .map_err(|error| format!("定位荧光边失败：{error}"))?;
                    SetLayeredWindowAttributes(window.0, COLORREF(0), opacity, LWA_ALPHA)
                        .map_err(|error| format!("设置荧光透明度失败：{error}"))?;
                }
                window.exclude_from_capture()?;
                windows.push(window);
            }
            inset += size;
        }
    }
    for window in &windows {
        if !requested.visible() {
            return Ok(Vec::new());
        }
        window.show()?;
    }
    Ok(windows)
}

fn per_pixel_borders(
    class: &WindowClass,
    requested: &Requested,
) -> Result<Vec<BorderWindow>, String> {
    let mut windows = Vec::new();
    for screen in monitors()? {
        if !requested.visible() {
            return Ok(Vec::new());
        }
        let top = class.create(POINT {
            x: screen.left,
            y: screen.top,
        })?;
        let palette = palette_at_dpi(unsafe { GetDpiForWindow(top.0) })?;
        let mut first = Some(top);
        for strip in screen.strips(palette.len() as i32) {
            if strip.width == 0 || strip.height == 0 {
                continue;
            }
            if !requested.visible() {
                return Ok(Vec::new());
            }
            let origin = screen.origin(strip);
            let window = match first.take() {
                Some(top) => top,
                None => class.create(origin)?,
            };
            upload(&window, screen, strip, &palette)?;
            window.exclude_from_capture()?;
            windows.push(window);
        }
    }
    for window in &windows {
        if !requested.visible() {
            return Ok(Vec::new());
        }
        window.show()?;
    }
    Ok(windows)
}

fn monitors() -> Result<Vec<Screen>, String> {
    let mut screens = Vec::new();
    let context = LPARAM(&mut screens as *mut Vec<Screen> as isize);
    if !unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), context) }.as_bool() {
        return Err(format!("枚举荧光显示器失败：{}", Error::from_thread()));
    }
    if screens.is_empty() {
        return Err("找不到可绘制荧光的显示器".into());
    }
    Ok(screens)
}

unsafe extern "system" fn collect_monitor(
    _monitor: HMONITOR,
    _dc: HDC,
    bounds: *mut RECT,
    context: LPARAM,
) -> BOOL {
    if let Some(screen) = unsafe { bounds.as_ref() }.and_then(Screen::from_rect) {
        let screens = unsafe { &mut *(context.0 as *mut Vec<Screen>) };
        if !screens.contains(&screen) {
            screens.push(screen);
        }
    }
    TRUE
}

struct StripDib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl Drop for StripDib {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                let _ = SelectObject(self.dc, self.previous);
            }
            let _ = DeleteDC(self.dc);
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
        }
    }
}

fn upload(
    window: &BorderWindow,
    screen: Screen,
    strip: Strip,
    palette: &[u32],
) -> Result<(), String> {
    let pixel_count = (strip.width as usize)
        .checked_mul(strip.height as usize)
        .filter(|count| *count <= MAX_STRIP_PIXELS)
        .ok_or_else(|| "荧光边条位图超出大小限制".to_string())?;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: strip.width,
            biHeight: -strip.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        return Err(format!("创建荧光位图 DC 失败：{}", Error::from_thread()));
    }
    let mut dib = StripDib {
        dc,
        bitmap: HBITMAP::default(),
        previous: HGDIOBJ::default(),
    };
    let mut bits = ptr::null_mut();
    dib.bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
        .map_err(|error| format!("分配荧光边条位图失败：{error}"))?;
    if bits.is_null() {
        return Err("荧光边条位图没有像素缓冲".into());
    }
    let pixels = unsafe { slice::from_raw_parts_mut(bits.cast::<MaybeUninit<u32>>(), pixel_count) };
    paint_strip(screen, strip, palette, pixels);

    dib.previous = unsafe { SelectObject(dc, HGDIOBJ(dib.bitmap.0)) };
    if dib.previous.is_invalid() {
        return Err(format!("选入荧光位图失败：{}", Error::from_thread()));
    }
    let size = SIZE {
        cx: strip.width,
        cy: strip.height,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        UpdateLayeredWindow(
            window.0,
            None,
            Some(&screen.origin(strip)),
            Some(&size),
            Some(dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    }
    .map_err(|error| format!("提交荧光边条位图失败：{error}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Screen {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

impl Screen {
    fn from_rect(rect: &RECT) -> Option<Self> {
        let width = rect.right.checked_sub(rect.left)?;
        let height = rect.bottom.checked_sub(rect.top)?;
        (width > 0 && height > 0).then_some(Self {
            left: rect.left,
            top: rect.top,
            width,
            height,
        })
    }

    fn origin(self, strip: Strip) -> POINT {
        POINT {
            x: self.left + strip.left,
            y: self.top + strip.top,
        }
    }

    fn strips(self, depth: i32) -> [Strip; 4] {
        let top = depth.min(self.height);
        let bottom = depth.min(self.height - top);
        let middle = self.height - top - bottom;
        let left = depth.min(self.width);
        let right = depth.min(self.width - left);
        [
            Strip {
                left: 0,
                top: 0,
                width: self.width,
                height: top,
            },
            Strip {
                left: 0,
                top: self.height - bottom,
                width: self.width,
                height: bottom,
            },
            Strip {
                left: 0,
                top,
                width: left,
                height: middle,
            },
            Strip {
                left: self.width - right,
                top,
                width: right,
                height: middle,
            },
        ]
    }
}

#[derive(Clone, Copy)]
struct Strip {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

fn core_width(dpi: u32) -> u32 {
    ((4 * dpi + 48) / 96).max(1)
}

fn palette_at_dpi(dpi: u32) -> Result<Vec<u32>, String> {
    if !(1..=960).contains(&dpi) {
        return Err(format!("荧光显示器 DPI 无效：{dpi}"));
    }
    let core = core_width(dpi);
    let depth = ((32 * dpi + 48) / 96).max(core + 2);
    let feather = depth - core - 1;
    Ok((0..depth)
        .map(|distance| {
            if distance < core {
                0xFFE598A0
            } else {
                let remaining = depth - 1 - distance;
                let strength = f64::from(remaining) / f64::from(feather);
                let alpha = (216.0 * strength.powf(1.55)).round() as u32;
                let premultiply = |channel: u32| (channel * alpha + 127) / 255;
                (alpha << 24)
                    | (premultiply(0xF5) << 16)
                    | (premultiply(0xBC) << 8)
                    | premultiply(0xC4)
            }
        })
        .collect())
}

fn paint_strip(screen: Screen, strip: Strip, palette: &[u32], pixels: &mut [MaybeUninit<u32>]) {
    for (row_index, row) in pixels.chunks_exact_mut(strip.width as usize).enumerate() {
        let screen_y = strip.top + row_index as i32;
        let vertical = screen_y.min(screen.height - 1 - screen_y);
        for (column_index, pixel) in row.iter_mut().enumerate() {
            let screen_x = strip.left + column_index as i32;
            let distance = vertical.min(screen_x.min(screen.width - 1 - screen_x));
            pixel.write(palette[distance as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn border_readiness_requires_nonempty_presented_and_verified_strips() {
        let indices = [0, 1, 2, 3];
        let presented = Cell::new(false);
        let count = Cell::new(0);
        verify_borders(
            &indices,
            || {
                presented.set(true);
                Ok(())
            },
            |_| {
                assert!(presented.get());
                count.set(count.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count.get(), indices.len());
        assert!(verify_borders::<usize>(&[], || panic!(), |_| panic!()).is_err());
        assert!(verify_borders(&indices, || Err("present".into()), |_| panic!()).is_err());
        let hidden = |index: &usize| {
            if *index == 3 {
                Err("hidden".into())
            } else {
                Ok(())
            }
        };
        assert!(verify_borders(&indices, || Ok(()), hidden).is_err());
    }

    #[test]
    fn a_wake_request_is_not_a_visible_border_and_late_readiness_cannot_resume() {
        let budget = Duration::from_millis(50);
        let cancel = AtomicBool::new(false);
        let (sender, receipt) = mpsc::channel();
        assert!(wait_for_border(&receipt, &cancel, Duration::ZERO).is_err());
        sender.send(Err("paint".into())).unwrap();
        assert_eq!(
            wait_for_border(&receipt, &cancel, budget).unwrap_err(),
            "paint"
        );
        sender.send(Ok(())).unwrap();
        assert!(wait_for_border(&receipt, &cancel, budget).is_ok());
        sender.send(Ok(())).unwrap();
        cancel.store(true, Ordering::Release);
        assert!(wait_for_border(&receipt, &cancel, budget).is_err());
        let (sender, receipt) = mpsc::channel();
        drop(sender);
        assert!(wait_for_border(&receipt, &AtomicBool::new(false), budget).is_err());
    }

    #[test]
    fn palette_is_premultiplied_and_fades_inward_at_each_dpi() {
        let palette = palette_at_dpi(96).unwrap();
        assert_eq!(palette.len(), 32);
        assert_eq!(palette[0].to_le_bytes(), [160, 152, 229, 255]);
        assert_eq!(palette[..4], [0xFFE598A0; 4]);
        assert_eq!(palette[4].to_le_bytes(), [166, 159, 208, 216]);
        assert_eq!(palette[31], 0);
        for pair in palette.windows(2) {
            assert!(pair[0] >> 24 >= pair[1] >> 24);
        }
        let scaled = palette_at_dpi(144).unwrap();
        assert_eq!(scaled.len(), 48);
        assert_eq!(scaled[..6], [0xFFE598A0; 6]);
        assert_eq!(scaled[6] >> 24, 216);
        assert_eq!(scaled[26] >> 24, 77);
        assert_eq!(scaled[47], 0);
        assert!(palette_at_dpi(0).is_err());
    }

    #[test]
    fn strips_cover_only_the_border_with_negative_origins_and_no_overlap() {
        let palette = palette_at_dpi(96).unwrap();
        for (width, height) in [(40, 38), (18, 38), (40, 13)] {
            let screen = Screen::from_rect(&RECT {
                left: -200,
                top: -80,
                right: -200 + width,
                bottom: -80 + height,
            })
            .unwrap();
            let mut covered = vec![None; (width * height) as usize];
            for strip in screen.strips(palette.len() as i32) {
                if strip.width == 0 || strip.height == 0 {
                    continue;
                }
                let origin = screen.origin(strip);
                assert_eq!((origin.x, origin.y), (-200 + strip.left, -80 + strip.top));
                let count = (strip.width * strip.height) as usize;
                let marker = 0x12345678;
                let mut buffer = vec![MaybeUninit::new(marker); count + 2];
                paint_strip(screen, strip, &palette, &mut buffer[1..count + 1]);
                assert_eq!(unsafe { buffer[0].assume_init() }, marker);
                assert_eq!(unsafe { buffer[count + 1].assume_init() }, marker);
                for row_idx in 0..strip.height {
                    for col_idx in 0..strip.width {
                        let source = 1 + (row_idx * strip.width + col_idx) as usize;
                        let dest = ((strip.top + row_idx) * width + strip.left + col_idx) as usize;
                        assert_eq!(
                            covered[dest].replace(unsafe { buffer[source].assume_init() }),
                            None
                        );
                    }
                }
            }
            for row_idx in 0..height {
                for col_idx in 0..width {
                    let distance = row_idx
                        .min(height - 1 - row_idx)
                        .min(col_idx.min(width - 1 - col_idx));
                    assert_eq!(
                        covered[(row_idx * width + col_idx) as usize],
                        palette.get(distance as usize).copied()
                    );
                }
            }
        }
    }
}
