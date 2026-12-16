use std::collections::{HashMap, VecDeque};

use aerodesk_protocol::{ImagePayload, ResolvedScreenPoint};

/// Maximum number of image coordinate mappings kept for the active control epoch.
/// Keeps memory tiny and bounded even during long observation/zoom sessions.
const MAX_ACTIVE_IMAGES: usize = 32;

#[derive(Debug, Clone)]
struct RegisteredImage {
    snapshot_id: String,
    control_epoch: u64,
    width: u32,
    height: u32,
    virtual_origin: [i32; 2],
    scale: [f64; 2],
    non_activating_window_id: Option<String>,
}

/// Epoch-bound registry mapping `image_id` (from `desktop_observe` and `desktop_zoom`)
/// to virtual-desktop physical pixel coordinates.
///
/// Guarantees:
/// - Every `image_id` is bound to both its originating `snapshot_id` and `control_epoch`.
/// - Any takeover, pause, stop, release, disconnect, or epoch bump wipes the registry immediately.
/// - Negative multi-monitor origins and per-axis scaling are mapped accurately without caller math.
#[derive(Debug, Default)]
pub struct ImageRegistry {
    active_epoch: Option<u64>,
    entries: HashMap<String, RegisteredImage>,
    order: VecDeque<String>,
}

impl ImageRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.active_epoch = None;
        self.entries.clear();
        self.order.clear();
    }

    /// Returns all currently registered `image_id`s (for diagnostics when evicted by a window switch).
    pub fn image_ids(&self) -> Vec<String> {
        self.order.iter().cloned().collect()
    }

    /// Evicts any registered images belonging to earlier snapshots within the same control epoch
    /// so stale images from superseded `desktop_observe` calls fail pre-check before touching ledger.
    pub fn retain_only_snapshot(&mut self, keep_snapshot_id: &str) {
        self.entries
            .retain(|_, entry| entry.snapshot_id == keep_snapshot_id);
        self.order.retain(|id| self.entries.contains_key(id));
    }

    /// Registers an image payload for `(snapshot_id, control_epoch)`.
    /// If `control_epoch` advances, stale images from earlier epochs are immediately discarded.
    pub fn register(&mut self, snapshot_id: &str, control_epoch: u64, payload: &ImagePayload) {
        self.register_with_window(snapshot_id, control_epoch, payload, None);
    }

    /// Registers an image payload while optionally recording its originating `non_activating` window id
    /// so post-action observation after clicking/scrolling that image re-observes the same floating window
    /// rather than an unrelated foreground background window.
    pub fn register_with_window(
        &mut self,
        snapshot_id: &str,
        control_epoch: u64,
        payload: &ImagePayload,
        non_activating_window_id: Option<String>,
    ) {
        if self.active_epoch != Some(control_epoch) {
            self.clear();
            self.active_epoch = Some(control_epoch);
        }
        if payload.image_id.trim().is_empty() || payload.width == 0 || payload.height == 0 {
            return;
        }
        let id = payload.image_id.clone();
        if !self.entries.contains_key(&id) {
            while self.order.len() >= MAX_ACTIVE_IMAGES {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
            self.order.push_back(id.clone());
        }
        self.entries.insert(
            id,
            RegisteredImage {
                snapshot_id: snapshot_id.to_string(),
                control_epoch,
                width: payload.width,
                height: payload.height,
                virtual_origin: payload.virtual_origin,
                scale: payload.scale,
                non_activating_window_id,
            },
        );
    }

    /// Returns the originating `non_activating` window id for `image_id` if registered on `current_epoch`.
    pub fn non_activating_window_for_image(
        &self,
        image_id: &str,
        current_epoch: u64,
    ) -> Option<String> {
        if self.active_epoch != Some(current_epoch) {
            return None;
        }
        self.entries
            .get(image_id)
            .filter(|e| e.control_epoch == current_epoch)
            .and_then(|e| e.non_activating_window_id.clone())
    }

    /// Returns the originating `non_activating` window id for any registered image of `snapshot_id`
    /// on `current_epoch` (so `desktop_zoom` crops inherit the same non-activating window binding).
    pub fn non_activating_window_for_snapshot(
        &self,
        snapshot_id: &str,
        current_epoch: u64,
    ) -> Option<String> {
        if self.active_epoch != Some(current_epoch) {
            return None;
        }
        self.entries.values().find_map(|e| {
            (e.control_epoch == current_epoch && e.snapshot_id == snapshot_id)
                .then(|| e.non_activating_window_id.clone())
                .flatten()
        })
    }

    /// Resolves `(image_id, x, y)` against the current live `control_epoch`.
    /// Returns an explanatory stale-reference error if the epoch changed, `image_id` is unknown,
    /// or `(x, y)` lies outside the registered image bounds.
    pub fn resolve_point(
        &self,
        image_id: &str,
        x: i32,
        y: i32,
        current_epoch: u64,
    ) -> Result<ResolvedScreenPoint, String> {
        if self.active_epoch != Some(current_epoch) {
            return Err(format!(
                "image_id '{image_id}' expired because control epoch changed; call desktop_observe again."
            ));
        }
        let entry = self.entries.get(image_id).ok_or_else(|| {
            format!(
                "image_id '{image_id}' is not registered in the current control epoch; call desktop_observe or desktop_zoom again."
            )
        })?;
        if entry.control_epoch != current_epoch {
            return Err(format!(
                "image_id '{image_id}' belongs to stale epoch {}; current epoch is {current_epoch}.",
                entry.control_epoch
            ));
        }
        let payload_view = ImagePayload {
            image_id: image_id.to_string(),
            mime_type: String::new(),
            width: entry.width,
            height: entry.height,
            virtual_origin: entry.virtual_origin,
            scale: entry.scale,
            data_base64: String::new(),
        };
        let [sx, sy] = payload_view.map_image_point_to_screen(x, y)?;
        Ok(ResolvedScreenPoint {
            x: sx,
            y: sy,
            image_id: image_id.to_string(),
            snapshot_id: entry.snapshot_id.clone(),
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_img(id: &str, origin: [i32; 2], scale: [f64; 2], w: u32, h: u32) -> ImagePayload {
        ImagePayload {
            image_id: id.into(),
            mime_type: "image/png".into(),
            width: w,
            height: h,
            virtual_origin: origin,
            scale,
            data_base64: String::new(),
        }
    }

    #[test]
    fn maps_negative_multimonitor_and_scaled_zoom_coordinates_accurately() {
        let mut reg = ImageRegistry::new();
        // Matches docs/03 example: crop origin (-400, 80), scale 1.0, point (60, 20) -> (-340, 100)
        reg.register("s8", 3, &sample_img("crop3", [-400, 80], [1.0, 1.0], 200, 120));
        let pt = reg.resolve_point("crop3", 60, 20, 3).expect("valid");
        assert_eq!(pt.x, -340);
        assert_eq!(pt.y, 100);
        assert_eq!(pt.snapshot_id, "s8");

        // Downscaled overview image (scale 2.0) maps (50, 30) -> (100, 60)
        reg.register("s8", 3, &sample_img("img1", [0, 0], [2.0, 2.0], 1280, 800));
        let pt2 = reg.resolve_point("img1", 50, 30, 3).expect("valid scaled");
        assert_eq!(pt2.x, 100);
        assert_eq!(pt2.y, 60);

        // Out-of-bounds rejected
        assert!(reg.resolve_point("crop3", 200, 10, 3).is_err());
        assert!(reg.resolve_point("crop3", -1, 10, 3).is_err());

        // Epoch bump immediately invalidates old image_id
        assert!(reg.resolve_point("crop3", 60, 20, 4).is_err());
    }

    #[test]
    fn evicts_oldest_entries_beyond_bound_and_clears_on_epoch_switch() {
        let mut reg = ImageRegistry::new();
        for i in 0..(MAX_ACTIVE_IMAGES + 5) {
            reg.register("s1", 1, &sample_img(&format!("img{i}"), [0, 0], [1.0, 1.0], 100, 100));
        }
        assert_eq!(reg.len(), MAX_ACTIVE_IMAGES);
        assert!(reg.resolve_point("img0", 1, 1, 1).is_err());
        assert!(reg.resolve_point(&format!("img{}", MAX_ACTIVE_IMAGES + 4), 1, 1, 1).is_ok());

        // Switching to epoch 2 wipes all epoch 1 entries
        reg.register("s2", 2, &sample_img("new1", [0, 0], [1.0, 1.0], 100, 100));
        assert_eq!(reg.len(), 1);
        assert!(reg.resolve_point("new1", 1, 1, 2).is_ok());
    }
}
