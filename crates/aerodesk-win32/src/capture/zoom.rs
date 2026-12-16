use super::overview::encode_png;
use super::*;

const MAX_PAST_FRAMES: usize = 3;
const MAX_PIXEL_BYTES: usize = 48 * 1024 * 1024;

pub(super) struct PastFrame {
    id: String,
    stamp: Instant,
    bounds: Rect,
    displayed: [u32; 2],
    pixels: Arc<Vec<u8>>,
}

pub(super) fn reserve_current(history: &mut VecDeque<PastFrame>, bytes: usize) {
    trim_distinct(history, MAX_PIXEL_BYTES.saturating_sub(bytes));
}

fn trim_distinct(history: &mut VecDeque<PastFrame>, mut remaining: usize) {
    for (index, past) in history.iter().enumerate() {
        if history.iter().take(index).any(|prior| Arc::ptr_eq(&past.pixels, &prior.pixels)) {
            continue;
        }
        let Some(left) = remaining.checked_sub(past.pixels.capacity()) else {
            history.truncate(index);
            break;
        };
        remaining = left;
    }
}

impl Capture {
    pub(super) fn archive_previous(&mut self) {
        self.retain_pixels(MAX_PAST_FRAMES, MAX_PIXEL_BYTES);
        self.original = None;
    }

    fn retain_pixels(&mut self, limit: usize, budget: usize) {
        self.history
            .retain(|past| past.stamp.elapsed() < CROP_LIFETIME);
        if let (Some((id, stamp)), Some(frame)) = (&self.original, &self.frame) {
            if stamp.elapsed() < CROP_LIFETIME && frame.pixels.capacity() <= budget {
                self.history.push_front(PastFrame {
                    id: id.clone(),
                    stamp: *stamp,
                    bounds: frame.bounds,
                    displayed: frame.displayed(),
                    pixels: frame.pixels.clone(),
                });
            }
        }
        self.history.truncate(limit);
        trim_distinct(&mut self.history, budget);
    }

    pub(crate) fn remaining(&self) -> Duration {
        let staging = self.frame.iter().flat_map(|frame| &frame.outputs)
            .filter_map(|output| output.staging.as_ref().map(Staging::remaining));
        let gpu = self
            .frame
            .as_ref()
            .and(self.original.as_ref())
            .map(|(_, stamp)| *stamp)
            .or_else(|| self.baseline.as_ref().map(|baseline| baseline.stamp));
        let crop = self
            .history
            .back()
            .map(|past| CROP_LIFETIME.saturating_sub(past.stamp.elapsed()));
        gpu.map(|stamp| FRAME_LIFETIME.saturating_sub(stamp.elapsed()))
            .into_iter()
            .chain(crop)
            .chain(staging)
            .min()
            .unwrap_or(FRAME_LIFETIME)
    }

    pub(crate) fn release_expired(&mut self) {
        if let Some(frame) = &mut self.frame {
            for output in &mut frame.outputs {
                Staging::release_expired(&mut output.staging);
            }
        }
        self.history
            .retain(|past| past.stamp.elapsed() < CROP_LIFETIME);
        let latest = self
            .original
            .as_ref()
            .map(|(_, stamp)| *stamp)
            .or_else(|| self.baseline.as_ref().map(|baseline| baseline.stamp));
        if latest.is_none_or(|stamp| stamp.elapsed() >= FRAME_LIFETIME) {
            self.retain_pixels(MAX_PAST_FRAMES + 1, MAX_PIXEL_BYTES);
            self.baseline = None;
            self.frame = None;
            self.factory = None;
            if !self
                .history
                .front()
                .is_some_and(|past| self.is_latest(&past.id))
            {
                self.original = None;
            }
        }
    }

    pub(super) fn is_latest(&self, id: &str) -> bool {
        self.original
            .as_ref()
            .is_some_and(|(label, stamp)| label == id && stamp.elapsed() < CROP_LIFETIME)
    }

    pub(super) fn for_crop(
        &self,
        snapshot: &str,
    ) -> Result<(Rect, [u32; 2], &[u8], Instant), String> {
        if let Some((_, stamp)) = self.original.as_ref().filter(|(id, _)| id == snapshot) {
            if let Some(frame) = self
                .frame
                .as_ref()
                .filter(|_| stamp.elapsed() < CROP_LIFETIME)
            {
                return Ok((frame.bounds, frame.displayed(), &frame.pixels, *stamp));
            }
        }
        let past = self
            .history
            .iter()
            .find(|past| past.id == snapshot && past.stamp.elapsed() < CROP_LIFETIME)
            .ok_or("stale_ref:这张原图已过期或释放，请重新观察")?;
        Ok((past.bounds, past.displayed, &past.pixels, past.stamp))
    }

    pub(crate) fn zoom(
        &self,
        snapshot: &str,
        image_id: String,
        region: [i32; 4],
    ) -> Result<ImagePayload, String> {
        let (bounds, displayed, pixels, stamp) = self.for_crop(snapshot)?;
        let payload = encode_region(bounds, displayed, pixels, image_id, region)?;
        if stamp.elapsed() >= CROP_LIFETIME {
            return Err("stale_ref:裁切时原始画面已过期".into());
        }
        Ok(payload)
    }
}

fn encode_region(
    bounds: Rect,
    displayed: [u32; 2],
    pixels: &[u8],
    image_id: String,
    region: [i32; 4],
) -> Result<ImagePayload, String> {
    let [left, top, width, height] = physical_region_at(bounds, displayed, region)
        .ok_or("invalid_params:请用所见概览图范围内的相对像素坐标裁切")?;
    let stride = bounds.size()[0] as usize * PIXEL_BYTES;
    let start = top as usize * stride + left as usize * PIXEL_BYTES;
    let source = pixels.get(start..).ok_or("stale_ref:原始像素不完整")?;
    let data_base64 = encode_png(width as u32, height as u32, source, stride)?;
    Ok(ImagePayload {
        image_id,
        mime_type: "image/png".into(),
        width: width as u32,
        height: height as u32,
        virtual_origin: [bounds.left + left, bounds.top + top],
        scale: [1.0, 1.0],
        data_base64,
    })
}

#[cfg(test)]
fn physical_region(bounds: Rect, region: [i32; 4]) -> Option<[i32; 4]> {
    physical_region_at(bounds, overview::overview_size(bounds.size()), region)
}

pub(super) fn physical_region_at(
    bounds: Rect,
    overview: [u32; 2],
    region: [i32; 4],
) -> Option<[i32; 4]> {
    let [left, top, width, height] = region;
    let original = bounds.size();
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
                pixels: Arc::new((0..15u8).flat_map(|index| [index, 22, 33, 255]).collect()),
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
    fn history_shares_static_pixels_then_keeps_only_three_read_only_originals() {
        let mut capture = synthetic();
        let rect = [0, 0, 2, 2];
        let initial = capture.zoom("s42", "original".into(), rect).unwrap();
        capture.archive_previous();
        let frame = capture.frame.as_mut().unwrap();
        assert!(Arc::ptr_eq(&frame.pixels, &capture.history[0].pixels));
        Arc::make_mut(&mut frame.pixels)[0] = 186;
        capture.original = Some(("s43".into(), Instant::now()));
        assert_eq!(
            initial.data_base64,
            capture.zoom("s42", "old".into(), rect).unwrap().data_base64
        );
        assert_ne!(
            initial.data_base64,
            capture.zoom("s43", "new".into(), rect).unwrap().data_base64
        );
        assert!(capture.clipboard_image("s42", Some(rect)).is_err());
        assert!(capture.matches_original("s42", &[[0, 0]]).is_err());
        assert!(capture.clipboard_image("s43", Some(rect)).is_ok());
        for number in 44..=46 {
            capture.archive_previous();
            capture.original = Some((format!("s{number}"), Instant::now()));
        }
        assert_eq!(capture.history.len(), 3);
        assert!(capture.zoom("s42", "old".into(), rect).is_err());
        assert!(capture.zoom("s43", "old".into(), rect).is_ok());
        capture.history.back_mut().unwrap().stamp -= CROP_LIFETIME;
        assert!(capture.zoom("s43", "old".into(), rect).is_err());
        capture.reset();
        assert!(capture.history.is_empty());
    }

    #[test]
    fn worker_rejects_click_after_36_seconds_but_reuses_original_for_crop_and_clipboard() {
        let area = [1, 1, 2, 1];
        let original = synthetic();
        let expected = original.zoom("s42", "expected".into(), area).unwrap();
        let expected_clipboard = original.clipboard_image("s42", Some(area)).unwrap();
        let pictures = crate::session::Pictures::with_fixture(7, || {
            let mut capture = synthetic();
            capture.original.as_mut().unwrap().1 -= Duration::from_millis(36_260);
            capture
        });
        let refused = pictures.matches_original(7, "s42", &[[-402, 80]]).unwrap_err();
        assert!(refused.starts_with("stale_ref:"), "{refused}");
        let crop = pictures.get(7, "s42", area, Some("crop".into()), None).unwrap();
        assert_eq!(crop.data_base64, expected.data_base64);
        assert_eq!(crop.virtual_origin, expected.virtual_origin);
        let clipboard = pictures.clipboard_image(7, "s42", Some(area)).unwrap();
        assert_eq!(clipboard.png, expected_clipboard.png);
        assert_eq!(clipboard.dib, expected_clipboard.dib);
        pictures.forget_window();
        assert!(pictures.get(7, "s42", area, Some("old".into()), None).is_err());
        assert!(pictures.clipboard_image(7, "s42", Some(area)).is_err());
    }

    #[test]
    fn slow_read_keeps_original_pixels_without_extending_click_or_gpu_lifetime() {
        let mut capture = synthetic();
        let area = [1, 1, 2, 1];
        let before = capture.zoom("s42", "before".into(), area).unwrap();
        let bytes = capture.clipboard_image("s42", Some(area)).unwrap().png;
        capture.original.as_mut().unwrap().1 -= Duration::from_millis(36_260);
        assert!(capture.remaining().is_zero());
        capture.release_expired();
        assert!(capture.frame.is_none() && capture.factory.is_none() && capture.baseline.is_none());
        assert!(!capture.remaining().is_zero());
        assert!(capture.matches_original("s42", &[[0, 0]]).is_err());
        let after = capture.zoom("s42", "after".into(), area).unwrap();
        assert_eq!(before.data_base64, after.data_base64);
        assert_eq!(before.virtual_origin, after.virtual_origin);
        assert_eq!(
            bytes,
            capture.clipboard_image("s42", Some(area)).unwrap().png
        );
        capture.original.as_mut().unwrap().1 -= CROP_LIFETIME;
        capture.history.front_mut().unwrap().stamp -= CROP_LIFETIME;
        capture.release_expired();
        assert!(capture.history.is_empty() && capture.original.is_none());
        assert!(capture.zoom("s42", "expired".into(), area).is_err());
        assert!(capture.clipboard_image("s42", Some(area)).is_err());
    }

    #[test]
    fn desktop_sized_updates_charge_live_and_distinct_pixels_together() {
        let bounds = Rect::requested([0, 0, 2560, 1549]).unwrap();
        let stride = 2560 * PIXEL_BYTES;
        let tile = Tile::new(bounds, bounds, bounds, Rotation::Upright);
        let mut pixels = Vec::new();
        clear_canvas(&mut pixels, bounds).unwrap();
        let mut capture = Capture {
            frame: Some(Frame {
                bounds,
                outputs: Vec::new(),
                pixels: Arc::new(pixels),
                encoded: None,
            }),
            ..Capture::default()
        };
        let mut row = vec![255u8; stride];
        let mut peak = 0;
        for step in 0..8 {
            capture.archive_previous();
            let frame = capture.frame.as_mut().unwrap();
            if step >= 4 {
                row[0] = step;
            }
            let changed = tile.update_pixels(
                &mut frame.pixels, &mut capture.history, stride, step != 0, |_| &row,
            );
            assert_eq!(changed, step == 0 || step >= 4);
            capture.original = Some((format!("s{step}"), Instant::now()));
            let mut distinct = vec![&frame.pixels];
            for past in &capture.history {
                if !distinct.iter().any(|prior| Arc::ptr_eq(prior, &past.pixels)) {
                    distinct.push(&past.pixels);
                }
            }
            let used: usize = distinct.iter().map(|buffer| buffer.capacity()).sum();
            peak = peak.max(used);
            assert!(used <= MAX_PIXEL_BYTES);
            if step == 3 {
                assert_eq!(capture.history.len(), 3);
                assert_eq!(distinct.len(), 1);
            }
        }
        assert_eq!(capture.history.len(), 2);
        assert!(capture.for_crop("s4").is_err());
        for step in 5..=7 {
            assert_eq!(capture.for_crop(&format!("s{step}")).unwrap().2[0], step);
        }
        assert!(capture.clipboard_image("s6", Some([0, 0, 4, 4])).is_err());
        eprintln!("distinct_raw_bytes={peak}");
        reserve_current(&mut capture.history, MAX_PIXEL_BYTES + 1);
        assert!(capture.history.is_empty());
    }

    #[test]
    fn crop_storage_charges_shared_pixels_once_and_drops_excess_distinct_frames() {
        let mut capture = synthetic();
        let budget = capture.frame.as_ref().unwrap().pixels.capacity();
        capture.archive_previous();
        capture.original = Some(("s43".into(), Instant::now()));
        capture.retain_pixels(4, budget);
        assert_eq!(capture.history.len(), 2);
        Arc::make_mut(&mut capture.frame.as_mut().unwrap().pixels)[0] = 255;
        capture.original = Some(("s44".into(), Instant::now()));
        capture.retain_pixels(4, budget);
        assert_eq!(capture.history.len(), 1);
        assert_eq!(capture.history[0].id, "s44");
    }

    #[test]
    fn recovered_crop_becomes_read_only_after_new_image_and_disappears_at_reset() {
        let mut capture = synthetic();
        capture.original.as_mut().unwrap().1 -= Duration::from_secs(36);
        capture.release_expired();
        capture.archive_previous();
        capture.frame = synthetic().frame;
        capture.original = Some(("s43".into(), Instant::now()));
        let area = [0, 0, 2, 2];
        assert!(capture.zoom("s42", "old".into(), area).is_ok());
        assert!(capture.clipboard_image("s42", Some(area)).is_err());
        assert!(capture.clipboard_image("s43", Some(area)).is_ok());
        capture.reset();
        assert!(capture.zoom("s42", "cleared".into(), area).is_err());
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
        capture.original.as_mut().unwrap().1 -= CROP_LIFETIME;
        assert!(capture.zoom("s42", "z".into(), valid).is_err());
        capture.reset();
        assert!(capture.zoom("s42", "z".into(), valid).is_err());
    }

    #[test]
    fn switching_max_edge_on_same_frame_preserves_past_and_clipboard_coordinate_alignment() {
        let bounds = Rect::requested([-1893, -1047, 1601, 837]).unwrap();
        let mut pixels = Vec::with_capacity(1601 * 837 * PIXEL_BYTES);
        for row in 0..837u32 {
            for col in 0..1601u32 {
                pixels.extend_from_slice(&[(col % 251) as u8, (row % 251) as u8, 77, 255]);
            }
        }
        let mut capture = Capture {
            frame: Some(Frame {
                bounds,
                outputs: Vec::new(),
                pixels: Arc::new(pixels),
                encoded: None,
            }),
            ..Capture::default()
        };

        // 1. Capture s1 at default 1280 edge -> displayed = [1280, 669]
        let ov1280 = capture
            .frame
            .as_mut()
            .unwrap()
            .overview_at("s1", 1280)
            .unwrap();
        assert_eq!([ov1280.width, ov1280.height], [1280, 669]);
        capture.original = Some(("s1".into(), Instant::now()));

        // 2. Archive s1 and re-encode same frame as s2 at compact 960 edge -> displayed = [960, 502]
        capture.archive_previous();
        let ov960 = capture
            .frame
            .as_mut()
            .unwrap()
            .overview_at("s2", 960)
            .unwrap();
        assert_eq!([ov960.width, ov960.height], [960, 502]);
        capture.original = Some(("s2".into(), Instant::now()));
        assert!(Arc::ptr_eq(
            &capture.frame.as_ref().unwrap().pixels,
            &capture.history[0].pixels
        ));

        // 3. Old s1 still zooms accurately using its 1280 displayed coords, and rejects clipboard write
        let crop_old = capture
            .zoom("s1", "z_old".into(), [1278, 667, 2, 2])
            .unwrap();
        assert_eq!(crop_old.virtual_origin, [-295, -213]);
        assert_eq!([crop_old.width, crop_old.height], [3, 3]);
        assert!(capture.clipboard_image("s1", Some([0, 0, 10, 10])).is_err());

        // 4. Current s2 zooms and prepares clipboard image using identical 960 displayed coords!
        let region_960 = [958, 500, 2, 2];
        let crop_new = capture.zoom("s2", "z_new".into(), region_960).unwrap();
        let clip_new = capture.clipboard_image("s2", Some(region_960)).unwrap();
        let dib_w = i32::from_le_bytes(clip_new.dib[4..8].try_into().unwrap()) as u32;
        let dib_h = i32::from_le_bytes(clip_new.dib[8..12].try_into().unwrap()) as u32;
        let png_w = u32::from_be_bytes(clip_new.png[16..20].try_into().unwrap());
        let png_h = u32::from_be_bytes(clip_new.png[20..24].try_into().unwrap());
        assert_eq!([dib_w, dib_h], [crop_new.width, crop_new.height]);
        assert_eq!([png_w, png_h], [crop_new.width, crop_new.height]);
        // Out-of-bounds for 960 edge (even though valid for 1280) MUST be rejected!
        assert!(capture
            .zoom("s2", "z_oob".into(), [1000, 10, 10, 10])
            .is_err());
        assert!(capture
            .clipboard_image("s2", Some([1000, 10, 10, 10]))
            .is_err());
    }
}
