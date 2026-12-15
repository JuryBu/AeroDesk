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
        let [origin_x, origin_y, width, height] = crop_rect(self.bounds, region)
            .ok_or("invalid_params:请用原图范围内的相对像素坐标裁切")?;
        let stride = self.bounds.size()[0] as usize * PIXEL_BYTES;
        let start = region[1] as usize * stride + region[0] as usize * PIXEL_BYTES;
        let source = self.pixels.get(start..).ok_or("stale_ref:原始像素不完整")?;
        let data_base64 = encode_png(width as u32, height as u32, source, stride)?;
        Ok(ImagePayload {
            image_id,
            mime_type: "image/png".into(),
            width: width as u32,
            height: height as u32,
            virtual_origin: [origin_x, origin_y],
            scale: [1.0, 1.0],
            data_base64,
        })
    }
}

fn crop_rect(bounds: Rect, region: [i32; 4]) -> Option<[i32; 4]> {
    let [left, top, width, height] = region;
    let [original_width, original_height] = bounds.size();
    if left < 0
        || top < 0
        || width <= 0
        || height <= 0
        || left.checked_add(width)? as u32 > original_width
        || top.checked_add(height)? as u32 > original_height
    {
        return None;
    }
    Some([
        bounds.left.checked_add(left)?,
        bounds.top.checked_add(top)?,
        width,
        height,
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
