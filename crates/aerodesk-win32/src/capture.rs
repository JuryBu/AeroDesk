use std::time::{Duration, Instant};
use std::{fmt, ptr, slice, thread};

use aerodesk_protocol::{ImagePayload, MAX_JSONL_LINE_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use windows::core::{Error as WinError, Interface};
use windows::Win32::Foundation::{HGLOBAL, HMODULE, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

mod matching;
mod zoom;

pub(crate) const FRAME_LIFETIME: Duration = Duration::from_secs(30);
const FIRST_FRAME_BUDGET: Duration = Duration::from_millis(750);
const POINTER_RETRY_DELAY: Duration = Duration::from_millis(8);
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_EDGE: i32 = 16_384;
const PIXEL_BYTES: usize = 4;
const MAX_PNG_BYTES: u64 = ((MAX_JSONL_LINE_BYTES - 64 * 1024) / 4 * 3) as u64;

#[derive(Default)]
pub struct Capture {
    frame: Option<Frame>,
    factory: Option<IDXGIFactory1>,
    original: Option<(String, Instant)>,
    baseline: Option<matching::Baseline>,
}

impl Capture {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.original = None;
        self.baseline = None;
        self.frame = None;
        self.factory = None;
    }

    pub fn grab(&mut self, snapshot_id: &str, bounds: [i32; 4]) -> Result<ImagePayload, String> {
        self.original = None;
        self.baseline = None;
        let bounds = Rect::requested(bounds).map_err(|error| error.to_string())?;
        {
            let _dpi = PhysicalDpi::enter()?;
            let started_at = Instant::now();
            if let Err(error) = self.refresh(bounds, started_at) {
                self.reset();
                if !error.retryable() {
                    return Err(error.to_string());
                }
                if let Err(error) = self.refresh(bounds, started_at) {
                    self.reset();
                    return Err(format!("重建 DXGI 抓帧后仍失败：{error}"));
                }
            }
        }
        let frame = self.frame.as_mut().ok_or("没有可编码的桌面帧")?;
        let [width, height] = bounds.size();
        if frame.encoded.is_none() {
            frame.encoded = Some(encode_png(
                width,
                height,
                &frame.pixels,
                width as usize * PIXEL_BYTES,
            )?);
        }
        self.original = Some((snapshot_id.into(), Instant::now()));
        Ok(ImagePayload {
            image_id: format!("{snapshot_id}:image"),
            mime_type: "image/png".into(),
            width,
            height,
            virtual_origin: [bounds.left, bounds.top],
            scale: [1.0, 1.0],
            data_base64: frame.encoded.as_ref().ok_or("PNG 编码结果缺失")?.clone(),
        })
    }

    fn refresh(&mut self, bounds: Rect, started_at: Instant) -> GrabResult<()> {
        if self
            .factory
            .as_ref()
            .is_some_and(|factory| !unsafe { factory.IsCurrent() }.as_bool())
        {
            self.reset();
        }
        if self.factory.is_none() {
            self.factory = Some(win("CreateDXGIFactory1", unsafe { CreateDXGIFactory1() })?);
        }
        let targets = outputs_for(self.factory.as_ref().unwrap(), bounds)?;
        let keep_frame = self.frame.as_ref().is_some_and(|frame| {
            frame.bounds == bounds
                && frame.same_outputs(&targets)
                && frame.outputs.iter().all(|output| output.has_pixels)
        });
        if !keep_frame {
            self.frame = None;
            self.frame = Some(Frame::open(bounds, targets)?);
        }
        let frame = self.frame.as_mut().unwrap();
        let stride = bounds.size()[0] as usize * PIXEL_BYTES;
        for output in &mut frame.outputs {
            if output.refresh(&mut frame.pixels, stride, started_at)? {
                frame.encoded = None;
            }
        }
        Ok(())
    }
}

struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    fn enter() -> Result<Self, String> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(format!(
                "不能设定抓帧线程的物理像素坐标：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self(previous))
    }
}

impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

type GrabResult<T> = Result<T, GrabError>;

#[derive(Debug)]
enum GrabError {
    Windows(&'static str, WinError),
    Changed,
    FirstFrameUnavailable,
    Invalid(&'static str),
}

impl GrabError {
    fn retryable(&self) -> bool {
        match self {
            Self::Changed => true,
            Self::Windows(_, error) => matches!(
                error.code(),
                DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
            ),
            Self::FirstFrameUnavailable | Self::Invalid(_) => false,
        }
    }
}

impl fmt::Display for GrabError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows(operation, error) => write!(formatter, "{operation} 失败：{error}"),
            Self::Changed => formatter.write_str("DXGI 帧与当前显示器布局不一致"),
            Self::FirstFrameUnavailable => {
                formatter.write_str("DXGI 首帧不可用：等待期间未收到桌面图像更新")
            }
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

fn win<T>(operation: &'static str, result: windows::core::Result<T>) -> GrabResult<T> {
    result.map_err(|error| GrabError::Windows(operation, error))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn requested([left, top, width, height]: [i32; 4]) -> GrabResult<Self> {
        if width <= 0 || height <= 0 {
            return Err(GrabError::Invalid("抓取区域须有正的宽和高"));
        }
        if width > MAX_EDGE || height > MAX_EDGE || width as u64 * height as u64 > MAX_PIXELS {
            return Err(GrabError::Invalid("抓取区域超过像素上限，请缩小区域"));
        }
        let right = left
            .checked_add(width)
            .ok_or(GrabError::Invalid("抓取区域横坐标溢出"))?;
        let bottom = top
            .checked_add(height)
            .ok_or(GrabError::Invalid("抓取区域纵坐标溢出"))?;
        Ok(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    fn size(self) -> [u32; 2] {
        [
            self.right.abs_diff(self.left),
            self.bottom.abs_diff(self.top),
        ]
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let overlap = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (overlap.right > overlap.left && overlap.bottom > overlap.top).then_some(overlap)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rotation {
    Upright,
    Clockwise,
    HalfTurn,
    CounterClockwise,
}

impl Rotation {
    fn from_dxgi(rotation: DXGI_MODE_ROTATION) -> GrabResult<Self> {
        match rotation {
            DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED => Ok(Self::Upright),
            DXGI_MODE_ROTATION_ROTATE90 => Ok(Self::Clockwise),
            DXGI_MODE_ROTATION_ROTATE180 => Ok(Self::HalfTurn),
            DXGI_MODE_ROTATION_ROTATE270 => Ok(Self::CounterClockwise),
            _ => Err(GrabError::Invalid("显示器报告了未知的 DXGI 旋转方向")),
        }
    }

    fn surface_size(self, [width, height]: [u32; 2]) -> [u32; 2] {
        match self {
            Self::Upright | Self::HalfTurn => [width, height],
            Self::Clockwise | Self::CounterClockwise => [height, width],
        }
    }

    fn source_box(self, monitor: Rect, overlap: Rect) -> D3D11_BOX {
        let [width, height] = monitor.size();
        let left = overlap.left.abs_diff(monitor.left);
        let top = overlap.top.abs_diff(monitor.top);
        let right = overlap.right.abs_diff(monitor.left);
        let bottom = overlap.bottom.abs_diff(monitor.top);
        let [left, top, right, bottom] = match self {
            Self::Upright => [left, top, right, bottom],
            Self::Clockwise => [top, width - right, bottom, width - left],
            Self::HalfTurn => [width - right, height - bottom, width - left, height - top],
            Self::CounterClockwise => [height - bottom, left, height - top, right],
        };
        D3D11_BOX {
            left,
            top,
            right,
            bottom,
            front: 0,
            back: 1,
        }
    }

    fn destination(self, col: usize, row: usize, width: usize, height: usize) -> [usize; 2] {
        match self {
            Self::Upright => [col, row],
            Self::Clockwise => [height - 1 - row, col],
            Self::HalfTurn => [width - 1 - col, height - 1 - row],
            Self::CounterClockwise => [row, width - 1 - col],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OutputKey {
    adapter: (u32, i32),
    monitor: usize,
    name: [u16; 32],
    rect: Rect,
    rotation: Rotation,
}

struct Target {
    key: OutputKey,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    overlap: Rect,
}

fn outputs_for(factory: &IDXGIFactory1, bounds: Rect) -> GrabResult<Vec<Target>> {
    let mut targets: Vec<Target> = Vec::new();
    for adapter_index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(GrabError::Windows("EnumAdapters1", error)),
        };
        let luid = win("IDXGIAdapter1::GetDesc1", unsafe { adapter.GetDesc1() })?.AdapterLuid;
        for output_index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(GrabError::Windows("EnumOutputs", error)),
            };
            let desc = win("IDXGIOutput::GetDesc", unsafe { output.GetDesc() })?;
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let coord = desc.DesktopCoordinates;
            let rect = Rect {
                left: coord.left,
                top: coord.top,
                right: coord.right,
                bottom: coord.bottom,
            };
            let Some(overlap) = rect.intersect(bounds) else {
                continue;
            };
            if targets.iter().any(|target| target.key.rect == rect) {
                continue;
            }
            if targets
                .iter()
                .any(|target| target.overlap.intersect(overlap).is_some())
            {
                return Err(GrabError::Invalid("显示器布局部分重叠，无法唯一拼接该区域"));
            }
            targets.push(Target {
                key: OutputKey {
                    adapter: (luid.LowPart, luid.HighPart),
                    monitor: desc.Monitor.0 as usize,
                    name: desc.DeviceName,
                    rect,
                    rotation: Rotation::from_dxgi(desc.Rotation)?,
                },
                adapter: adapter.clone(),
                output,
                overlap,
            });
        }
    }
    if targets.is_empty() {
        return Err(GrabError::Invalid("抓取区域未覆盖任何启用的显示器"));
    }
    Ok(targets)
}

struct Frame {
    bounds: Rect,
    outputs: Vec<OutputCapture>,
    pixels: Vec<u8>,
    encoded: Option<String>,
}

impl Frame {
    fn same_outputs(&self, targets: &[Target]) -> bool {
        self.outputs
            .iter()
            .map(|output| output.key)
            .eq(targets.iter().map(|target| target.key))
    }

    fn open(bounds: Rect, targets: Vec<Target>) -> GrabResult<Self> {
        let [width, height] = bounds.size();
        let length = width as usize * height as usize * PIXEL_BYTES;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(length)
            .map_err(|_| GrabError::Invalid("不能为抓取区域分配像素缓冲"))?;
        pixels.resize(length, 0);

        let mut devices: Vec<((u32, i32), Device)> = Vec::new();
        let mut outputs = Vec::with_capacity(targets.len());
        for target in targets {
            let device = match devices.iter().find(|(key, _)| *key == target.key.adapter) {
                Some((_, device)) => device.clone(),
                None => {
                    let device = Device::open(&target.adapter)?;
                    devices.push((target.key.adapter, device.clone()));
                    device
                }
            };
            outputs.push(OutputCapture::open(bounds, target, device)?);
        }
        Ok(Self {
            bounds,
            outputs,
            pixels,
            encoded: None,
        })
    }
}

#[derive(Clone)]
struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl Device {
    fn open(adapter: &IDXGIAdapter1) -> GrabResult<Self> {
        let mut device = None;
        let mut context = None;
        win("D3D11CreateDevice", unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        })?;
        Ok(Self {
            device: device.ok_or(GrabError::Invalid("D3D11 未返回设备"))?,
            context: context.ok_or(GrabError::Invalid("D3D11 未返回设备上下文"))?,
        })
    }
}

struct Tile {
    source: D3D11_BOX,
    dest: [usize; 2],
    rotation: Rotation,
}

impl Tile {
    fn new(bounds: Rect, monitor: Rect, overlap: Rect, rotation: Rotation) -> Self {
        Self {
            source: rotation.source_box(monitor, overlap),
            dest: [
                overlap.left.abs_diff(bounds.left) as usize,
                overlap.top.abs_diff(bounds.top) as usize,
            ],
            rotation,
        }
    }

    fn size(&self) -> [u32; 2] {
        [
            self.source.right - self.source.left,
            self.source.bottom - self.source.top,
        ]
    }

    fn paint<'row>(&self, canvas: &mut [u8], stride: usize, rows: impl Fn(usize) -> &'row [u8]) {
        let [width, height] = self.size().map(|extent| extent as usize);
        let [dest_left, dest_top] = self.dest;
        for row in 0..height {
            let source = rows(row);
            if self.rotation == Rotation::Upright {
                let start = (dest_top + row) * stride + dest_left * PIXEL_BYTES;
                let dest = &mut canvas[start..start + width * PIXEL_BYTES];
                dest.copy_from_slice(source);
                for alpha in dest[3..].iter_mut().step_by(PIXEL_BYTES) {
                    *alpha = 255;
                }
            } else {
                for (col, pixel) in source.chunks_exact(PIXEL_BYTES).enumerate() {
                    let [dest_x, dest_y] = self.rotation.destination(col, row, width, height);
                    let index = (dest_top + dest_y) * stride + (dest_left + dest_x) * PIXEL_BYTES;
                    canvas[index..index + PIXEL_BYTES]
                        .copy_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FrameAction {
    Copy,
    Reuse,
    Retry,
    Unavailable,
}

fn frame_action(info: Option<&DXGI_OUTDUPL_FRAME_INFO>, has_pixels: bool) -> FrameAction {
    match info {
        Some(info) if info.LastPresentTime != 0 => FrameAction::Copy,
        _ if has_pixels => FrameAction::Reuse,
        Some(_) => FrameAction::Retry,
        None => FrameAction::Unavailable,
    }
}

fn acquire_wait_ms(has_pixels: bool, elapsed: Duration) -> Option<u32> {
    if has_pixels {
        return Some(0);
    }
    let remaining_ms = FIRST_FRAME_BUDGET.saturating_sub(elapsed).as_millis() as u32;
    (remaining_ms != 0).then_some(remaining_ms)
}

struct OutputCapture {
    key: OutputKey,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    device: Device,
    tile: Tile,
    has_pixels: bool,
}

impl OutputCapture {
    fn open(bounds: Rect, target: Target, device: Device) -> GrabResult<Self> {
        let key = target.key;
        let output: IDXGIOutput1 = win("IDXGIOutput1", target.output.cast())?;
        let duplication = win("DuplicateOutput", unsafe {
            output.DuplicateOutput(&device.device)
        })?;
        let desc = unsafe { duplication.GetDesc() };
        if Rotation::from_dxgi(desc.Rotation)? != key.rotation {
            return Err(GrabError::Changed);
        }
        let tile = Tile::new(bounds, key.rect, target.overlap, key.rotation);
        let [width, height] = tile.size();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        win("CreateTexture2D", unsafe {
            device
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
        })?;
        let staging = staging.ok_or(GrabError::Invalid("D3D11 未返回裁片纹理"))?;
        Ok(Self {
            key,
            duplication,
            staging,
            device,
            tile,
            has_pixels: false,
        })
    }

    fn refresh(
        &mut self,
        canvas: &mut [u8],
        stride: usize,
        started_at: Instant,
    ) -> GrabResult<bool> {
        let copied = self
            .read_update(self.has_pixels, started_at, |resource| {
                let texture = self.desktop_texture(resource)?;
                let mapped = self.map_tile(&texture, &self.tile)?;
                self.tile.paint(canvas, stride, |row| mapped.row(row));
                Ok(())
            })?
            .is_some();
        self.has_pixels |= copied;
        Ok(copied)
    }

    fn read_update<Value>(
        &self,
        has_baseline: bool,
        started_at: Instant,
        mut read: impl FnMut(&IDXGIResource) -> GrabResult<Value>,
    ) -> GrabResult<Option<Value>> {
        loop {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let wait_ms = acquire_wait_ms(has_baseline, started_at.elapsed())
                .ok_or(GrabError::FirstFrameUnavailable)?;
            let acquired = match unsafe {
                self.duplication
                    .AcquireNextFrame(wait_ms, &mut info, &mut resource)
            } {
                Ok(()) => Some(AcquiredFrame {
                    duplication: &self.duplication,
                    held: true,
                }),
                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => None,
                Err(error) => return Err(GrabError::Windows("AcquireNextFrame", error)),
            };
            let action = frame_action(acquired.is_some().then_some(&info), has_baseline);
            let update = if action == FrameAction::Copy {
                resource
                    .as_ref()
                    .ok_or(GrabError::Invalid("DXGI 抓帧没有返回屏幕纹理"))
                    .and_then(&mut read)
                    .map(Some)
            } else {
                Ok(None)
            };
            drop(resource);
            if let Some(acquired) = acquired {
                acquired.release()?;
            }
            match action {
                FrameAction::Copy | FrameAction::Reuse => return update,
                FrameAction::Retry => {
                    let remaining = FIRST_FRAME_BUDGET.saturating_sub(started_at.elapsed());
                    if remaining < POINTER_RETRY_DELAY + Duration::from_millis(1) {
                        return Err(GrabError::FirstFrameUnavailable);
                    }
                    thread::sleep(POINTER_RETRY_DELAY);
                }
                FrameAction::Unavailable => return Err(GrabError::FirstFrameUnavailable),
            }
        }
    }

    fn desktop_texture(&self, resource: &IDXGIResource) -> GrabResult<ID3D11Texture2D> {
        let texture: ID3D11Texture2D = win("ID3D11Texture2D", resource.cast())?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if [desc.Width, desc.Height] != self.key.rotation.surface_size(self.key.rect.size()) {
            return Err(GrabError::Changed);
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.SampleDesc.Count != 1 {
            return Err(GrabError::Invalid("DXGI 屏幕纹理不符合 BGRA 单采样格式"));
        }
        Ok(texture)
    }

    fn map_tile(&self, texture: &ID3D11Texture2D, tile: &Tile) -> GrabResult<MappedTexture<'_>> {
        let context = &self.device.context;
        unsafe {
            context.CopySubresourceRegion(
                &self.staging,
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&tile.source),
            );
        }
        MappedTexture::read(context, &self.staging, tile.size())
    }
}

struct AcquiredFrame<'duplication> {
    duplication: &'duplication IDXGIOutputDuplication,
    held: bool,
}

impl AcquiredFrame<'_> {
    fn release(mut self) -> GrabResult<()> {
        self.held = false;
        win("ReleaseFrame", unsafe { self.duplication.ReleaseFrame() })
    }
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        if self.held {
            let _ = unsafe { self.duplication.ReleaseFrame() };
        }
    }
}

fn mapped_span(pitch: usize, row_bytes: usize, rows: usize) -> Option<usize> {
    if pitch < row_bytes || row_bytes == 0 {
        return None;
    }
    pitch
        .checked_mul(rows.checked_sub(1)?)?
        .checked_add(row_bytes)
        .filter(|span| *span <= isize::MAX as usize)
}

struct MappedTexture<'texture> {
    context: &'texture ID3D11DeviceContext,
    texture: &'texture ID3D11Texture2D,
    mapping: D3D11_MAPPED_SUBRESOURCE,
    row_bytes: usize,
    height: usize,
}

impl<'texture> MappedTexture<'texture> {
    fn read(
        context: &'texture ID3D11DeviceContext,
        texture: &'texture ID3D11Texture2D,
        [width, height]: [u32; 2],
    ) -> GrabResult<Self> {
        let mut mapping = D3D11_MAPPED_SUBRESOURCE::default();
        win("Map", unsafe {
            context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapping))
        })?;
        let mapped = Self {
            context,
            texture,
            mapping,
            row_bytes: width as usize * PIXEL_BYTES,
            height: height as usize,
        };
        if mapped.mapping.pData.is_null()
            || mapped_span(
                mapped.mapping.RowPitch as usize,
                mapped.row_bytes,
                mapped.height,
            )
            .is_none()
        {
            return Err(GrabError::Invalid("D3D11 裁片映射的地址或行跨度无效"));
        }
        Ok(mapped)
    }

    fn row(&self, row: usize) -> &[u8] {
        assert!(row < self.height);
        let offset = row * self.mapping.RowPitch as usize;
        unsafe {
            slice::from_raw_parts(self.mapping.pData.cast::<u8>().add(offset), self.row_bytes)
        }
    }
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

struct ComScope(bool);

impl ComScope {
    fn enter() -> windows::core::Result<Self> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        result.ok()?;
        Ok(Self(true))
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn encode_png(width: u32, height: u32, pixels: &[u8], stride: usize) -> Result<String, String> {
    fn wic_error(error: WinError) -> String {
        format!("WIC PNG 编码失败：{error}")
    }
    let _com = ComScope::enter().map_err(wic_error)?;
    let factory: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(wic_error)?;
    let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }.map_err(wic_error)?;
    let encoder = unsafe { factory.CreateEncoder(&GUID_ContainerFormatPng, ptr::null()) }
        .map_err(wic_error)?;
    unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }.map_err(wic_error)?;
    let mut frame = None;
    let mut options = None;
    unsafe { encoder.CreateNewFrame(&mut frame, &mut options) }.map_err(wic_error)?;
    let frame = frame.ok_or("WIC 没有返回 PNG 帧编码器")?;
    unsafe { frame.Initialize(options.as_ref()) }.map_err(wic_error)?;
    unsafe { frame.SetSize(width, height) }.map_err(wic_error)?;
    let mut format = GUID_WICPixelFormat32bppBGRA;
    unsafe { frame.SetPixelFormat(&mut format) }.map_err(wic_error)?;
    if format != GUID_WICPixelFormat32bppBGRA {
        return Err("WIC PNG 编码器不接受 BGRA，不能保留像素与透明区".into());
    }
    let row_bytes = width as usize * PIXEL_BYTES;
    if row_bytes == stride {
        let source = pixels
            .get(..row_bytes * height as usize)
            .ok_or("像素数据不足")?;
        unsafe { frame.WritePixels(height, row_bytes as u32, source) }.map_err(wic_error)?;
    } else {
        for offset in 0..height as usize {
            let start = offset * stride;
            let row = pixels
                .get(start..start + row_bytes)
                .ok_or("原图缺少裁片像素")?;
            unsafe { frame.WritePixels(1, row_bytes as u32, row) }.map_err(wic_error)?;
        }
    }
    unsafe { frame.Commit() }.map_err(wic_error)?;
    unsafe { encoder.Commit() }.map_err(wic_error)?;
    let mut length = 0;
    unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut length)) }.map_err(wic_error)?;
    if length == 0 || length > MAX_PNG_BYTES {
        return Err("PNG 输出为空或超过单条回包上限，请缩小抓取区域".into());
    }
    let mut png = Vec::<u8>::new();
    png.try_reserve_exact(length as usize)
        .map_err(|_| "不能为 PNG 回包分配缓冲")?;
    png.resize(length as usize, 0);
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }.map_err(wic_error)?;
    let mut read = 0;
    unsafe { stream.Read(png.as_mut_ptr().cast(), length as u32, Some(&mut read)) }
        .ok()
        .map_err(wic_error)?;
    if u64::from(read) != length || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("WIC 返回的 PNG 不完整".into());
    }
    Ok(STANDARD.encode(png))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_pointer_updates_never_seed_desktop_pixels() {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        assert_eq!(frame_action(Some(&info), false), FrameAction::Retry);
        info.LastMouseUpdateTime = 42;
        assert_eq!(frame_action(Some(&info), false), FrameAction::Retry);
        assert_eq!(frame_action(Some(&info), true), FrameAction::Reuse);
        info.LastPresentTime = 43;
        assert_eq!(frame_action(Some(&info), false), FrameAction::Copy);
        assert_eq!(frame_action(Some(&info), true), FrameAction::Copy);
    }

    #[test]
    fn dxgi_timeout_reuses_only_initialized_pixels() {
        assert_eq!(frame_action(None, false), FrameAction::Unavailable);
        assert_eq!(frame_action(None, true), FrameAction::Reuse);
    }

    #[test]
    fn dxgi_first_frame_budget_expires_without_a_nonblocking_cold_poll() {
        assert_eq!(acquire_wait_ms(false, Duration::ZERO), Some(750));
        assert_eq!(
            acquire_wait_ms(false, Duration::from_millis(200)),
            Some(550)
        );
        assert_eq!(acquire_wait_ms(false, Duration::from_millis(749)), Some(1));
        assert_eq!(acquire_wait_ms(false, Duration::from_micros(749_500)), None);
        assert_eq!(acquire_wait_ms(false, Duration::from_millis(750)), None);
        assert_eq!(acquire_wait_ms(false, Duration::from_millis(751)), None);
        assert_eq!(acquire_wait_ms(true, Duration::from_millis(751)), Some(0));
    }

    fn rect(bounds: [i32; 4]) -> Rect {
        Rect::requested(bounds).ok().unwrap()
    }

    #[test]
    fn rejects_empty_overflowing_and_oversized_bounds() {
        assert!(Rect::requested([0, 0, 0, 10]).is_err());
        assert!(Rect::requested([0, 0, 10, -1]).is_err());
        assert!(Rect::requested([i32::MAX, 0, 2, 2]).is_err());
        assert!(Rect::requested([0, 0, 8192, 4096]).is_err());
        assert!(Rect::requested([-3840, -2160, 7680, 2160]).is_ok());
    }

    #[test]
    fn blits_padded_rows_in_all_four_orientations() {
        let rows = [
            [1, 11, 21, 0, 2, 12, 22, 0, 3, 13, 23, 0, 99, 99, 99, 99],
            [4, 14, 24, 0, 5, 15, 25, 0, 6, 16, 26, 0, 99, 99, 99, 99],
        ];
        let cases = [
            (Rotation::Upright, 3, 2, [1, 2, 3, 4, 5, 6]),
            (Rotation::Clockwise, 2, 3, [4, 1, 5, 2, 6, 3]),
            (Rotation::HalfTurn, 3, 2, [6, 5, 4, 3, 2, 1]),
            (Rotation::CounterClockwise, 2, 3, [3, 6, 2, 5, 1, 4]),
        ];
        for (rotation, width, height, expected) in cases {
            let monitor = rect([-3, -2, width, height]);
            let tile = Tile::new(monitor, monitor, monitor, rotation);
            assert_eq!(tile.size(), [3, 2]);
            let mut out = [0; 24];
            tile.paint(&mut out, width as usize * PIXEL_BYTES, |row| {
                &rows[row][..12]
            });
            for (pixel, blue) in out.chunks_exact(PIXEL_BYTES).zip(expected) {
                assert_eq!(pixel, &[blue, blue + 10, blue + 20, 255]);
            }
        }
        assert_eq!(mapped_span(16, 12, 2), Some(28));
        assert_eq!(mapped_span(11, 12, 2), None);
        assert_eq!(mapped_span(usize::MAX, 12, 2), None);
    }

    #[test]
    fn crops_rotated_output_before_stitching_across_negative_origin() {
        let bounds = rect([-3, -2, 5, 4]);
        let portrait = rect([-4, -3, 4, 6]);
        let landscape = rect([0, -1, 4, 4]);
        let portrait_tile = Tile::new(
            bounds,
            portrait,
            bounds.intersect(portrait).unwrap(),
            Rotation::Clockwise,
        );
        let source = portrait_tile.source;
        assert_eq!(
            [source.left, source.top, source.right, source.bottom],
            [1, 0, 5, 3]
        );
        assert_eq!(portrait_tile.dest, [0, 0]);
        let landscape_tile = Tile::new(
            bounds,
            landscape,
            bounds.intersect(landscape).unwrap(),
            Rotation::Upright,
        );
        assert_eq!(landscape_tile.dest, [3, 1]);
        let mut out = [0; 80];
        let portrait_row = [1; 16];
        let landscape_row = [2; 8];
        portrait_tile.paint(&mut out, 20, |_| &portrait_row);
        landscape_tile.paint(&mut out, 20, |_| &landscape_row);
        assert_eq!(&out[8..16], &[1, 1, 1, 255, 0, 0, 0, 0]);
        assert_eq!(&out[28..36], &[1, 1, 1, 255, 2, 2, 2, 255]);
    }
}
