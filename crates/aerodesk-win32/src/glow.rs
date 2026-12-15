use std::cell::Cell;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};

use aerodesk_protocol::GlowVisualState;
use windows::core::{w, Error, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, TRUE, WAIT_FAILED,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC, DeleteObject,
    EndPaint, EnumDisplayMonitors, FillRect, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE};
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

const CLASS_NAME: PCWSTR = w!("AeroDesk.Glow.Border");
const HIDDEN: u8 = 0;
const VISIBLE: u8 = 1;
const STOPPED: u8 = 2;
const MAX_STRIP_PIXELS: usize = 4 * 1024 * 1024;

thread_local! {
    static LAYOUT_CHANGED: Cell<bool> = const { Cell::new(false) };
}

pub struct Glow {
    requested: Arc<Requested>,
    worker: Option<JoinHandle<()>>,
}

impl Glow {
    pub fn start() -> Result<Self, String> {
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| format!("创建荧光唤醒事件失败：{error}"))?;
        let requested = Arc::new(Requested {
            wake: unsafe { OwnedHandle::from_raw_handle(event.0) },
            state: AtomicU8::new(HIDDEN),
            error: OnceLock::new(),
        });
        let worker_request = Arc::clone(&requested);
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("aerodesk-glow".into())
            .spawn(move || {
                let class = match WindowClass::register() {
                    Ok(class) => class,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_ok() {
                    if let Err(error) = run(&class, &worker_request) {
                        eprintln!("屏幕边缘提示未显示：{error}");
                        let _ = worker_request.error.set(error);
                    }
                }
                worker_request.state.store(STOPPED, Ordering::Release);
            })
            .map_err(|error| format!("启动荧光线程失败：{error}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                requested,
                worker: Some(worker),
            }),
            result => {
                let _ = worker.join();
                Err(match result {
                    Ok(Err(error)) => error,
                    _ => "荧光线程未完成初始化".into(),
                })
            }
        }
    }

    pub fn set(&self, state: GlowVisualState) -> Result<(), String> {
        let next = match state {
            GlowVisualState::Hidden => HIDDEN,
            GlowVisualState::ActiveMonochrome | GlowVisualState::ActiveFlowing => VISIBLE,
        };
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(self.requested.stopped_error());
        }
        let previous = self
            .requested
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current != STOPPED).then_some(next)
            })
            .map_err(|_| self.requested.stopped_error())?;
        if previous != next {
            self.requested.signal()?;
        }
        Ok(())
    }
}

impl Drop for Glow {
    fn drop(&mut self) {
        self.requested.state.store(STOPPED, Ordering::Release);
        let _ = self.requested.signal();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Requested {
    wake: OwnedHandle,
    state: AtomicU8,
    error: OnceLock<String>,
}

impl Requested {
    fn handle(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn signal(&self) -> Result<(), String> {
        unsafe { SetEvent(self.handle()) }.map_err(|error| format!("唤醒荧光线程失败：{error}"))
    }

    fn visible(&self) -> bool {
        self.state.load(Ordering::Acquire) == VISIBLE
    }

    fn stopped_error(&self) -> String {
        self.error
            .get()
            .cloned()
            .unwrap_or_else(|| "荧光线程已停止".into())
    }
}

fn run(class: &WindowClass, requested: &Requested) -> Result<(), String> {
    let mut windows = Vec::new();
    let handles = [requested.handle()];
    loop {
        match requested.state.load(Ordering::Acquire) {
            STOPPED => return Ok(()),
            HIDDEN => windows.clear(),
            _ => {}
        }
        if !dispatch_messages() {
            return Ok(());
        }
        let layout_changed = LAYOUT_CHANGED.with(Cell::take);
        if requested.visible() && (windows.is_empty() || layout_changed) {
            windows.clear();
            windows = show_borders(class, requested)?;
        }
        let ready = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if ready == WAIT_FAILED {
            return Err(format!("等待荧光消息失败：{}", Error::from_thread()));
        }
        if ready.0 > WAIT_OBJECT_0.0 + 1 {
            return Err(format!("意外的荧光等待结果：{}", ready.0));
        }
    }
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
            if color != 0 && !dc.is_invalid() {
                let brush = CreateSolidBrush(COLORREF(color as u32));
                if !brush.is_invalid() {
                    FillRect(dc, &paint.rcPaint, brush);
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
        Ok(BorderWindow(window))
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(CLASS_NAME, Some(self.0)) };
    }
}

struct BorderWindow(HWND);

impl BorderWindow {
    fn exclude_from_capture(&self) -> Result<(), String> {
        unsafe { SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE) }
            .map_err(|error| format!("设置荧光边条抓屏排除失败：{error}"))?;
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
        .map_err(|error| format!("显示荧光边条失败：{error}"))
    }
}

impl Drop for BorderWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn show_borders(class: &WindowClass, requested: &Requested) -> Result<Vec<BorderWindow>, String> {
    match per_pixel_borders(class, requested) {
        Err(error) if error.starts_with("设置荧光边条抓屏排除失败") => {
            uniform_borders(class, requested)
        }
        other => other,
    }
}

fn uniform_borders(
    class: &WindowClass,
    requested: &Requested,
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
            let size = if inset == 0 {
                core
            } else {
                ((depth - core + 11) / 12).min(depth - 1 - inset)
            };
            let color = if inset == 0 { 0x00a098e5 } else { 0x00c4bcf5 };
            let opacity = (palette[(inset + (size - 1) / 2) as usize] >> 24) as u8;
            for strip in inner.strips(size) {
                if strip.width == 0 || strip.height == 0 || opacity == 0 {
                    continue;
                }
                let origin = inner.origin(strip);
                let window = class.create(origin)?;
                unsafe {
                    SetWindowLongPtrW(window.0, GWLP_USERDATA, color);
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
