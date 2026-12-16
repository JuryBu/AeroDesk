use std::{mem::ManuallyDrop, ptr};

use aerodesk_protocol::{ImagePayload, MAX_JSONL_LINE_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use windows::core::{Error as WinError, GUID, PWSTR};
use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_VendorMicrosoft, GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_R4};

use super::{mapped_span, Frame, PIXEL_BYTES};

pub(super) const DEFAULT_OVERVIEW_EDGE: u32 = 1_280;
const JPEG_QUALITY: f32 = 0.82;
const BGR_BYTES: usize = 3;
const MAX_ENCODED_BYTES: u64 = ((MAX_JSONL_LINE_BYTES - 64 * 1024) / 4 * 3) as u64;

impl Frame {
    #[cfg(test)]
    pub(super) fn overview(&mut self, snapshot_id: &str) -> Result<ImagePayload, String> {
        self.overview_at(snapshot_id, DEFAULT_OVERVIEW_EDGE)
    }

    pub(super) fn displayed(&self) -> [u32; 2] {
        self.encoded.as_ref().map_or_else(|| overview_size(self.bounds.size()), |(size, _)| *size)
    }

    pub(super) fn overview_at(&mut self, snapshot_id: &str, max_edge: u32) -> Result<ImagePayload, String> {
        let original = self.bounds.size();
        let [width, height] = size_at(original, max_edge);
        let (format, data_base64) = match &self.encoded {
            Some((size, cached)) if *size == [width, height] => cached.clone(),
            _ => {
                let result = if [width, height] == original {
                    (
                        Encoding::Png,
                        encode_png(width, height, &self.pixels, width as usize * PIXEL_BYTES)?,
                    )
                } else {
                    let reduced = downsample_bgr(&self.pixels, original, [width, height])?;
                    let format = if simple_background(&reduced) {
                        Encoding::Flat
                    } else {
                        Encoding::Jpeg
                    };
                    (
                        format,
                        encode_image(format, width, height, &reduced, width as usize * BGR_BYTES)?,
                    )
                };
                self.encoded = Some(([width, height], result.clone()));
                result
            }
        };
        Ok(ImagePayload {
            image_id: format!("{snapshot_id}:image"),
            mime_type: format.mime_type().into(),
            width,
            height,
            virtual_origin: [self.bounds.left, self.bounds.top],
            scale: [
                f64::from(original[0]) / f64::from(width),
                f64::from(original[1]) / f64::from(height),
            ],
            data_base64,
        })
    }
}

pub(super) fn overview_size(original: [u32; 2]) -> [u32; 2] {
    size_at(original, DEFAULT_OVERVIEW_EDGE)
}

fn size_at(original: [u32; 2], max_edge: u32) -> [u32; 2] {
    let longest = u64::from(original[0].max(original[1]));
    if longest <= u64::from(max_edge) {
        return original;
    }
    original.map(|extent| {
        ((u64::from(extent) * u64::from(max_edge) + longest / 2) / longest).max(1) as u32
    })
}

#[derive(Clone, Copy)]
struct SampleSpan {
    start: usize,
    end: usize,
}

impl SampleSpan {
    fn for_pixel(index: usize, source_extent: usize) -> Self {
        let start = index * source_extent;
        Self {
            start,
            end: start + source_extent,
        }
    }

    fn source_pixels(self, target_extent: usize) -> std::ops::Range<usize> {
        self.start / target_extent..self.end.div_ceil(target_extent)
    }

    fn weight(self, source_index: usize, target_extent: usize) -> u64 {
        let edge = source_index * target_extent;
        (self.end.min(edge + target_extent) - self.start.max(edge)) as u64
    }
}

fn average_strip(pixels: &[u8], original: [u32; 2], target: [u32; 2]) -> Result<Vec<u8>, String> {
    let [source_width, source_height] = original.map(|extent| extent as usize);
    let [target_width, target_height] = target.map(|extent| extent as usize);
    let source_stride = source_width * PIXEL_BYTES;
    if pixels.len() < source_stride * source_height {
        return Err("原帧像素不足，不能生成概览".into());
    }
    let area = (source_width * source_height) as u64;
    let columns: Vec<_> = (0..target_width)
        .map(|column| SampleSpan::for_pixel(column, source_width))
        .collect();
    let mut reduced = Vec::new();
    reduced
        .try_reserve_exact(target_width * target_height * BGR_BYTES)
        .map_err(|_| "不能为概览分配像素缓冲")?;
    for row in 0..target_height {
        let vertical = SampleSpan::for_pixel(row, source_height);
        let covered_rows = vertical.source_pixels(target_height);
        for &horizontal in &columns {
            let covered_columns = horizontal.source_pixels(target_width);
            let mut channels = [0u64; BGR_BYTES];
            for source_row in covered_rows.clone() {
                let row_weight = vertical.weight(source_row, target_height);
                let row_start = source_row * source_stride;
                for source_column in covered_columns.clone() {
                    let weight = row_weight * horizontal.weight(source_column, target_width);
                    let offset = row_start + source_column * PIXEL_BYTES;
                    channels[0] += u64::from(pixels[offset]) * weight;
                    channels[1] += u64::from(pixels[offset + 1]) * weight;
                    channels[2] += u64::from(pixels[offset + 2]) * weight;
                }
            }
            reduced.extend_from_slice(&channels.map(|sum| ((sum + area / 2) / area) as u8));
        }
    }
    Ok(reduced)
}

fn downsample_bgr(pixels: &[u8], original: [u32; 2], target: [u32; 2]) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppBGR, IWICPalette, WICBitmapDitherTypeNone,
        WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    };
    let [width, height] = target;
    let stride = original[0] * PIXEL_BYTES as u32;
    if original.contains(&0)
        || target.contains(&0)
        || pixels.len() < stride as usize * original[1] as usize
    {
        return Err("原帧像素不足，不能生成概览".into());
    }
    if width.min(height) <= 16 {
        return average_strip(pixels, original, target);
    }
    let fail = |error: WinError| format!("WIC 缩小概览失败：{error}");
    let _com = ComScope::enter().map_err(fail)?;
    let factory = wic_factory().map_err(fail)?;
    let output_stride = width * BGR_BYTES as u32;
    let mut reduced = vec![0; output_stride as usize * height as usize];
    unsafe {
        let source = factory
            .CreateBitmapFromMemory(
                original[0],
                original[1],
                &GUID_WICPixelFormat32bppBGR,
                stride,
                pixels,
            )
            .map_err(fail)?;
        let scaler = factory.CreateBitmapScaler().map_err(fail)?;
        scaler
            .Initialize(&source, width, height, WICBitmapInterpolationModeFant)
            .map_err(fail)?;
        let converter = factory.CreateFormatConverter().map_err(fail)?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat24bppBGR,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(fail)?;
        converter
            .CopyPixels(ptr::null(), output_stride, &mut reduced)
            .map_err(fail)?;
    }
    Ok(reduced)
}

fn simple_background(pixels: &[u8]) -> bool {
    let count = pixels.len() / BGR_BYTES;
    if count < 2 {
        return true;
    }
    let mut changes = 0;
    let mut sampled = 0;
    for index in (1..count).step_by((count / 1021).max(1)) {
        let offset = index * BGR_BYTES;
        sampled += 1;
        if pixels[offset - BGR_BYTES..offset] != pixels[offset..offset + BGR_BYTES] {
            changes += 1;
        }
    }
    changes * 40 <= sampled
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Encoding {
    Png,
    Flat,
    Jpeg,
}

impl Encoding {
    fn mime_type(self) -> &'static str {
        match self {
            Self::Png | Self::Flat => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    fn matches(self, bytes: &[u8]) -> bool {
        match self {
            Self::Png | Self::Flat => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]),
        }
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

fn wic_factory() -> windows::core::Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

fn set_jpeg_quality(options: &IPropertyBag2) -> windows::core::Result<()> {
    let mut name = (*b"ImageQuality\0").map(u16::from);
    let property = PROPBAG2 {
        pstrName: PWSTR(name.as_mut_ptr()),
        ..Default::default()
    };
    let value = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_R4,
                Anonymous: VARIANT_0_0_0 {
                    fltVal: JPEG_QUALITY,
                },
                ..Default::default()
            }),
        },
    };
    unsafe { options.Write(1, &property, &value) }
}

pub(super) fn encode_png(
    width: u32,
    height: u32,
    pixels: &[u8],
    stride: usize,
) -> Result<String, String> {
    encode_image(Encoding::Png, width, height, pixels, stride)
}

pub(crate) fn clipboard_png(
    width: u32,
    height: u32,
    pixels: &[u8],
    stride: usize,
) -> Result<Vec<u8>, String> {
    encoded_bytes(
        Encoding::Png,
        width,
        height,
        pixels,
        stride,
        super::MAX_PIXELS * 4 + 1024 * 1024,
    )
}

fn encode_image(
    encoding: Encoding,
    width: u32,
    height: u32,
    pixels: &[u8],
    stride: usize,
) -> Result<String, String> {
    encoded_bytes(encoding, width, height, pixels, stride, MAX_ENCODED_BYTES)
        .map(|bytes| STANDARD.encode(bytes))
}

fn encoded_bytes(
    encoding: Encoding,
    width: u32,
    height: u32,
    pixels: &[u8],
    stride: usize,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let (container, expected_format, pixel_bytes) = match encoding {
        Encoding::Flat => (
            GUID_ContainerFormatPng,
            GUID_WICPixelFormat24bppBGR,
            BGR_BYTES,
        ),
        Encoding::Png => (
            GUID_ContainerFormatPng,
            GUID_WICPixelFormat32bppBGRA,
            PIXEL_BYTES,
        ),
        Encoding::Jpeg => (
            GUID_ContainerFormatJpeg,
            GUID_WICPixelFormat24bppBGR,
            BGR_BYTES,
        ),
    };
    let vendor: *const GUID = if encoding == Encoding::Jpeg {
        &GUID_VendorMicrosoft
    } else {
        ptr::null()
    };
    let row_bytes = width as usize * pixel_bytes;
    let span =
        mapped_span(stride, row_bytes, height as usize).ok_or("传给图像编码器的像素行跨度无效")?;
    let source = pixels.get(..span).ok_or("图像编码所需像素不足")?;
    let mime = encoding.mime_type();
    let wic_error = |error: WinError| format!("WIC {mime} 编码失败：{error}");
    let _com = ComScope::enter().map_err(wic_error)?;
    let factory = wic_factory().map_err(wic_error)?;
    let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }.map_err(wic_error)?;
    let encoder = unsafe { factory.CreateEncoder(&container, vendor) }.map_err(wic_error)?;
    unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }.map_err(wic_error)?;
    let mut frame = None;
    let mut options = None;
    unsafe { encoder.CreateNewFrame(&mut frame, &mut options) }.map_err(wic_error)?;
    let frame = frame.ok_or("WIC 没有返回图像帧编码器")?;
    if encoding == Encoding::Jpeg {
        let options = options.as_ref().ok_or("WIC 没有返回 JPEG 编码选项")?;
        set_jpeg_quality(options).map_err(wic_error)?;
    }
    unsafe { frame.Initialize(options.as_ref()) }.map_err(wic_error)?;
    unsafe { frame.SetSize(width, height) }.map_err(wic_error)?;
    let mut actual_format = expected_format;
    unsafe { frame.SetPixelFormat(&mut actual_format) }.map_err(wic_error)?;
    if actual_format != expected_format {
        return Err(format!("WIC {mime} 编码器不接受所需的像素格式"));
    }
    if row_bytes == stride {
        unsafe { frame.WritePixels(height, row_bytes as u32, source) }.map_err(wic_error)?;
    } else {
        for row_index in 0..height as usize {
            let start = row_index * stride;
            let row = &source[start..start + row_bytes];
            unsafe { frame.WritePixels(1, row_bytes as u32, row) }.map_err(wic_error)?;
        }
    }
    unsafe { frame.Commit() }.map_err(wic_error)?;
    unsafe { encoder.Commit() }.map_err(wic_error)?;
    let mut length = 0;
    unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut length)) }.map_err(wic_error)?;
    if length == 0 || length > limit {
        return Err(format!("{mime} 输出为空或超过单条回包上限，请缩小抓取区域"));
    }
    let mut bytes = Vec::<u8>::new();
    bytes
        .try_reserve_exact(length as usize)
        .map_err(|_| "不能为图像回包分配缓冲")?;
    bytes.resize(length as usize, 0);
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }.map_err(wic_error)?;
    let mut read = 0;
    unsafe { stream.Read(bytes.as_mut_ptr().cast(), length as u32, Some(&mut read)) }
        .ok()
        .map_err(wic_error)?;
    if u64::from(read) != length || !encoding.matches(&bytes) {
        return Err(format!("WIC 返回的 {mime} 不完整或格式不符"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::{mem, time::Instant};

    use windows::Win32::Graphics::Imaging::{
        IWICPalette, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnLoad,
    };

    use super::super::{Capture, Rect};
    use super::*;

    fn synthetic_frame(bounds: [i32; 4], pixel: impl Fn(u32, u32) -> [u8; 4]) -> Frame {
        let bounds = Rect::requested(bounds).unwrap();
        let [width, height] = bounds.size();
        let mut pixels = Vec::with_capacity(width as usize * height as usize * PIXEL_BYTES);
        for row in 0..height {
            for column in 0..width {
                pixels.extend_from_slice(&pixel(column, row));
            }
        }
        Frame {
            bounds,
            pixels: pixels.into(),
            outputs: Vec::new(),
            encoded: None,
        }
    }

    fn decode_image(payload: &ImagePayload) -> (GUID, [u32; 2], Vec<u8>) {
        let bytes = STANDARD.decode(&payload.data_base64).unwrap();
        let _com = ComScope::enter().unwrap();
        let factory = wic_factory().unwrap();
        unsafe {
            let stream = factory.CreateStream().unwrap();
            stream.InitializeFromMemory(&bytes).unwrap();
            let decoder = factory
                .CreateDecoderFromStream(&stream, ptr::null(), WICDecodeMetadataCacheOnLoad)
                .unwrap();
            let container = decoder.GetContainerFormat().unwrap();
            let frame = decoder.GetFrame(0).unwrap();
            let mut width = 0;
            let mut height = 0;
            frame.GetSize(&mut width, &mut height).unwrap();
            let converter = factory.CreateFormatConverter().unwrap();
            converter
                .Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppBGRA,
                    WICBitmapDitherTypeNone,
                    None::<&IWICPalette>,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .unwrap();
            let stride = width * PIXEL_BYTES as u32;
            let mut decoded = vec![0; stride as usize * height as usize];
            converter
                .CopyPixels(ptr::null(), stride, &mut decoded)
                .unwrap();
            (container, [width, height], decoded)
        }
    }

    #[test]
    fn overview_caps_long_edge_and_rounds_each_axis_without_zero_sides() {
        assert_eq!(overview_size([1280, 720]), [1280, 720]);
        assert_eq!(overview_size([2560, 1537]), [1280, 769]);
        assert_eq!(overview_size([719, 2001]), [460, 1280]);
        assert_eq!(overview_size([16_384, 1]), [1280, 1]);
        assert_eq!(overview_size([1, 16_384]), [1, 1280]);
    }

    #[test]
    fn area_filter_retains_fractional_contributions_from_both_axes() {
        let frame = synthetic_frame([0, 0, 5, 3], |column, row| {
            [
                [0, 100, 200, 100, 0][column as usize],
                70,
                row as u8 * 120,
                255,
            ]
        });
        assert_eq!(
            downsample_bgr(&frame.pixels, [5, 3], [2, 2]).unwrap(),
            [80, 70, 40, 80, 70, 40, 80, 70, 200, 80, 70, 200]
        );
    }

    #[test]
    fn small_overview_is_lossless_png_and_only_encodes_uncached_pixels() {
        let mut frame = synthetic_frame([-4, -5, 4, 2], |column, row| {
            if [column, row] == [0, 0] {
                [0, 0, 0, 0]
            } else {
                [column as u8 + 3, row as u8 + 10, 31, 255]
            }
        });
        let first = frame.overview("first").unwrap();
        assert_eq!(first.mime_type, "image/png");
        assert_eq!(first.virtual_origin, [-4, -5]);
        assert_eq!(first.scale, [1.0, 1.0]);
        let (container, size, pixels) = decode_image(&first);
        assert_eq!(container, GUID_ContainerFormatPng);
        assert_eq!(size, [first.width, first.height]);
        assert_eq!(size, [4, 2]);
        assert_eq!(pixels, *frame.pixels);

        let raw = mem::take(&mut frame.pixels);
        let reused = frame.overview("reused").unwrap();
        assert_ne!(reused.image_id, first.image_id);
        assert_eq!(reused.data_base64, first.data_base64);
        frame.pixels = raw;
        std::sync::Arc::make_mut(&mut frame.pixels)[4] = 179;
        frame.encoded = None;
        let updated = frame.overview("updated").unwrap();
        assert_ne!(updated.data_base64, first.data_base64);
        assert_eq!(decode_image(&updated).2, *frame.pixels);
    }

    #[test]
    fn simple_overview_avoids_the_jpeg_size_regression() {
        let mut frame = synthetic_frame([-1893, -1047, 1601, 837], |column, row| {
            if column >= 1598 && row >= 833 {
                [column as u8, row as u8, 42, 255]
            } else if (100..650).contains(&column) && (198..206).contains(&row) {
                [26, 29, 32, 255]
            } else if column < 800 {
                [168, 212, 237, 255]
            } else {
                [76, 44, 29, 255]
            }
        });
        let started = Instant::now();
        let overview = frame.overview("flat").unwrap();
        let elapsed = started.elapsed();
        let original = encode_png(1601, 837, &frame.pixels, 1601 * PIXEL_BYTES).unwrap();
        assert_eq!(overview.mime_type, "image/png");
        let reduced = STANDARD.decode(&overview.data_base64).unwrap().len();
        let full = STANDARD.decode(original).unwrap().len();
        eprintln!("简单界面：原图 {full} 字节，概览 {reduced} 字节 / {elapsed:?}");
        assert!(reduced < full);
        assert_eq!(decode_image(&overview).1, [1280, 669]);
    }

    #[test]
    fn large_overview_is_jpeg_with_physical_scale_and_zoom_preserves_source_pixels() {
        let mut frame = synthetic_frame([-1893, -1047, 1601, 837], |column, row| {
            if column >= 1598 && row >= 833 {
                [column as u8, row as u8, 42, 255]
            } else if (388..806).contains(&row) {
                [
                    (column * 7 + row) as u8,
                    (column + row * 3) as u8,
                    (row ^ column) as u8,
                    255,
                ]
            } else if (100..650).contains(&column) && (198..206).contains(&row) {
                [26, 29, 32, 255]
            } else if column < 800 {
                [168, 212, 237, 255]
            } else {
                [76, 44, 29, 255]
            }
        });
        let started = Instant::now();
        let overview = frame.overview("large").unwrap();
        let overview_elapsed = started.elapsed();
        assert_eq!(overview.mime_type, "image/jpeg");
        assert_eq!(overview.virtual_origin, [-1893, -1047]);
        assert_eq!(overview.scale, [1601.0 / 1280.0, 837.0 / 669.0]);
        assert_ne!(overview.scale[0], overview.scale[1]);
        assert_eq!(
            overview.map_image_point_to_screen(0, 0).unwrap(),
            [-1893, -1047]
        );
        assert_eq!(
            overview.map_image_point_to_screen(1279, 668).unwrap(),
            [-293, -211]
        );
        assert!(overview.map_image_point_to_screen(1280, 668).is_err());

        let (container, size, pixels) = decode_image(&overview);
        assert_eq!(container, GUID_ContainerFormatJpeg);
        assert_eq!(size, [overview.width, overview.height]);
        assert_eq!(size, [1280, 669]);
        for (column, row, color) in [(100, 100, [168u8, 212, 237]), (1150, 250, [76, 44, 29])] {
            let offset = (row * 1280 + column) * PIXEL_BYTES;
            for (sample, expected) in pixels[offset..offset + BGR_BYTES].iter().zip(color) {
                assert!(sample.abs_diff(expected) <= 14, "{sample} != {expected}");
            }
        }
        let detail = (161 * 1280 + 250) * PIXEL_BYTES;
        assert!(pixels[detail..detail + BGR_BYTES]
            .iter()
            .all(|&channel| channel < 70));

        let started = Instant::now();
        let full_png = encode_png(1601, 837, &frame.pixels, 1601 * PIXEL_BYTES).unwrap();
        let full_png_elapsed = started.elapsed();
        eprintln!(
            "合成界面：原尺寸 PNG {} 字节 / {full_png_elapsed:?}，概览 JPEG {} 字节 / {overview_elapsed:?}",
            STANDARD.decode(full_png).unwrap().len(),
            STANDARD.decode(&overview.data_base64).unwrap().len(),
        );

        let expected: Vec<_> = frame
            .pixels
            .chunks_exact(1601 * PIXEL_BYTES)
            .skip(834)
            .flat_map(|row| row[1598 * PIXEL_BYTES..].iter().copied())
            .collect();
        let capture = Capture {
            frame: Some(frame),
            original: Some(("large".into(), Instant::now())),
            ..Capture::default()
        };
        let crop = capture
            .zoom("large", "crop".into(), [1278, 667, 2, 2])
            .unwrap();
        assert_eq!(crop.mime_type, "image/png");
        assert_eq!(crop.virtual_origin, [-295, -213]);
        assert_eq!(crop.scale, [1.0, 1.0]);
        assert_eq!(
            decode_image(&crop),
            (GUID_ContainerFormatPng, [3, 3], expected)
        );
    }
}
