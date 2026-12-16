use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    GdiGradientFill, GRADIENT_FILL_RECT_H, GRADIENT_FILL_RECT_V, GRADIENT_RECT, HDC, TRIVERTEX,
};

use super::{Screen, Strip};

#[cfg(test)]
mod proof;

pub(super) const PAINT_SLOT: isize = -1;
const CYCLE: Duration = Duration::from_secs(24);
const COLORS: [[u8; 3]; 4] = [
    [239, 166, 191],
    [247, 193, 144],
    [143, 218, 203],
    [196, 167, 237],
];
const KNOT_COUNT: usize = 4 + COLORS.len();

thread_local! {
    static PAINT: RefCell<PaintState> = RefCell::default();
}

#[derive(Default)]
struct PaintState {
    phase: f64,
    strips: HashMap<isize, FlowStrip>,
}

pub(super) struct PaintRegistration {
    window: HWND,
}

impl PaintRegistration {
    pub(super) fn new(window: HWND, strip: FlowStrip) -> Self {
        let _ = PAINT.with(|state| state.borrow_mut().strips.insert(window.0 as isize, strip));
        Self { window }
    }
}

impl Drop for PaintRegistration {
    fn drop(&mut self) {
        let _ = PAINT.with(|state| state.borrow_mut().strips.remove(&(self.window.0 as isize)));
    }
}

pub(super) fn set_elapsed(elapsed: Duration) {
    PAINT.with(|state| state.borrow_mut().phase = phase_at(elapsed));
}

fn phase_at(elapsed: Duration) -> f64 {
    (elapsed.as_nanos() % CYCLE.as_nanos()) as f64 / CYCLE.as_nanos() as f64
}

pub(super) fn paint(window: HWND, dc: HDC) -> bool {
    let snapshot = PAINT.with(|state| {
        let state = state.borrow();
        state
            .strips
            .get(&(window.0 as isize))
            .map(|strip| (*strip, state.phase))
    });
    snapshot.is_some_and(|(strip, phase)| strip.draw(dc, phase))
}

#[derive(Clone, Copy)]
pub(super) enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy)]
pub(super) struct FlowStrip {
    horizontal: bool,
    length: i32,
    thickness: i32,
    offset: i32,
    span: i32,
    anchor: i64,
    direction: i64,
    perimeter: i64,
    feather: bool,
}

impl FlowStrip {
    pub(super) fn new(screen: Screen, side: Side, strip: Strip, inset: i32, depth: i32) -> Self {
        let pad_horizontal = depth.min(screen.width / 2);
        let pad_vertical = depth.min(screen.height / 2);
        let horizontal_span = screen.width - 2 * pad_horizontal;
        let vertical_span = screen.height - 2 * pad_vertical;
        let across = i64::from(horizontal_span);
        let down = i64::from(vertical_span);
        let perimeter = 2 * (across + down);
        let horizontal = matches!(side, Side::Top | Side::Bottom);
        let (length, thickness, offset, span) = if horizontal {
            (
                strip.width,
                strip.height,
                inset + strip.left - pad_horizontal,
                horizontal_span,
            )
        } else {
            (
                strip.height,
                strip.width,
                inset + strip.top - pad_vertical,
                vertical_span,
            )
        };
        let (anchor, direction) = match side {
            Side::Top => (0, 1),
            Side::Right => (across, 1),
            Side::Bottom => (2 * across + down, -1),
            Side::Left => (perimeter, -1),
        };
        Self {
            horizontal,
            length,
            thickness,
            offset,
            span,
            anchor,
            direction,
            perimeter: perimeter.max(1),
            feather: inset != 0,
        }
    }

    fn color_at(self, position: i32, phase: f64) -> [u8; 3] {
        let along = i64::from((self.offset + position).clamp(0, self.span));
        let distance = (self.anchor + self.direction * along).rem_euclid(self.perimeter);
        let units =
            (distance as f64 / self.perimeter as f64 - phase).rem_euclid(1.0) * COLORS.len() as f64;
        let index = units as usize % COLORS.len();
        let first = COLORS[index];
        let second = COLORS[(index + 1) % COLORS.len()];
        std::array::from_fn(|channel| {
            let start = f64::from(first[channel]);
            let blended = start + (f64::from(second[channel]) - start) * units.fract();
            let color = if self.feather {
                blended + (255.0 - blended) * 0.2
            } else {
                blended
            };
            color.round() as u8
        })
    }

    fn knots(self, phase: f64) -> [i32; KNOT_COUNT] {
        let start = (-self.offset).clamp(0, self.length);
        let end = (self.span - self.offset).clamp(0, self.length);
        let mut knots = [0; KNOT_COUNT];
        knots[..4].copy_from_slice(&[0, start, end, self.length]);
        for (index, knot) in knots[4..].iter_mut().enumerate() {
            let distance = (phase + index as f64 / COLORS.len() as f64).rem_euclid(1.0)
                * self.perimeter as f64;
            let position =
                self.direction as f64 * (distance - self.anchor as f64) - f64::from(self.offset);
            *knot = position.round().clamp(f64::from(start), f64::from(end)) as i32;
        }
        knots.sort_unstable();
        knots
    }

    fn vertex(self, position: i32, across: i32, phase: f64) -> TRIVERTEX {
        let [red, green, blue] = self.color_at(position, phase);
        let (horizontal, vertical) = if self.horizontal {
            (position, across)
        } else {
            (across, position)
        };
        TRIVERTEX {
            x: horizontal,
            y: vertical,
            Red: u16::from(red) << 8,
            Green: u16::from(green) << 8,
            Blue: u16::from(blue) << 8,
            Alpha: 0,
        }
    }

    fn draw(self, dc: HDC, phase: f64) -> bool {
        let mut vertices = [TRIVERTEX::default(); 2 * (KNOT_COUNT - 1)];
        let mut rectangles = [GRADIENT_RECT::default(); KNOT_COUNT - 1];
        let mut count = 0;
        for pair in self.knots(phase).windows(2) {
            if pair[0] == pair[1] {
                continue;
            }
            let vertex = 2 * count;
            vertices[vertex] = self.vertex(pair[0], 0, phase);
            vertices[vertex + 1] = self.vertex(pair[1], self.thickness, phase);
            rectangles[count] = GRADIENT_RECT {
                UpperLeft: vertex as u32,
                LowerRight: (vertex + 1) as u32,
            };
            count += 1;
        }
        let mode = if self.horizontal {
            GRADIENT_FILL_RECT_H
        } else {
            GRADIENT_FILL_RECT_V
        };
        unsafe {
            GdiGradientFill(
                dc,
                &vertices[..2 * count],
                rectangles.as_ptr().cast(),
                count as u32,
                mode,
            )
        }
        .as_bool()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strips(width: i32, height: i32, inset: i32, thickness: i32) -> [FlowStrip; 4] {
        let screen = Screen {
            left: -700,
            top: -120,
            width,
            height,
        };
        let inner = Screen {
            left: screen.left + inset,
            top: screen.top + inset,
            width: width - 2 * inset,
            height: height - 2 * inset,
        };
        let [top, bottom, left, right] = inner.strips(thickness);
        [
            FlowStrip::new(screen, Side::Top, top, inset, 32),
            FlowStrip::new(screen, Side::Right, right, inset, 32),
            FlowStrip::new(screen, Side::Bottom, bottom, inset, 32),
            FlowStrip::new(screen, Side::Left, left, inset, 32),
        ]
    }

    #[test]
    fn pastels_vary_along_the_edge_and_flow_clockwise_on_a_stable_cycle() {
        let [top, right, bottom, left] = strips(400, 400, 0, 4);
        let start = phase_at(Duration::ZERO);
        assert_eq!(top.color_at(0, start), COLORS[0]);
        assert_eq!(right.color_at(0, start), COLORS[1]);
        assert_eq!(bottom.color_at(bottom.length, start), COLORS[2]);
        assert_eq!(left.color_at(left.length, start), COLORS[3]);
        assert_eq!(top.color_at(200, start), [243, 180, 168]);
        assert_eq!(right.color_at(0, phase_at(CYCLE / 4)), COLORS[0]);
        let offset = Duration::from_millis(7351);
        for position in [0, 83, 210, top.length] {
            assert_eq!(
                top.color_at(position, phase_at(offset)),
                top.color_at(position, phase_at(CYCLE * 3 + offset))
            );
        }
    }

    #[test]
    fn shared_corner_caps_match_across_edges_and_inset_feather_bands() {
        for phase in [0.0, 0.09, 0.37, 0.99] {
            for (inset, thickness) in [(0, 4), (4, 3), (25, 3)] {
                let [top, right, bottom, left] = strips(1920, 1080, inset, thickness);
                assert_eq!(top.color_at(thickness, phase), left.color_at(0, phase));
                assert_eq!(
                    top.color_at(top.length - thickness, phase),
                    right.color_at(0, phase)
                );
                assert_eq!(
                    bottom.color_at(thickness, phase),
                    left.color_at(left.length, phase)
                );
                assert_eq!(
                    bottom.color_at(bottom.length - thickness, phase),
                    right.color_at(right.length, phase)
                );
            }
            let [outer, ..] = strips(1920, 1080, 4, 3);
            let [inner, ..] = strips(1920, 1080, 25, 3);
            assert_eq!(outer.color_at(416, phase), inner.color_at(395, phase));
        }
    }

    #[test]
    fn gradient_knots_cover_full_strips_even_when_the_perimeter_collapses() {
        for (width, height) in [(1920, 1080), (51, 53)] {
            for strip in strips(width, height, 0, 4) {
                for phase in [0.0, 0.14, 0.5, 0.99] {
                    let knots = strip.knots(phase);
                    assert_eq!(knots[0], 0);
                    assert_eq!(knots[KNOT_COUNT - 1], strip.length);
                    assert!(knots.windows(2).all(|pair| pair[0] <= pair[1]));
                }
            }
        }
    }
}
