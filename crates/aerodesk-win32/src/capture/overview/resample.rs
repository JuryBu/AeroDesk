use super::super::{MAX_EDGE, MAX_PIXELS};
use super::{BGR_BYTES, PIXEL_BYTES};

const _: () = assert!(MAX_PIXELS * 255 + MAX_PIXELS / 2 <= u32::MAX as u64);

#[derive(Clone, Copy)]
struct SampleSpan {
    first: usize,
    last: usize,
    first_weight: u32,
    last_weight: u32,
}

impl SampleSpan {
    fn for_pixel(index: usize, source_extent: usize, target_extent: usize) -> Self {
        let start = index * source_extent;
        let end = start + source_extent;
        let first = start / target_extent;
        let last = (end - 1) / target_extent;
        Self {
            first,
            last,
            first_weight: (end.min((first + 1) * target_extent) - start) as u32,
            last_weight: (end - last * target_extent) as u32,
        }
    }
}

pub(super) fn downsample_bgr(
    pixels: &[u8],
    original: [u32; 2],
    target: [u32; 2],
) -> Result<Vec<u8>, String> {
    let area = u64::from(original[0]) * u64::from(original[1]);
    if target.contains(&0)
        || target[0] > original[0]
        || target[1] > original[1]
        || original.into_iter().any(|extent| extent > MAX_EDGE as u32)
        || area > MAX_PIXELS
    {
        return Err("概览缩放尺寸无效".into());
    }
    let pixels = pixels
        .get(..area as usize * PIXEL_BYTES)
        .ok_or("原帧像素不足，不能生成概览")?
        .as_chunks::<PIXEL_BYTES>()
        .0;
    let [source_width, source_height] = original.map(|extent| extent as usize);
    let [target_width, target_height] = target.map(|extent| extent as usize);
    let mut reduced = reserve(target_width * target_height * BGR_BYTES)?;
    reduced.resize(target_width * target_height * BGR_BYTES, 0);
    let output = reduced.as_chunks_mut::<BGR_BYTES>().0;
    match source_width / target_width {
        2 if [source_width, source_height] == [target_width * 2, target_height * 2] => {
            average_blocks::<2>(pixels, source_width, output);
        }
        3 if [source_width, source_height] == [target_width * 3, target_height * 3] => {
            average_blocks::<3>(pixels, source_width, output);
        }
        4 if [source_width, source_height] == [target_width * 4, target_height * 4] => {
            average_blocks::<4>(pixels, source_width, output);
        }
        _ => average_spans(
            pixels,
            [source_width, source_height],
            [target_width, target_height],
            area as u32,
            output,
        )?,
    }
    Ok(reduced)
}

fn reserve<T>(length: usize) -> Result<Vec<T>, String> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|_| "不能为概览分配像素缓冲")?;
    Ok(buffer)
}

fn average_blocks<const SIDE: usize>(
    pixels: &[[u8; PIXEL_BYTES]],
    source_width: usize,
    output: &mut [[u8; BGR_BYTES]],
) {
    let area = (SIDE * SIDE) as u16;
    for (rows, output_row) in pixels
        .chunks_exact(source_width * SIDE)
        .zip(output.chunks_exact_mut(source_width / SIDE))
    {
        let mut rows = rows.chunks_exact(source_width);
        let blocks: [_; SIDE] =
            std::array::from_fn(|_| rows.next().unwrap().as_chunks::<SIDE>().0);
        for (column, output_pixel) in output_row.iter_mut().enumerate() {
            let mut sum = [0u16; BGR_BYTES];
            for row in &blocks {
                for &[blue, green, red, _] in &row[column] {
                    sum[0] += u16::from(blue);
                    sum[1] += u16::from(green);
                    sum[2] += u16::from(red);
                }
            }
            *output_pixel = sum.map(|channel| ((channel + area / 2) / area) as u8);
        }
    }
}

fn average_spans(
    pixels: &[[u8; PIXEL_BYTES]],
    [source_width, source_height]: [usize; 2],
    [target_width, target_height]: [usize; 2],
    area: u32,
    output: &mut [[u8; BGR_BYTES]],
) -> Result<(), String> {
    let mut columns = reserve(target_width)?;
    columns.extend(
        (0..target_width).map(|column| SampleSpan::for_pixel(column, source_width, target_width)),
    );
    let mut vertical_sums = reserve(source_width)?;
    vertical_sums.resize(source_width, [0u32; BGR_BYTES]);
    let reciprocal = (1u64 << u32::BITS) / u64::from(area);
    for (row, output_row) in output.chunks_exact_mut(target_width).enumerate() {
        let span = SampleSpan::for_pixel(row, source_height, target_height);
        sum_vertical_rows(pixels, span, target_height as u32, &mut vertical_sums);
        for (output_pixel, span) in output_row.iter_mut().zip(columns.iter().copied()) {
            let channels = sum_horizontal_columns(&vertical_sums, span, target_width as u32);
            *output_pixel = channels.map(|channel| round_area(channel, area, reciprocal));
        }
    }
    Ok(())
}

fn sum_vertical_rows(
    pixels: &[[u8; PIXEL_BYTES]],
    span: SampleSpan,
    inner_weight: u32,
    sums: &mut [[u32; BGR_BYTES]],
) {
    let width = sums.len();
    let first = &pixels[span.first * width..(span.first + 1) * width];
    if span.first == span.last {
        for (sum, &[blue, green, red, _]) in sums.iter_mut().zip(first) {
            *sum = [blue, green, red].map(|channel| u32::from(channel) * span.first_weight);
        }
        return;
    }

    let last = &pixels[span.last * width..(span.last + 1) * width];
    for (sum, (&[first_blue, first_green, first_red, _], &[last_blue, last_green, last_red, _])) in
        sums.iter_mut().zip(first.iter().zip(last))
    {
        *sum = [
            u32::from(first_blue) * span.first_weight + u32::from(last_blue) * span.last_weight,
            u32::from(first_green) * span.first_weight + u32::from(last_green) * span.last_weight,
            u32::from(first_red) * span.first_weight + u32::from(last_red) * span.last_weight,
        ];
    }
    let middle = &pixels[(span.first + 1) * width..span.last * width];
    for row in middle.chunks_exact(width) {
        for (sum, &[blue, green, red, _]) in sums.iter_mut().zip(row) {
            sum[0] += u32::from(blue) * inner_weight;
            sum[1] += u32::from(green) * inner_weight;
            sum[2] += u32::from(red) * inner_weight;
        }
    }
}

#[inline]
fn sum_horizontal_columns(
    row: &[[u32; BGR_BYTES]],
    span: SampleSpan,
    inner_weight: u32,
) -> [u32; BGR_BYTES] {
    let first = row[span.first];
    if span.first == span.last {
        return first.map(|channel| channel * span.first_weight);
    }
    let last = row[span.last];
    let mut middle = [0u32; BGR_BYTES];
    for &[blue, green, red] in &row[span.first + 1..span.last] {
        middle[0] += blue;
        middle[1] += green;
        middle[2] += red;
    }
    std::array::from_fn(|channel| {
        first[channel] * span.first_weight
            + middle[channel] * inner_weight
            + last[channel] * span.last_weight
    })
}

#[inline]
fn round_area(sum: u32, area: u32, reciprocal: u64) -> u8 {
    let rounded = sum + area / 2;
    let quotient = ((u64::from(rounded) * reciprocal) >> u32::BITS) as u32;
    (quotient + u32::from(rounded - quotient * area >= area)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_area(pixels: &[u8], original: [u32; 2], target: [u32; 2]) -> Vec<u8> {
        let [source_width, source_height] = original.map(|extent| extent as usize);
        let [target_width, target_height] = target.map(|extent| extent as usize);
        let overlap = |source: usize, target: usize, source_extent: usize, target_extent: usize| {
            ((source + 1) * target_extent)
                .min((target + 1) * source_extent)
                .saturating_sub((source * target_extent).max(target * source_extent))
                as u64
        };
        let area = (source_width * source_height) as u64;
        let mut output = Vec::new();
        for row in 0..target_height {
            for column in 0..target_width {
                let mut sum = [0u64; BGR_BYTES];
                for source_row in 0..source_height {
                    let vertical = overlap(source_row, row, source_height, target_height);
                    if vertical == 0 {
                        continue;
                    }
                    for source_column in 0..source_width {
                        let weight =
                            vertical * overlap(source_column, column, source_width, target_width);
                        let offset = (source_row * source_width + source_column) * PIXEL_BYTES;
                        for channel in 0..BGR_BYTES {
                            sum[channel] += weight * u64::from(pixels[offset + channel]);
                        }
                    }
                }
                output.extend(sum.map(|channel| ((channel + area / 2) / area) as u8));
            }
        }
        output
    }

    #[test]
    fn row_filter_matches_exact_area_for_integer_fractional_and_thin_images() {
        for (original, target) in [
            ([10, 8], [5, 4]),
            ([12, 18], [4, 6]),
            ([20, 12], [5, 3]),
            ([67, 43], [29, 23]),
            ([41, 75], [21, 36]),
            ([1, 513], [1, 43]),
            ([129, 1], [17, 1]),
            ([23, 41], [23, 1]),
            ([13, 11], [1, 1]),
        ] {
            let pixels = (0..original[1])
                .flat_map(|row| {
                    (0..original[0]).flat_map(move |column| {
                        [
                            (column * 17 + row * 91) as u8,
                            (column * 29 + row * 13) as u8,
                            (column * 71 + row * 37) as u8,
                            (column ^ row) as u8,
                        ]
                    })
                })
                .collect::<Vec<_>>();
            assert_eq!(
                downsample_bgr(&pixels, original, target).unwrap(),
                reference_area(&pixels, original, target),
                "{original:?} → {target:?}",
            );
        }
    }

    #[test]
    fn area_rounding_is_exact_through_the_capture_pixel_limit() {
        for area in [1, 2, 3, 5761, MAX_PIXELS as u32 - 1, MAX_PIXELS as u32] {
            let reciprocal = (1u64 << u32::BITS) / u64::from(area);
            for channel in [0, 1, 127, 128, 254] {
                for fraction in [0, (area / 2).saturating_sub(1), area / 2, area - 1] {
                    let sum = channel * area + fraction;
                    assert_eq!(
                        round_area(sum, area, reciprocal),
                        ((sum + area / 2) / area) as u8,
                    );
                }
            }
            assert_eq!(round_area(255 * area, area, reciprocal), 255);
        }
    }

    #[test]
    fn resample_rejects_bad_dimensions_and_a_short_source() {
        assert!(downsample_bgr(&[0; 15], [2, 2], [1, 1]).is_err());
        assert!(downsample_bgr(&[0; 16], [2, 2], [0, 1]).is_err());
        assert!(downsample_bgr(&[0; 16], [2, 2], [3, 1]).is_err());
        assert!(downsample_bgr(&[], [u32::MAX, u32::MAX], [1, 1]).is_err());
    }
}
