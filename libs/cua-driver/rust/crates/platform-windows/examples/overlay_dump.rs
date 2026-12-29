// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Capture the daemon's overlay window content directly via PrintWindow.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::*;

    use serde_json::json;
    use std::time::Duration;
    let mut client = support::Client::connect(2);
    client.exchange(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    for (id, name, arguments) in [
        (
            2,
            "set_agent_cursor",
            json!({"session":"overlay","enabled":true}),
        ),
        (3, "hover", json!({"session":"overlay","x":700.0,"y":500.0})),
    ] {
        client.exchange(&json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}
        }));
    }
    std::thread::sleep(Duration::from_millis(1500));

    // Find overlay HWND (class name matches what overlay.rs registers).
    let class_name: Vec<u16> = OsStr::new("Cua.AgentCursorOverlay\0")
        .encode_wide()
        .collect();
    let hwnd = unsafe {
        FindWindowW(
            windows::core::PCWSTR(class_name.as_ptr()),
            windows::core::PCWSTR::null(),
        )
    };
    let hwnd = match hwnd {
        Ok(h) => h,
        Err(_) => {
            eprintln!("no overlay window");
            std::process::exit(1);
        }
    };
    println!("overlay HWND: 0x{:X}", hwnd.0 as isize);

    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    println!("rect: {},{} {}x{}", rect.left, rect.top, w, h);

    // PrintWindow capture.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(mem_dc, bitmap.into());
        // PW_RENDERFULLCONTENT = 0x2 — needed for layered windows
        let ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(0x2));
        println!("PrintWindow returned: {}", ok.as_bool());

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let got = GetDIBits(
            mem_dc,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        println!("GetDIBits scanlines: {}", got);

        // Find non-zero pixels.
        let mut nonzero = 0u64;
        let mut sum_x = 0i64;
        let mut sum_y = 0i64;
        let mut max_a = 0u8;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                let b = pixels[i];
                let g = pixels[i + 1];
                let r = pixels[i + 2];
                let a = pixels[i + 3];
                max_a = max_a.max(a);
                if r as u32 + g as u32 + b as u32 > 30 {
                    nonzero += 1;
                    sum_x += x as i64;
                    sum_y += y as i64;
                }
            }
        }
        println!(
            "non-zero RGB pixels in overlay surface: {} max_alpha={}",
            nonzero, max_a
        );
        if nonzero > 0 {
            println!(
                "centroid: ({}, {})",
                sum_x / nonzero as i64,
                sum_y / nonzero as i64
            );
        }

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {}
