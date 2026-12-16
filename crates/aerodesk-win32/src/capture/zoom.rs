use super::overview::{encode_png, overview_size};
use super::*;

impl Capture {
    pub(crate) fn remaining(&self) -> Duration {
        self.original
            .as_ref()
            .map(|(_, stamp)| *stamp)
            .or_else(|| self.baseline.as_ref().map(|baseline| baseline.stamp))
            .map_or(FRAME_LIFETIME, |stamp| {
                FRAME_LIFETIME.saturating_sub(stamp.elapsed())
            })
    }

    pub(crate) fn zoom(
        &self,
        snapshot: &str,
        image_id: String,
        region: [i32; 4],
    ) -> Result<ImagePayload, String> {
        if !self
            .original
            .as_ref()
            .is_some_and(|(label, stamp)| label == snapshot && stamp.elapsed() < FRAME_LIFETIME)
        {
            return Err("stale_ref:原始画面已过期，请重新观察".into());
        }
        let frame = self.frame.as_ref().ok_or("stale_ref:原始画面已释放")?;
        let payload = frame.region(image_id, region)?;
        if self.remaining().is_zero() {
            return Err("stale_ref:裁切时原始画面已过期".into());
        }
        Ok(payload)
    }
}

impl Frame {
    fn region(&self, image_id: String, region: [i32; 4]) -> Result<ImagePayload, String> {
        let [left, top, width, height] = physical_region(self.bounds, region)
            .ok_or("invalid_params:请用所见概览图范围内的相对像素坐标裁切")?;
        let stride = self.bounds.size()[0] as usize * PIXEL_BYTES;
        let start = top as usize * stride + left as usize * PIXEL_BYTES;
        let source = self.pixels.get(start..).ok_or("stale_ref:原始像素不完整")?;
        let data_base64 = encode_png(width as u32, height as u32, source, stride)?;
        Ok(ImagePayload {
            image_id,
            mime_type: "image/png".into(),
            width: width as u32,
            height: height as u32,
            virtual_origin: [self.bounds.left + left, self.bounds.top + top],
            scale: [1.0, 1.0],
            data_base64,
        })
    }
}

pub(super) fn physical_region(bounds: Rect, region: [i32; 4]) -> Option<[i32; 4]> {
    let [left, top, width, height] = region;
    let original = bounds.size();
    let overview = overview_size(original);
    let [physical_left, physical_width] = physical_axis(left, width, overview[0], original[0])?;
    let [physical_top, physical_height] = physical_axis(top, height, overview[1], original[1])?;
    Some([physical_left, physical_top, physical_width, physical_height])
}

fn physical_axis(start: i32, length: i32, displayed: u32, original: u32) -> Option<[i32; 2]> {
    let end = start.checked_add(length)?;
    if start < 0 || length <= 0 || end as u32 > displayed {
        return None;
    }
    let displayed = u64::from(displayed);
    let original = u64::from(original);
    let physical_start = start as u64 * original / displayed;
    let physical_end = (end as u64 * original).div_ceil(displayed);
    Some([
        i32::try_from(physical_start).ok()?,
        i32::try_from(physical_end - physical_start).ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic() -> Capture {
        Capture {
            frame: Some(Frame {
                bounds: Rect::requested([-403, 79, 5, 3]).unwrap(),
                outputs: Vec::new(),
                pixels: (0..15u8).flat_map(|index| [index, 22, 33, 255]).collect(),
                encoded: None,
            }),
            original: Some(("s42".to_string(), Instant::now())),
            ..Capture::default()
        }
    }

    #[test]
    fn crop_uses_original_rows_with_negative_origin_and_independent_image_ids() {
        let capture = synthetic();
        let region = [3, 1, 2, 2];
        let first = capture.zoom("s42", "z1".into(), region).unwrap();
        let second = capture.zoom("s42", "z2".into(), region).unwrap();
        assert_ne!(first.image_id, second.image_id);
        assert_eq!(first.mime_type, "image/png");
        assert_eq!([first.width, first.height], [2, 2]);
        assert_eq!(first.scale, [1.0, 1.0]);
        assert_eq!(first.virtual_origin, [-400, 80]);
        assert_eq!(first.map_image_point_to_screen(1, 1).unwrap(), [-399, 81]);
        let expected: Vec<u8> = [8, 9, 13, 14]
            .into_iter()
            .flat_map(|index| [index, 22, 33, 255])
            .collect();
        assert_eq!(first.data_base64, encode_png(2, 2, &expected, 8).unwrap());
        assert_eq!(first.data_base64, second.data_base64);
    }

    #[test]
    fn twofold_overview_coordinates_map_to_physical_offsets_and_stop_at_edges() {
        let bounds = Rect::requested([-3000, -200, 2560, 1440]).unwrap();
        assert_eq!(
            physical_region(bounds, [26, 7, 5, 3]),
            Some([52, 14, 10, 6])
        );
        assert_eq!(
            physical_region(bounds, [1279, 719, 1, 1]),
            Some([2558, 1438, 2, 2])
        );
        assert_eq!(
            physical_region(bounds, [0, 0, 1280, 720]),
            Some([0, 0, 2560, 1440])
        );
        assert_eq!(physical_region(bounds, [1279, 719, 2, 1]), None);
        assert_eq!(physical_region(bounds, [1280, 0, 1, 1]), None);
    }

    #[test]
    fn fractional_axes_cover_full_selected_pixels_without_crossing_original_edges() {
        let bounds = Rect::requested([-1893, -1047, 1601, 837]).unwrap();
        assert_eq!(physical_region(bounds, [4, 2, 3, 5]), Some([5, 2, 4, 7]));
        assert_eq!(
            physical_region(bounds, [1279, 668, 1, 1]),
            Some([1599, 835, 2, 2])
        );
        assert_eq!(
            physical_region(bounds, [0, 0, 1280, 669]),
            Some([0, 0, 1601, 837])
        );
        assert_eq!(physical_region(bounds, [0, 668, 1, 2]), None);
        assert_eq!(physical_region(bounds, [0, 669, 1, 1]), None);
        assert_eq!(physical_region(bounds, [-1, 0, 1, 1]), None);
        assert_eq!(physical_region(bounds, [1, 0, i32::MAX, 1]), None);
    }

    #[test]
    fn stale_frames_and_invalid_rectangles_never_trigger_recapture() {
        let mut capture = synthetic();
        for region in [
            [-1, 0, 1, 1],
            [0, 2, 1, 2],
            [0, 0, 0, 1],
            [i32::MAX, 0, 1, 1],
        ] {
            assert!(capture
                .zoom("s42", "z".into(), region)
                .unwrap_err()
                .starts_with("invalid_params:"));
        }
        let valid = [0, 0, 2, 2];
        assert!(capture.zoom("s43", "z".into(), valid).is_err());
        capture.original.as_mut().unwrap().1 -= FRAME_LIFETIME;
        assert!(capture.zoom("s42", "z".into(), valid).is_err());
        capture.reset();
        assert!(capture.zoom("s42", "z".into(), valid).is_err());
    }
}
