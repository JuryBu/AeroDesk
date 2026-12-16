use super::{DetailLevel, ObserveRequest, ObserveView};

const BRIEF_LIMIT: usize = 8;
const COMBINED_LIMIT: usize = 16;
const FLOATING_OVERVIEW_EDGE: u32 = 1_600;

pub(super) fn includes_image(request: &ObserveRequest) -> bool {
    matches!(request.view, ObserveView::Image | ObserveView::Both) || request.region.is_some()
}

pub(super) struct Plan {
    pub element_limit: Option<usize>,
    pub max_edge: Option<u32>,
    pub force_image: bool,
    pub image_only_reason: Option<&'static str>,
}

impl Plan {
    pub(super) fn new(request: &ObserveRequest, non_activating: bool) -> Self {
        let combined = request.view == ObserveView::Both;
        let wants_elements = request.view != ObserveView::Image;
        let limit = match request.detail {
            DetailLevel::Brief => BRIEF_LIMIT,
            DetailLevel::Normal if combined => COMBINED_LIMIT,
            DetailLevel::Normal => 24,
            DetailLevel::Full => 96,
        };
        let image_only_reason = if wants_elements && request.region.is_some() {
            Some("局部观察仅返回所选区域图片")
        } else if wants_elements && non_activating {
            Some("非激活工具窗仅返回图片")
        } else {
            None
        };
        let default_edge = if non_activating && request.region.is_none() {
            Some(FLOATING_OVERVIEW_EDGE)
        } else {
            combined.then_some(crate::capture::COMBINED_OVERVIEW_EDGE)
        };
        Self {
            element_limit: (wants_elements && image_only_reason.is_none()).then_some(limit),
            max_edge: request.max_edge.or(default_edge),
            force_image: includes_image(request) || non_activating,
            image_only_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_forces_an_image_with_a_bounded_tree_and_respects_explicit_resolution() {
        let mut request = ObserveRequest {
            view: ObserveView::Both,
            ..Default::default()
        };
        let combined = Plan::new(&request, false);
        assert!(combined.force_image && includes_image(&request));
        assert_eq!(combined.element_limit, Some(16));
        assert_eq!(combined.max_edge, Some(960));
        assert!(combined.image_only_reason.is_none());
        request.max_edge = Some(768);
        assert_eq!(Plan::new(&request, false).max_edge, Some(768));
        request.detail = DetailLevel::Brief;
        assert_eq!(Plan::new(&request, false).element_limit, Some(8));
        request.detail = DetailLevel::Full;
        request.max_edge = Some(1920);
        let full = Plan::new(&request, false);
        assert_eq!(full.element_limit, Some(96));
        assert_eq!(full.max_edge, Some(1920));
    }

    #[test]
    fn combined_never_exposes_controls_outside_a_crop_or_behind_a_tool() {
        let mut request = ObserveRequest {
            view: ObserveView::Both,
            ..Default::default()
        };
        let tool = Plan::new(&request, true);
        assert!(tool.force_image && tool.element_limit.is_none());
        assert!(tool.image_only_reason.is_some());
        request.region = Some([0, 0, 60, 32]);
        let crop = Plan::new(&request, false);
        assert_eq!(crop.max_edge, Some(960));
        assert!(crop.force_image && crop.element_limit.is_none());
        assert!(crop.image_only_reason.is_some());
    }

    #[test]
    fn floating_overviews_preserve_legibility_without_forcing_explicit_sizes_or_crops() {
        for view in [ObserveView::Auto, ObserveView::Image, ObserveView::Both, ObserveView::Tree] {
            let mut request = ObserveRequest { view, detail: DetailLevel::Full, ..Default::default() };
            let floating = Plan::new(&request, true);
            assert!(floating.force_image && floating.element_limit.is_none());
            assert_eq!(floating.max_edge, Some(1600));
            assert_eq!(floating.image_only_reason.is_some(), view != ObserveView::Image);
            request.max_edge = Some(720);
            assert_eq!(Plan::new(&request, true).max_edge, Some(720));
            request.max_edge = None;
            request.region = Some([10, 3, 110, 20]);
            let crop = Plan::new(&request, true);
            assert_eq!(crop.max_edge, (view == ObserveView::Both).then_some(960));
            assert!(crop.force_image && crop.element_limit.is_none());
            assert_eq!(crop.image_only_reason.is_some(), view != ObserveView::Image);
        }
    }

    #[test]
    fn legacy_views_keep_their_capture_and_clipboard_boundaries() {
        for view in [ObserveView::Auto, ObserveView::Tree, ObserveView::Image] {
            for (detail, limit) in [
                (DetailLevel::Brief, 8),
                (DetailLevel::Normal, 24),
                (DetailLevel::Full, 96),
            ] {
                let request = ObserveRequest { view, detail, ..Default::default() };
                let plan = Plan::new(&request, false);
                assert_eq!(plan.force_image, view == ObserveView::Image);
                assert_eq!(plan.max_edge, None);
                assert_eq!(plan.element_limit, (view != ObserveView::Image).then_some(limit));
                assert_eq!(includes_image(&request), view == ObserveView::Image);
            }
        }
    }
}
