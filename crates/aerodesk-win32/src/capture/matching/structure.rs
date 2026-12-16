use super::{PATCH_RADIUS, PIXEL_BYTES};

const CORE_RADIUS: usize = 10;
const PATCH_EDGE: usize = PATCH_RADIUS as usize * 2 + 1;
const MIN_CORE_RADIUS: usize = 4;
const MIN_GREY_CORRELATION_SQUARED: f64 = 0.98;
const MAX_UNANCHORED_TINT: u8 = 18;
const MAX_ANCHORED_TINT: u8 = 40;
const CORE_RESIDUAL: f64 = 1.75;
const OUTER_RESIDUAL: f64 = 2.5;
const PIXELS_PER_PARTICLE: usize = 200;
const MAX_PARTICLES: usize = 12;
const PARTICLE_SEPARATION: usize = 4;

#[derive(Clone, Copy)]
struct Core {
    radius: usize,
    area: f64,
    axis_variation: f64,
}

impl Core {
    fn new(radius: usize) -> Self {
        let area = ((2 * radius + 1) as f64).powi(2);
        Self {
            radius,
            area,
            axis_variation: area * (radius * (radius + 1)) as f64 / 3.0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Moments {
    sum: f64,
    col: f64,
    row: f64,
    square: f64,
}

impl Moments {
    fn push(&mut self, sample: f64, col: f64, row: f64) {
        self.sum += sample;
        self.col += sample * col;
        self.row += sample * row;
        self.square += sample * sample;
    }

    fn plane_product(self, other: Self, core: Core) -> f64 {
        self.sum * other.sum / core.area
            + (self.col * other.col + self.row * other.row) / core.axis_variation
    }
}

#[derive(Clone, Copy, Default)]
struct Pair {
    original: Moments,
    current: Moments,
    product: f64,
}

impl Pair {
    fn push(&mut self, original: f64, current: f64, col: f64, row: f64) {
        self.original.push(original, col, row);
        self.current.push(current, col, row);
        self.product += original * current;
    }

    fn without_plane(self, core: Core) -> [f64; 3] {
        [
            (self.original.square - self.original.plane_product(self.original, core)).max(0.0),
            (self.current.square - self.current.plane_product(self.current, core)).max(0.0),
            self.product - self.original.plane_product(self.current, core),
        ]
    }
}

struct Lighting {
    response: f64,
    offset: f64,
    col: f64,
    row: f64,
}

impl Lighting {
    fn fit(pair: Pair, core: Core) -> Option<Self> {
        let [original_energy, _, covariance] = pair.without_plane(core);
        let response = if original_energy >= core.area * 4.0 {
            covariance / original_energy
        } else {
            0.0
        };
        let col = (pair.current.col - response * pair.original.col) / core.axis_variation;
        let row = (pair.current.row - response * pair.original.row) / core.axis_variation;
        (response.abs() <= 0.42 && col.abs() + row.abs() <= 0.35).then_some(Self {
            response,
            offset: (pair.current.sum - response * pair.original.sum) / core.area,
            col,
            row,
        })
    }

    fn shift(&self, grey: i32, col: f64, row: f64) -> f64 {
        self.response * f64::from(grey) + self.offset + self.col * col + self.row * row
    }
}

fn pixel(pixels: &[u8], index: usize) -> [u8; 3] {
    let offset = index * PIXEL_BYTES;
    [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
}

fn grey([blue, green, red]: [u8; 3]) -> i32 {
    (29 * i32::from(blue) + 150 * i32::from(green) + 77 * i32::from(red) + 128) >> 8
}

fn color_delta(original: [u8; 3], current: [u8; 3]) -> u8 {
    original[0]
        .abs_diff(current[0])
        .max(original[1].abs_diff(current[1]))
        .max(original[2].abs_diff(current[2]))
}

fn gradient(pixels: &[u8], index: usize, stride: usize, center: i32) -> [i32; 2] {
    [
        grey(pixel(pixels, index + 1)) - center,
        grey(pixel(pixels, index + stride)) - center,
    ]
}

fn same_direction([old_col, old_row]: [i32; 2], [new_col, new_row]: [i32; 2]) -> bool {
    let strongest = [old_col, old_row, new_col, new_row]
        .into_iter()
        .map(i32::abs)
        .max()
        .unwrap_or(0);
    if strongest < 6 {
        return true;
    }
    let dot = old_col * new_col + old_row * new_row;
    let cross = old_col * new_row - old_row * new_col;
    dot > 0 && cross.abs() * 2 <= dot + 8
}

fn resembles_flat_shift(
    original: &[u8],
    current: &[u8],
    width: usize,
    [center_col, center_row]: [usize; 2],
    radius: usize,
) -> bool {
    let center = center_row * width + center_col;
    if color_delta(pixel(original, center), pixel(current, center)) < 2 {
        return false;
    }
    let index = |col: i32, row: i32| {
        (center_row as i32 + row) as usize * width + (center_col as i32 + col) as usize
    };
    for shift_row in -4i32..=4 {
        for shift_col in -4i32..=4 {
            if shift_col.abs().max(shift_row.abs()) != 4 {
                continue;
            }
            let reach = (radius as i32 - 4).min(5);
            if [
                [0, 0],
                [-reach, -reach],
                [-reach, reach],
                [reach, -reach],
                [reach, reach],
            ]
            .into_iter()
            .all(|[col, row]| {
                color_delta(
                    pixel(original, index(col + shift_col, row + shift_row)),
                    pixel(current, index(col, row)),
                ) <= 1
            }) {
                return true;
            }
        }
    }
    false
}

fn core_lighting(
    original: &[u8],
    current: &[u8],
    width: usize,
    [center_col, center_row]: [usize; 2],
    core: Core,
) -> Option<([Lighting; 3], bool)> {
    let mut samples = [Pair::default(); 4];
    let mut rim = [0u16; 256];
    let mut darkest = 255i32;
    let mut lightest = 0i32;
    let mut anchors = 0;
    let first_col = center_col - core.radius;
    let first_row = center_row - core.radius;
    let last_col = center_col + core.radius;
    let last_row = center_row + core.radius;
    for row in first_row..=last_row {
        let row_offset = row as f64 - center_row as f64;
        for col in first_col..=last_col {
            let col_offset = col as f64 - center_col as f64;
            let index = row * width + col;
            let saved = pixel(original, index);
            let live = pixel(current, index);
            let delta = color_delta(saved, live);
            if delta > MAX_ANCHORED_TINT {
                return None;
            }
            let saved_grey = grey(saved);
            let live_grey = grey(live);
            darkest = darkest.min(saved_grey);
            lightest = lightest.max(saved_grey);
            if row == first_row || row == last_row || col == first_col || col == last_col {
                rim[saved_grey as usize] += 1;
            }
            samples[3].push(saved_grey.into(), live_grey.into(), col_offset, row_offset);
            for (channel, pair) in samples[..3].iter_mut().enumerate() {
                let shift = i32::from(live[channel]) - i32::from(saved[channel]);
                pair.push(saved_grey.into(), shift.into(), col_offset, row_offset);
            }
            if col < last_col && row < last_row {
                let old_gradient = gradient(original, index, width, saved_grey);
                let new_gradient = gradient(current, index, width, live_grey);
                if !same_direction(old_gradient, new_gradient) {
                    return None;
                }
                if delta <= 1
                    && old_gradient
                        .into_iter()
                        .any(|component| component.abs() >= 12)
                {
                    anchors += 1;
                }
            }
        }
    }
    let [blue, green, red, grey_pair] = samples;
    let [old_energy, new_energy, covariance] = grey_pair.without_plane(core);
    let textured = old_energy.max(new_energy) >= core.area * 4.0;
    if textured {
        if covariance <= 0.0
            || covariance * covariance < MIN_GREY_CORRELATION_SQUARED * old_energy * new_energy
        {
            return None;
        }
    } else if resembles_flat_shift(
        original,
        current,
        width,
        [center_col, center_row],
        core.radius,
    ) {
        return None;
    }
    let bands = [
        Lighting::fit(blue, core)?,
        Lighting::fit(green, core)?,
        Lighting::fit(red, core)?,
    ];
    if !textured {
        return Some((bands, false));
    }
    let mut seen = 0u16;
    let backdrop = rim.iter().position(|&count| {
        seen += count;
        usize::from(seen) > 4 * core.radius
    })? as i32;
    let ink = if backdrop - darkest >= lightest - backdrop {
        darkest
    } else {
        lightest
    };
    let max_shift = |grey| {
        bands
            .iter()
            .map(|band| band.shift(grey, 0.0, 0.0).abs())
            .fold(0.0, f64::max)
    };
    let ink_shift = max_shift(ink);
    if ink_shift > 2.0 && ink_shift > max_shift(backdrop) + 1.5 {
        return None;
    }
    Some((bands, anchors >= 4 && ink_shift <= 2.5))
}

pub(super) fn matches(
    original: &[u8],
    current: &[u8],
    [width, height]: [usize; 2],
    [center_col, center_row]: [usize; 2],
) -> bool {
    if width > PATCH_EDGE || height > PATCH_EDGE || center_col >= width || center_row >= height {
        return false;
    }
    let pixels = width * height;
    if original.len() != pixels * PIXEL_BYTES || current.len() != original.len() {
        return false;
    }
    if original == current {
        return true;
    }
    let radius = CORE_RADIUS
        .min(center_col)
        .min(center_row)
        .min(width - 1 - center_col)
        .min(height - 1 - center_row);
    if radius < MIN_CORE_RADIUS {
        return false;
    }
    let Some((bands, anchored)) = core_lighting(
        original,
        current,
        width,
        [center_col, center_row],
        Core::new(radius),
    ) else {
        return false;
    };
    let tint_limit = if anchored {
        MAX_ANCHORED_TINT
    } else {
        MAX_UNANCHORED_TINT
    };
    let limit = (pixels / PIXELS_PER_PARTICLE).min(MAX_PARTICLES);
    let mut particles = [[0usize; 2]; MAX_PARTICLES];
    let mut count = 0;
    let mut previous_span: Option<(usize, [usize; 2])> = None;
    for row in 0..height {
        let row_offset = row as f64 - center_row as f64;
        let mut first_tinted = width;
        let mut last_tinted = 0;
        let mut past_tint = false;
        for col in 0..width {
            let in_core = col.abs_diff(center_col).max(row.abs_diff(center_row)) <= radius;
            let budget = if in_core {
                CORE_RESIDUAL
            } else {
                OUTER_RESIDUAL
            };
            let index = row * width + col;
            let saved = pixel(original, index);
            let live = pixel(current, index);
            let delta = color_delta(saved, live);
            let saved_grey = grey(saved);
            let col_offset = col as f64 - center_col as f64;
            let fits = delta <= tint_limit
                && bands.iter().enumerate().all(|(channel, band)| {
                    let shift = i32::from(live[channel]) - i32::from(saved[channel]);
                    let expected = band.shift(saved_grey, col_offset, row_offset);
                    (expected - f64::from(shift)).abs() <= budget
                });
            if fits {
                if anchored && delta > 1 {
                    if past_tint {
                        return false;
                    }
                    first_tinted = first_tinted.min(col);
                    last_tinted = col;
                }
                continue;
            }
            if anchored && !in_core && delta <= 1 {
                past_tint |= first_tinted != width;
                continue;
            }
            if in_core || count == limit {
                return false;
            }
            for &[other_col, other_row] in &particles[..count] {
                let distance = col.abs_diff(other_col).max(row.abs_diff(other_row));
                if distance <= PARTICLE_SEPARATION {
                    let other = other_row * width + other_col;
                    if distance > 1
                        || delta > 8
                        || color_delta(pixel(original, other), pixel(current, other)) > 8
                    {
                        return false;
                    }
                }
            }
            particles[count] = [col, row];
            count += 1;
        }
        if first_tinted != width {
            if previous_span.is_some_and(|(prior_row, [prior_first, prior_last])| {
                row != prior_row + 1 || first_tinted > prior_last || last_tinted < prior_first
            }) {
                return false;
            }
            previous_span = Some((row, [first_tinted, last_tinted]));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENTER: [usize; 2] = [PATCH_EDGE / 2; 2];
    const BACKDROP: [u8; 3] = [219, 230, 237];
    const INK: [u8; 3] = [31, 38, 45];

    fn render(mut draw: impl FnMut(usize, usize) -> [u8; 3]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(PATCH_EDGE * PATCH_EDGE * PIXEL_BYTES);
        for row in 0..PATCH_EDGE {
            for col in 0..PATCH_EDGE {
                let [blue, green, red] = draw(col, row);
                pixels.extend_from_slice(&[blue, green, red, 255]);
            }
        }
        pixels
    }

    fn blend(background: [u8; 3], foreground: [u8; 3], opacity: u8) -> [u8; 3] {
        let coverage = u32::from(opacity);
        std::array::from_fn(|channel| {
            ((u32::from(background[channel]) * (255 - coverage)
                + u32::from(foreground[channel]) * coverage
                + 127)
                / 255) as u8
        })
    }

    fn coverage(col: usize, row: usize) -> u8 {
        if !(16..=32).contains(&row) {
            return 0;
        }
        if matches!(col, 20 | 27) || (row == 24 && (20..=27).contains(&col)) {
            255
        } else if matches!(col, 19 | 21 | 26 | 28)
            || (matches!(row, 23 | 25) && (21..=26).contains(&col))
        {
            72
        } else {
            0
        }
    }

    fn hovered_plate(col: usize, row: usize, gradient: bool) -> [u8; 3] {
        let paint = blend(BACKDROP, [100, 125, 160], 64);
        let change = if gradient {
            (col as i32 - CENTER[0] as i32) / 7 + (row as i32 - CENTER[1] as i32) / 9
        } else {
            0
        };
        paint.map(|tone| (i32::from(tone) + change) as u8)
    }

    fn hovering(col: usize, row: usize, gradient: bool) -> [u8; 3] {
        let background = if (4..45).contains(&col) && (6..43).contains(&row) {
            hovered_plate(col, row, gradient)
        } else {
            BACKDROP
        };
        blend(background, INK, coverage(col, row))
    }

    fn compare(original: &[u8], current: &[u8]) -> bool {
        matches(original, current, [PATCH_EDGE; 2], CENTER)
    }

    #[test]
    fn accepts_a_local_translucent_fill_gradient_antialiasing_and_sparse_particles() {
        let original = render(|col, row| blend(BACKDROP, INK, coverage(col, row)));
        for gradient in [false, true] {
            let mut live = render(|col, row| hovering(col, row, gradient));
            let antialiased_edge = (21 * PATCH_EDGE + 19) * PIXEL_BYTES;
            live[antialiased_edge] += 1;
            for [col, row] in [[2, 7], [46, 41]] {
                let index = (row * PATCH_EDGE + col) * PIXEL_BYTES;
                live[index..index + 3].copy_from_slice(&[250, 82, 76]);
            }
            assert!(compare(&original, &live), "gradient={gradient}");
        }
    }

    #[test]
    fn narrow_overlay_keeps_a_verified_core_and_tolerates_a_small_peripheral_sparkle() {
        for height in [9, 16, 32, 48] {
            let size = [PATCH_EDGE, height];
            let original = vec![120; PATCH_EDGE * height * PIXEL_BYTES];
            let mut uniform = vec![129; original.len()];
            let center = [24, 4];
            assert!(matches(&original, &uniform, size, center));
            assert!(!matches(&original, &uniform, size, [24, 3]));
            uniform[(4 * PATCH_EDGE + 24) * PIXEL_BYTES] += 10;
            assert!(!matches(&original, &uniform, size, center));
        }
        let flat = render(|_, _| [120; 3]);
        let mut current = flat.clone();
        for row in 2..4 {
            for col in 2..4 {
                current[(row * PATCH_EDGE + col) * PIXEL_BYTES] += 6;
            }
        }
        assert!(compare(&flat, &current));
        current[(2 * PATCH_EDGE + 4) * PIXEL_BYTES] += 6;
        assert!(!compare(&flat, &current));
    }

    #[test]
    fn rejects_small_ink_changes_even_with_an_otherwise_valid_hover() {
        let original = render(|col, row| blend(BACKDROP, INK, coverage(col, row)));
        let mut live = render(|col, row| hovering(col, row, false));
        let stroke = (22 * PATCH_EDGE + 20) * PIXEL_BYTES;
        live[stroke] += 6;
        live[stroke + 2] -= 2;
        assert!(!compare(&original, &live));

        let recolored =
            render(|col, row| blend(BACKDROP, INK.map(|tone| tone + 4), coverage(col, row)));
        assert!(!compare(&original, &recolored));
    }

    #[test]
    fn rejects_four_pixel_movement_even_below_the_tint_limit() {
        let faint_ink = BACKDROP.map(|tone| tone - 12);
        let original = render(|col, row| blend(BACKDROP, faint_ink, coverage(col, row)));
        let shifted =
            render(|col, row| blend(BACKDROP, faint_ink, coverage(col.saturating_sub(4), row)));
        assert!(!compare(&original, &shifted));
    }

    #[test]
    fn a_disconnected_tinted_region_is_not_a_button_hover() {
        let original = render(|col, row| blend(BACKDROP, INK, coverage(col, row)));
        let live = render(|col, row| {
            let tinted = ((14..35).contains(&col) && (14..35).contains(&row))
                || ((39..46).contains(&col) && (37..44).contains(&row));
            let background = if tinted {
                hovered_plate(col, row, false)
            } else {
                BACKDROP
            };
            blend(background, INK, coverage(col, row))
        });
        assert!(!compare(&original, &live));
    }

    #[test]
    fn flat_background_uses_residuals_not_a_permissive_correlation_default() {
        let flat = render(|_, _| [120; 3]);
        let soft_fill = render(|col, _| [(130 + (col as i32 - 24) / 8) as u8; 3]);
        assert!(compare(&flat, &soft_fill));

        let popup = render(|col, row| {
            if (21..36).contains(&col) && (17..32).contains(&row) {
                [110; 3]
            } else {
                [120; 3]
            }
        });
        assert!(!compare(&flat, &popup));

        let ramp = render(|col, _| [100 + col as u8; 3]);
        let moved_ramp = render(|col, _| [104 + col as u8; 3]);
        assert!(!compare(&ramp, &moved_ramp));
    }
}
