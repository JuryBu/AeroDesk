use super::super::{band_thickness, core_width, palette_at_dpi, StripDib};
use super::{phase_at, FlowStrip, Screen, Side, CYCLE};
use std::time::Duration;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, GdiFlush, SelectObject, SetViewportOrgEx, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};

fn render(screen: Screen, dpi: u32, elapsed: Duration) -> Vec<u8> {
    let (width, height) = (screen.width, screen.height);
    let dc = unsafe { CreateCompatibleDC(None) };
    assert!(!dc.is_invalid());
    let mut dib = StripDib {
        dc,
        bitmap: Default::default(),
        previous: Default::default(),
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pointer = std::ptr::null_mut();
    let length = (width * height * 4) as usize;
    dib.bitmap =
        unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pointer, None, 0) }
            .unwrap();
    assert!(!pointer.is_null());
    unsafe { std::ptr::write_bytes(pointer.cast::<u8>(), 0, length) };
    dib.previous = unsafe { SelectObject(dc, HGDIOBJ(dib.bitmap.0)) };
    assert!(!dib.previous.is_invalid());
    let palette = palette_at_dpi(dpi).unwrap();
    let depth = palette.len() as i32;
    let mut inset = 0;
    let mut alphas = Vec::new();
    while inset < depth - 1 {
        let inner = Screen {
            left: inset,
            top: inset,
            width: width - inset * 2,
            height: height - inset * 2,
        };
        let size = band_thickness(depth, core_width(dpi) as i32, inset);
        let opacity = (palette[(inset + (size - 1) / 2) as usize] >> 24) as u8;
        for (side, strip) in [Side::Top, Side::Bottom, Side::Left, Side::Right]
            .into_iter()
            .zip(inner.strips(size))
        {
            let point = inner.origin(strip);
            assert!(unsafe { SetViewportOrgEx(dc, point.x, point.y, None) }.as_bool());
            assert!(FlowStrip::new(screen, side, strip, inset, depth).draw(dc, phase_at(elapsed)));
        }
        alphas.resize((inset + size) as usize, opacity);
        inset += size;
    }
    assert!(unsafe { GdiFlush() }.as_bool());
    let mut pixels = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), length) }.to_vec();
    for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        let col = index as i32 % width;
        let row = index as i32 / width;
        let distance = col.min(width - col - 1).min(row).min(height - row - 1) as usize;
        pixel[3] = alphas.get(distance).copied().unwrap_or(0);
    }
    pixels
}

#[test]
fn native_gradient_moves_on_each_edge_without_painting_the_desktop_center() {
    let screen = Screen {
        left: 0,
        top: 0,
        width: 800,
        height: 500,
    };
    let initial = render(screen, 144, Duration::ZERO);
    let later = render(screen, 144, CYCLE / 4);
    assert_eq!(initial, render(screen, 144, CYCLE));
    let sample = |col: usize, row: usize| (row * screen.width as usize + col) * 4;
    for (col, row) in [(400, 1), (400, 498), (1, 250), (798, 250)] {
        let index = sample(col, row);
        assert_ne!(&initial[index..index + 3], &later[index..index + 3]);
        assert!(initial[index + 3] > initial[sample(400, 32) + 3]);
    }
    assert_eq!(&initial[sample(400, 250)..sample(400, 250) + 4], &[0; 4]);
    if let Some(folder) = std::env::var_os("AERODESK_FLOW_PROOFS") {
        use std::io::Write;
        for (name, pixels) in [("flow-start", initial), ("flow-6s", later)] {
            let bytes = crate::capture::test_png(
                screen.width as u32,
                screen.height as u32,
                &pixels,
                screen.width as usize * 4,
            )
            .unwrap();
            let destination = std::path::Path::new(&folder).join(format!("{name}.png"));
            std::fs::File::create_new(destination)
                .unwrap()
                .write_all(&bytes)
                .unwrap();
        }
    }
}
