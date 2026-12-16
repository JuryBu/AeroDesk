use super::*;

mod structure;

const PATCH_RADIUS: i32 = 24;

pub(super) struct Baseline {
    snapshot: String,
    pub(super) stamp: Instant,
    patches: Vec<Patch>,
}

struct Patch {
    point: [i32; 2],
    bounds: Rect,
    output: OutputKey,
    pixels: Vec<u8>,
}

impl Capture {
    pub(crate) fn matches_original(
        &mut self,
        snapshot: &str,
        points: &[[i32; 2]],
    ) -> Result<bool, String> {
        let baseline = self.take_baseline(snapshot, points)?;
        let result = PhysicalDpi::enter().and_then(|_dpi| {
            self.compare_desktop(&baseline)
                .map_err(|error| error.to_string())
        });
        self.finish_comparison(baseline, result)
    }

    fn finish_comparison(
        &mut self,
        baseline: Baseline,
        result: Result<bool, String>,
    ) -> Result<bool, String> {
        if baseline.stamp.elapsed() >= FRAME_LIFETIME {
            return Err("stale_ref:复核时原始画面已过期".into());
        }
        match result {
            Ok(true) => {
                self.baseline = Some(baseline);
                Ok(true)
            }
            Ok(false) => Err("stale_ref:原图中要操作的位置已经改变".into()),
            Err(error) => Err(format!("stale_ref:无法复核原始画面：{error}")),
        }
    }

    fn take_baseline(&mut self, snapshot: &str, points: &[[i32; 2]]) -> Result<Baseline, String> {
        if let Some(baseline) = self.baseline.take_if(|saved| saved.snapshot == snapshot) {
            if baseline.stamp.elapsed() < FRAME_LIFETIME
                && baseline
                    .patches
                    .iter()
                    .map(|patch| patch.point)
                    .eq(points.iter().copied())
            {
                return Ok(baseline);
            }
            return Err("stale_ref:复核点位已改变或原始画面已过期".into());
        }
        let (snapshot, stamp) = self
            .original
            .take_if(|(label, stamp)| {
                label.as_str() == snapshot && stamp.elapsed() < FRAME_LIFETIME
            })
            .ok_or("stale_ref:没有可复核的原始画面，请重新观察")?;
        if stamp.elapsed() >= FRAME_LIFETIME || !matches!(points.len(), 1 | 2) {
            return Err("stale_ref:原始画面已过期或复核点位无效".into());
        }
        let frame = self.frame.as_ref().ok_or("stale_ref:原始画面已释放")?;
        let patches = points
            .iter()
            .map(|point| {
                frame
                    .outputs
                    .iter()
                    .filter(|output| output.has_pixels)
                    .find_map(|output| {
                        Patch::from_original(frame.bounds, &frame.pixels, output.key, *point)
                    })
                    .ok_or("stale_ref:复核点位没有可用的原始像素")
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Baseline {
            snapshot,
            stamp,
            patches,
        })
    }

    fn compare_desktop(&mut self, baseline: &Baseline) -> GrabResult<bool> {
        let factory = self.factory.as_ref().ok_or(GrabError::Changed)?;
        let frame = self.frame.as_mut().ok_or(GrabError::Changed)?;
        if !frame.layout_is_current(factory)? {
            return Ok(false);
        }
        for output in &mut frame.outputs {
            if !output.matches_patches(&baseline.patches)? {
                return Ok(false);
            }
        }
        frame.layout_is_current(factory)
    }
}

impl Frame {
    fn layout_is_current(&self, factory: &IDXGIFactory1) -> GrabResult<bool> {
        Ok(unsafe { factory.IsCurrent() }.as_bool()
            && self.same_outputs(&outputs_for(factory, self.bounds)?))
    }
}

impl OutputCapture {
    fn matches_patches(&mut self, patches: &[Patch]) -> GrabResult<bool> {
        if !patches.iter().any(|patch| patch.output == self.key) {
            return Ok(true);
        }
        let update = self.read_update(true, Instant::now(), |resource| {
            let texture = self.desktop_texture(resource)?;
            for patch in patches.iter().filter(|patch| patch.output == self.key) {
                let tile = Tile::new(patch.bounds, self.key.rect, patch.bounds, self.key.rotation);
                let staging = self.device.staging_texture(tile.size())?;
                let mapped = self.map_staging(&texture, &tile, &staging)?;
                if !patch.matches_tile(&tile, |row| mapped.row(row)) {
                    return Ok(false);
                }
            }
            Ok(true)
        });
        use_patch_update(&mut self.has_pixels, update)
    }
}

fn use_patch_update(has_pixels: &mut bool, update: GrabResult<Option<bool>>) -> GrabResult<bool> {
    if !matches!(&update, Ok(None)) {
        *has_pixels = false;
    }
    update.map(|matched| matched.unwrap_or(true))
}

impl Patch {
    fn from_original(
        frame: Rect,
        pixels: &[u8],
        output: OutputKey,
        point: [i32; 2],
    ) -> Option<Self> {
        let [point_x, point_y] = point;
        let covered = frame.intersect(output.rect)?;
        if !(covered.left..covered.right).contains(&point_x)
            || !(covered.top..covered.bottom).contains(&point_y)
        {
            return None;
        }
        let bounds = covered.intersect(Rect {
            left: point_x.saturating_sub(PATCH_RADIUS),
            top: point_y.saturating_sub(PATCH_RADIUS),
            right: point_x.saturating_add(PATCH_RADIUS + 1),
            bottom: point_y.saturating_add(PATCH_RADIUS + 1),
        })?;
        let [width, height] = bounds.size().map(|extent| extent as usize);
        let stride = frame.size()[0] as usize * PIXEL_BYTES;
        let start = bounds.top.abs_diff(frame.top) as usize * stride
            + bounds.left.abs_diff(frame.left) as usize * PIXEL_BYTES;
        let mut patch = Vec::with_capacity(width * height * PIXEL_BYTES);
        for row in 0..height {
            let offset = start + row * stride;
            patch.extend_from_slice(pixels.get(offset..offset + width * PIXEL_BYTES)?);
        }
        Some(Self {
            point,
            bounds,
            output,
            pixels: patch,
        })
    }

    fn matches_tile<'row>(&self, tile: &Tile, rows: impl Fn(usize) -> &'row [u8]) -> bool {
        let mut current = vec![0; self.pixels.len()];
        let size = self.bounds.size().map(|extent| extent as usize);
        let center = [
            self.point[0].abs_diff(self.bounds.left) as usize,
            self.point[1].abs_diff(self.bounds.top) as usize,
        ];
        tile.paint(&mut current, size[0] * PIXEL_BYTES, rows);
        structure::matches(&self.pixels, &current, size, center)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(rect: Rect) -> OutputKey {
        OutputKey {
            adapter: (0, 0),
            monitor: 1,
            name: [0; 32],
            rect,
            rotation: Rotation::Upright,
        }
    }

    fn synthetic() -> (Rect, OutputKey, Vec<u8>) {
        let rect = Rect::requested([-64, 79, 64, 3]).unwrap();
        let pixels = (0..192u8).flat_map(|index| [index, 22, 33, 255]).collect();
        (rect, output(rect), pixels)
    }

    fn textured_scene() -> (Rect, OutputKey, Vec<u8>) {
        let rect = Rect::requested([-91, -43, 73, 69]).unwrap();
        let [width, height] = rect.size();
        let pixels = (0..height)
            .flat_map(|row| {
                (0..width).flat_map(move |col| {
                    let shade = 40 + ((row * 17 + col * 11) % 110) as u8;
                    [shade, shade + 9, shade + 16, 255]
                })
            })
            .collect();
        (rect, output(rect), pixels)
    }

    fn matches_scene(original: &Patch, frame: Rect, pixels: &[u8]) -> bool {
        let live = Patch::from_original(frame, pixels, original.output, original.point).unwrap();
        let tile = Tile::new(
            original.bounds,
            original.output.rect,
            original.bounds,
            original.output.rotation,
        );
        let stride = live.bounds.size()[0] as usize * PIXEL_BYTES;
        original.matches_tile(&tile, |row| &live.pixels[row * stride..(row + 1) * stride])
    }

    fn paint(frame: Rect, pixels: &mut [u8], [col, row]: [i32; 2], bgr: [u8; 3]) {
        let [width, _] = frame.size();
        let index = ((row - frame.top) as usize * width as usize + (col - frame.left) as usize)
            * PIXEL_BYTES;
        pixels[index..index + 3].copy_from_slice(&bgr);
    }

    #[test]
    fn compares_only_the_original_local_pixels_at_negative_origin() {
        let (bounds, key, mut pixels) = synthetic();
        let point = [-25, 80];
        let original = Patch::from_original(bounds, &pixels, key, point).unwrap();
        assert_eq!(original.bounds, Rect::requested([-49, 79, 49, 3]).unwrap());
        pixels[0] ^= 1;
        assert!(matches_scene(&original, bounds, &pixels));
        pixels[15 * PIXEL_BYTES] ^= 1;
        assert!(!matches_scene(&original, bounds, &pixels));
        assert!(Patch::from_original(bounds, &pixels, key, [0, 80]).is_none());
    }

    #[test]
    fn accepts_only_small_uniform_tint_and_sparse_outer_particles() {
        let (bounds, key, pixels) = textured_scene();
        let patch = Patch::from_original(bounds, &pixels, key, [-53, -8]).unwrap();
        for brightness in [-8, 0, 12, 22] {
            let mut live = pixels.clone();
            for pixel in live.chunks_exact_mut(PIXEL_BYTES) {
                for channel in &mut pixel[..3] {
                    *channel = (i16::from(*channel) + brightness) as u8;
                }
            }
            paint(bounds, &mut live, [-72, 7], [217, 77, 31]);
            paint(bounds, &mut live, [-35, -27], [191, 162, 57]);
            assert_eq!(matches_scene(&patch, bounds, &live), brightness <= 18);
        }
    }

    #[test]
    fn rejects_a_changed_core_stroke_a_popup_and_an_outer_repaint() {
        let (bounds, key, pixels) = textured_scene();
        let patch = Patch::from_original(bounds, &pixels, key, [-53, -8]).unwrap();
        let mut changed_text = pixels.clone();
        paint(bounds, &mut changed_text, [-52, -11], [236, 236, 236]);
        assert!(!matches_scene(&patch, bounds, &changed_text));

        for (columns, rows) in [(-58..-40, -14..-2), (-72..-66, -30..-21)] {
            let mut live = pixels.clone();
            for row in rows {
                for col in columns.clone() {
                    paint(bounds, &mut live, [col, row], [221, 200, 206]);
                }
            }
            assert!(!matches_scene(&patch, bounds, &live));
        }

        let mut too_many_particles = pixels.clone();
        for col in (-74..=-34).step_by(5) {
            for row in [-30, 14] {
                paint(bounds, &mut too_many_particles, [col, row], [225, 194, 68]);
            }
        }
        assert!(!matches_scene(&patch, bounds, &too_many_particles));
    }

    #[test]
    fn a_rotated_edge_patch_uses_its_own_size_stride_and_display_origin() {
        let (bounds, mut key, pixels) = textured_scene();
        let [width, height] = bounds.size().map(|value| value as usize);
        for rotation in [Rotation::Upright, Rotation::Clockwise, Rotation::HalfTurn, Rotation::CounterClockwise] {
            key.rotation = rotation;
            let patch = Patch::from_original(bounds, &pixels, key, [bounds.left, bounds.top + 32]).unwrap();
            let tile = Tile::new(patch.bounds, key.rect, patch.bounds, rotation);
            let [columns, rows] = tile.size().map(|value| value as usize);
            assert_eq!(tile.size(), rotation.surface_size([25, 49]));
            let pitch = columns * PIXEL_BYTES + 12;
            let mut mapped = vec![211; rows * pitch];
            for row in 0..rows {
                for col in 0..columns {
                    let source_col = tile.source.left as usize + col;
                    let source_row = tile.source.top as usize + row;
                    let (physical_col, physical_row) = match rotation {
                        Rotation::Upright => (source_col, source_row),
                        Rotation::Clockwise => (width - 1 - source_row, source_col),
                        Rotation::HalfTurn => (width - 1 - source_col, height - 1 - source_row),
                        Rotation::CounterClockwise => (source_row, height - 1 - source_col),
                    };
                    let start = (physical_row * width + physical_col) * PIXEL_BYTES;
                    let dest = row * pitch + col * PIXEL_BYTES;
                    mapped[dest..dest + PIXEL_BYTES].copy_from_slice(&pixels[start..start + PIXEL_BYTES]);
                }
            }
            assert!(patch.matches_tile(&tile, |row| &mapped[row * pitch..(row + 1) * pitch]));
            mapped[0] ^= 255;
            assert!(!patch.matches_tile(&tile, |row| &mapped[row * pitch..(row + 1) * pitch]));
        }
    }

    #[test]
    fn four_pixel_translation_cannot_be_treated_as_lighting_or_two_particles() {
        let (bounds, key, pixels) = textured_scene();
        for offsets in [[-1, 3], [-17, -13]] {
            let mut original = pixels.clone();
            let mut shifted = pixels.clone();
            paint(
                bounds,
                &mut original,
                [-53 + offsets[0], -8],
                [223, 192, 41],
            );
            paint(bounds, &mut shifted, [-53 + offsets[1], -8], [223, 192, 41]);
            let patch = Patch::from_original(bounds, &original, key, [-53, -8]).unwrap();
            assert!(!matches_scene(&patch, bounds, &shifted));
        }
    }

    #[test]
    fn overlapping_patches_keep_each_target_core_protected() {
        let (bounds, key, mut pixels) = textured_scene();
        let first = Patch::from_original(bounds, &pixels, key, [-53, -8]).unwrap();
        let second = Patch::from_original(bounds, &pixels, key, [-35, -8]).unwrap();
        assert!(first.bounds.intersect(second.bounds).is_some());
        paint(bounds, &mut pixels, second.point, [240, 210, 24]);
        assert!(matches_scene(&first, bounds, &pixels));
        assert!(!matches_scene(&second, bounds, &pixels));
    }

    #[test]
    fn consuming_or_failing_to_sample_an_update_invalidates_the_full_canvas() {
        let mut has_pixels = true;
        assert!(use_patch_update(&mut has_pixels, Ok(None)).unwrap());
        assert!(has_pixels);
        assert!(use_patch_update(&mut has_pixels, Ok(Some(true))).unwrap());
        assert!(use_patch_update(&mut has_pixels, Ok(None)).unwrap());
        assert!(!has_pixels);

        let mut has_pixels = true;
        assert!(!use_patch_update(&mut has_pixels, Ok(Some(false))).unwrap());
        assert!(!has_pixels);

        let mut has_pixels = true;
        assert!(use_patch_update(&mut has_pixels, Err(GrabError::Changed)).is_err());
        assert!(!has_pixels);
    }

    #[test]
    fn pixel_failure_releases_the_reference_without_dropping_the_canvas() {
        let (bounds, key, pixels) = textured_scene();
        let points = [[-53, -8]];
        let mut capture = Capture::new();
        let patch = Patch::from_original(bounds, &pixels, key, points[0]).unwrap();
        capture.frame = Some(Frame {
            bounds,
            outputs: Vec::new(),
            pixels: pixels.into(),
            encoded: None,
        });
        capture.baseline = Some(Baseline {
            snapshot: "original".into(),
            stamp: Instant::now(),
            patches: vec![patch],
        });
        assert!(capture.take_baseline("unrelated", &points).is_err());
        let baseline = capture.take_baseline("original", &points).unwrap();
        assert!(capture
            .finish_comparison(baseline, Ok(false))
            .unwrap_err()
            .starts_with("stale_ref:"));
        assert!(capture.take_baseline("original", &points).is_err());
        assert!(capture.frame.is_some());
    }

    #[test]
    fn repeat_keeps_both_points_and_never_restores_zoom() {
        let (bounds, key, pixels) = synthetic();
        let points = [[-64, 79], [-1, 81]];
        let mut capture = Capture::new();
        let stamp = Instant::now();
        capture.baseline = Some(Baseline {
            snapshot: "original".into(),
            stamp,
            patches: points
                .map(|point| Patch::from_original(bounds, &pixels, key, point).unwrap())
                .into(),
        });
        let baseline = capture.take_baseline("original", &points).unwrap();
        assert_eq!(baseline.stamp, stamp);
        capture.baseline = Some(baseline);
        assert!(capture
            .zoom("original", "crop".into(), [0, 0, 1, 1])
            .is_err());
        assert!(capture
            .take_baseline("original", &[points[1], points[0]])
            .is_err());
        assert!(capture.take_baseline("original", &points).is_err());
    }

    #[test]
    fn expired_or_released_baseline_cannot_be_used_again() {
        let (bounds, key, pixels) = synthetic();
        let point = [-1, 81];
        let mut capture = Capture::new();
        let baseline = |stamp| Baseline {
            snapshot: "original".into(),
            stamp,
            patches: vec![Patch::from_original(bounds, &pixels, key, point).unwrap()],
        };
        capture.baseline = Some(baseline(Instant::now() - FRAME_LIFETIME));
        assert!(capture.remaining().is_zero());
        assert!(capture.take_baseline("original", &[point]).is_err());
        capture.baseline = Some(baseline(Instant::now()));
        capture.reset();
        assert!(capture.take_baseline("original", &[point]).is_err());
    }
}
