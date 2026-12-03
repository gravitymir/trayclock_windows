//! Иконка для трея рисуется в коде: синий круг с белыми стрелками (10:10).

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn cover(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// Расстояние от точки p до отрезка a–b.
fn seg_dist(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let (apx, apy) = (p.0 - a.0, p.1 - a.1);
    let t = ((apx * abx + apy * aby) / (abx * abx + aby * aby)).clamp(0.0, 1.0);
    let (dx, dy) = (apx - abx * t, apy - aby * t);
    (dx * dx + dy * dy).sqrt()
}

pub unsafe fn make_clock_icon() -> HICON {
    let n = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()).max(16);
    let nf = n as f32;
    let c = (nf / 2.0, nf / 2.0);
    let r = nf / 2.0 - 0.5;
    let hand = |deg: f32, len: f32| {
        let a = deg.to_radians();
        (c.0 + a.sin() * r * len, c.1 - a.cos() * r * len)
    };
    let hands = [(hand(-60.0, 0.48), nf * 0.12), (hand(60.0, 0.68), nf * 0.10)];
    let (br, bg, bb) = (0x3Bu8 as f32, 0x82u8 as f32, 0xF6u8 as f32);

    let mut px = vec![0u32; (n * n) as usize];
    for y in 0..n {
        for x in 0..n {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let d = ((p.0 - c.0).powi(2) + (p.1 - c.1).powi(2)).sqrt();
            let disc = cover(r - d + 0.5);
            if disc <= 0.0 {
                continue;
            }
            let mut white = hands
                .iter()
                .map(|&(tip, w)| cover(w / 2.0 - seg_dist(p, c, tip) + 0.5))
                .fold(0.0f32, f32::max);
            white = white.max(cover(nf * 0.09 - d + 0.5)); // точка в центре
            let mix = |base: f32| (base + (255.0 - base) * white).round() as u32;
            let a = (disc * 255.0).round() as u32;
            px[(y * n + x) as usize] = a << 24 | mix(br) << 16 | mix(bg) << 8 | mix(bb);
        }
    }

    let mut bmi: BITMAPINFO = zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = n;
    bmi.bmiHeader.biHeight = -n; // сверху вниз
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let mut bits = null_mut();
    let color = CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if color.is_null() || bits.is_null() {
        return LoadIconW(null_mut(), IDI_APPLICATION);
    }
    std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());

    let mask_bytes = vec![0u8; (((n + 15) / 16) * 2 * n) as usize];
    let mask = CreateBitmap(n, n, 1, 1, mask_bytes.as_ptr() as _);

    let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&info);
    DeleteObject(color);
    DeleteObject(mask);
    if icon.is_null() {
        LoadIconW(null_mut(), IDI_APPLICATION)
    } else {
        icon
    }
}
