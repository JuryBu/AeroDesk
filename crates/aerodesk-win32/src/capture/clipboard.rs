use super::{
    overview::clipboard_png, zoom::physical_region_at, Capture, Rect, CROP_LIFETIME, PIXEL_BYTES,
};

pub(crate) struct ClipboardImage {
    pub(crate) dib: Vec<u8>,
    pub(crate) png: Vec<u8>,
}

impl Capture {
    pub(crate) fn clipboard_image(
        &self,
        snapshot: &str,
        region: Option<[i32; 4]>,
    ) -> Result<ClipboardImage, String> {
        if !self.is_latest(snapshot) {
            return Err("stale_ref:只能复制本窗最新的有效图像".into());
        }
        let (bounds, displayed, pixels, stamp) = self.for_crop(snapshot)?;
        let image = prepare_at(bounds, displayed, pixels, region)?;
        if stamp.elapsed() >= CROP_LIFETIME {
            return Err("stale_ref:准备剪贴板期间原图已过期".into());
        }
        Ok(image)
    }
}

fn prepare_at(
    bounds: Rect,
    displayed: [u32; 2],
    pixels: &[u8],
    region: Option<[i32; 4]>,
) -> Result<ClipboardImage, String> {
    let [source_width, source_height] = bounds.size();
    let [left, top, width, height] = match region {
        Some(area) => physical_region_at(bounds, displayed, area)
            .ok_or("invalid_params:复制区域不在概览图内")?,
        None => [0, 0, source_width as i32, source_height as i32],
    };
    let stride = source_width as usize * PIXEL_BYTES;
    let start = top as usize * stride + left as usize * PIXEL_BYTES;
    let line = width as usize * PIXEL_BYTES;
    let length = line.checked_mul(height as usize).ok_or("图像过大")?;
    let source = pixels.get(start..).ok_or("stale_ref:原图不完整")?;
    let span = super::mapped_span(stride, line, height as usize).ok_or("无效的复制区域")?;
    if source.len() < span {
        return Err("stale_ref:原图缺少像素".into());
    }

    let mut dib = Vec::new();
    dib.try_reserve_exact(40 + length)
        .map_err(|_| "没有足够内存复制图片")?;
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&width.to_le_bytes());
    dib.extend_from_slice(&height.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&(length as u32).to_le_bytes());
    dib.resize(40, 0);
    for index in (0..height as usize).rev() {
        let row = index * stride;
        dib.extend_from_slice(&source[row..row + line]);
    }
    let png = clipboard_png(width as u32, height as u32, source, stride)?;
    Ok(ClipboardImage { dib, png })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare(
        bounds: Rect,
        pixels: &[u8],
        region: Option<[i32; 4]>,
    ) -> Result<ClipboardImage, String> {
        prepare_at(
            bounds,
            super::super::overview::overview_size(bounds.size()),
            pixels,
            region,
        )
    }

    #[test]
    fn clipboard_dib_and_png_use_identical_lossless_crop_not_preview() {
        let bounds = Rect::requested([-30, 50, 2560, 4]).unwrap();
        let pixels: Vec<_> = (0..4u8)
            .flat_map(|row| (0..2560usize).flat_map(move |column| [column as u8, row, 91, 255]))
            .collect();
        let image = prepare(bounds, &pixels, Some([5, 1, 1, 1])).unwrap();
        assert_eq!(image.dib.len(), 40 + 2 * 2 * 4);
        assert_eq!(&image.dib[4..8], &2i32.to_le_bytes());
        assert_eq!(&image.dib[8..12], &2i32.to_le_bytes());
        assert_eq!(&image.dib[40..48], &[10, 3, 91, 255, 11, 3, 91, 255]);
        assert_eq!(&image.dib[48..56], &[10, 2, 91, 255, 11, 2, 91, 255]);
        assert_eq!(&image.png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&image.png[16..20], &2u32.to_be_bytes());
        assert_eq!(&image.png[20..24], &2u32.to_be_bytes());
        assert!(prepare(bounds, &pixels, Some([1280, 0, 1, 1])).is_err());
        assert!(prepare(bounds, &pixels[..40], None).is_err());
    }
}
