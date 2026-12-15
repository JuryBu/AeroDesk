use super::*;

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
        if baseline.stamp.elapsed() >= FRAME_LIFETIME {
            self.reset();
            return Err("stale_ref:复核时原始画面已过期".into());
        }
        match result {
            Ok(true) => {
                self.baseline = Some(baseline);
                Ok(true)
            }
            result => {
                self.reset();
                result.map_err(|error| format!("stale_ref:无法复核原始画面：{error}"))
            }
        }
    }

    fn take_baseline(&mut self, snapshot: &str, points: &[[i32; 2]]) -> Result<Baseline, String> {
        if let Some(baseline) = self.baseline.take() {
            if baseline.snapshot == snapshot
                && baseline.stamp.elapsed() < FRAME_LIFETIME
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
            .take_if(|(label, _)| label.as_str() == snapshot)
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
                let mapped = self.map_tile(&texture, &tile)?;
                if !patch.matches_tile(&tile, |row| mapped.row(row)) {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if let Some(unchanged) = update {
            self.has_pixels = false;
            Ok(unchanged)
        } else {
            Ok(true)
        }
    }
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
        let stride = self.bounds.size()[0] as usize * PIXEL_BYTES;
        tile.paint(&mut current, stride, rows);
        current == self.pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic() -> (Rect, OutputKey, Vec<u8>) {
        let rect = Rect::requested([-64, 79, 64, 3]).unwrap();
        let key = OutputKey {
            adapter: (0, 0),
            monitor: 1,
            name: [0; 32],
            rect,
            rotation: Rotation::Upright,
        };
        let pixels = (0..192u8).flat_map(|index| [index, 22, 33, 255]).collect();
        (rect, key, pixels)
    }

    #[test]
    fn compares_only_the_original_local_pixels_at_negative_origin() {
        let (bounds, key, mut pixels) = synthetic();
        let point = [-25, 80];
        let original = Patch::from_original(bounds, &pixels, key, point).unwrap();
        assert_eq!(original.bounds, Rect::requested([-49, 79, 49, 3]).unwrap());
        let tile = Tile::new(original.bounds, key.rect, original.bounds, key.rotation);
        let matches = |pixels: &[u8]| {
            let live = Patch::from_original(bounds, pixels, key, point).unwrap();
            let stride = live.bounds.size()[0] as usize * PIXEL_BYTES;
            original.matches_tile(&tile, |row| &live.pixels[row * stride..(row + 1) * stride])
        };
        pixels[0] ^= 1;
        assert!(matches(&pixels));
        pixels[15 * PIXEL_BYTES] ^= 1;
        assert!(!matches(&pixels));
        assert!(Patch::from_original(bounds, &pixels, key, [0, 80]).is_none());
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
