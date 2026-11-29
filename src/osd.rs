//! Native Win32 Layered Floating OSD Overlay (Zero-RAM GDI Text + HiDPI + Progress Bar)
//!
//! Uses Windows built-in `Microsoft YaHei UI` GDI anti-aliased text rasterization into a
//! short-lived mask DIB (0 MB resident font cache!) composited onto a crisp SDF rounded pill
//! pushed via `UpdateLayeredWindow`.

use crate::config::OsdCorner;
use crate::state::{AppState, OsdCommand, OsdNotification};
use crossbeam_channel::{bounded, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
    Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
        GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
        ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT,
        DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_BOLD, FW_NORMAL, OUT_DEFAULT_PRECIS,
        TRANSPARENT,
    },
    Win32::System::LibraryLoader::GetModuleHandleW,
    Win32::UI::HiDpi::GetDpiForSystem,
    Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, PeekMessageW, RegisterClassW,
        ShowWindow, SystemParametersInfoW, UpdateLayeredWindow, MSG, PM_REMOVE, SPI_GETWORKAREA,
        SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    },
};

const BASE_OSD_W: f32 = 372.0;
const BASE_OSD_H: f32 = 84.0;

pub fn start_osd_overlay(state: Arc<AppState>) {
    let (tx, rx) = bounded::<OsdCommand>(32);
    state.set_osd_sender(tx);

    #[cfg(windows)]
    {
        thread::Builder::new()
            .name("pclink-osd".into())
            .spawn(move || run_osd_thread(state, rx))
            .expect("spawn osd thread");
    }
}

#[cfg(windows)]
fn get_dpi_scale() -> f32 {
    unsafe {
        let dpi = GetDpiForSystem();
        if dpi == 0 {
            1.0
        } else {
            (dpi as f32 / 96.0).clamp(1.0, 2.5)
        }
    }
}

struct Surface {
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

impl Surface {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            bgra: vec![0u8; w * h * 4],
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || a <= 0.001 {
            return;
        }
        let sa = a.clamp(0.0, 1.0);
        let idx = (y as usize * self.w + x as usize) * 4;
        let db = self.bgra[idx] as f32 / 255.0;
        let dg = self.bgra[idx + 1] as f32 / 255.0;
        let dr = self.bgra[idx + 2] as f32 / 255.0;
        let da = self.bgra[idx + 3] as f32 / 255.0;

        let sr = (r as f32 / 255.0) * sa;
        let sg = (g as f32 / 255.0) * sa;
        let sb = (b as f32 / 255.0) * sa;

        let inv = 1.0 - sa;
        let out_a = sa + da * inv;
        let out_r = sr + dr * inv;
        let out_g = sg + dg * inv;
        let out_b = sb + db * inv;

        self.bgra[idx] = (out_b * 255.0).clamp(0.0, 255.0) as u8;
        self.bgra[idx + 1] = (out_g * 255.0).clamp(0.0, 255.0) as u8;
        self.bgra[idx + 2] = (out_r * 255.0).clamp(0.0, 255.0) as u8;
        self.bgra[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rounded_pill(
        &mut self,
        x0: f32,
        y0: f32,
        w: f32,
        h: f32,
        radius: f32,
        shadow_spread: f32,
        fill: (u8, u8, u8, f32),
        border: (u8, u8, u8, f32),
        border_w: f32,
    ) {
        let cx = x0 + w * 0.5;
        let cy = y0 + h * 0.5;
        let hx = (w * 0.5 - radius).max(0.0);
        let hy = (h * 0.5 - radius).max(0.0);

        let min_x = ((x0 - shadow_spread - 2.0).floor() as i32).max(0);
        let max_x = ((x0 + w + shadow_spread + 2.0).ceil() as i32).min(self.w as i32 - 1);
        let min_y = ((y0 - shadow_spread - 2.0).floor() as i32).max(0);
        let max_y = ((y0 + h + shadow_spread + 2.0).ceil() as i32).min(self.h as i32 - 1);

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let dy = (py as f32 + 0.5 - cy).abs() - hy;
                let dist = (dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)) - radius;

                if shadow_spread > 0.0 && dist > 0.0 && dist < shadow_spread {
                    let shadow_a = ((1.0 - dist / shadow_spread).powi(2)) * 0.34;
                    self.blend_pixel(px, py, 0, 0, 0, shadow_a);
                }

                let fill_cov = (0.5 - dist).clamp(0.0, 1.0);
                if fill_cov > 0.0 {
                    self.blend_pixel(px, py, fill.0, fill.1, fill.2, fill.3 * fill_cov);
                }

                if border_w > 0.0 {
                    let inner_cov = (0.5 - (dist + border_w)).clamp(0.0, 1.0);
                    let ring_cov = (fill_cov - inner_cov).clamp(0.0, 1.0);
                    if ring_cov > 0.0 {
                        self.blend_pixel(px, py, border.0, border.1, border.2, border.3 * ring_cov);
                    }
                }
            }
        }
    }

    fn draw_circle(&mut self, cx: f32, cy: f32, radius: f32, color: (u8, u8, u8, f32)) {
        let min_x = ((cx - radius - 2.0).floor() as i32).max(0);
        let max_x = ((cx + radius + 2.0).ceil() as i32).min(self.w as i32 - 1);
        let min_y = ((cy - radius - 2.0).floor() as i32).max(0);
        let max_y = ((cy + radius + 2.0).ceil() as i32).min(self.h as i32 - 1);

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let dist = (px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy) - radius;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, color.0, color.1, color.2, color.3 * cov);
                }
            }
        }
    }

    /// Rasterizes crisp anti-aliased Chinese/Unicode text via built-in Win32 GDI
    /// (`Microsoft YaHei UI`) onto a short-lived grayscale coverage DIB — 0 MB resident memory!
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    fn draw_gdi_text(
        &mut self,
        text: &str,
        px_height: i32,
        bold: bool,
        rect: RECT,
        center_h: bool,
        color: (u8, u8, u8),
    ) {
        let rw = (rect.right - rect.left).max(1) as usize;
        let rh = (rect.bottom - rect.top).max(1) as usize;
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }

        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: rw as i32,
                    biHeight: -(rh as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return;
            };
            if bits_ptr.is_null() {
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return;
            }
            // Zero-fill black background
            std::ptr::write_bytes(bits_ptr as *mut u8, 0, rw * rh * 4);

            let old_bmp = SelectObject(mem_dc, hbmp);
            let face: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
            let hfont = CreateFontW(
                -px_height,
                0,
                0,
                0,
                if bold { FW_BOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                FF_DONTCARE.0 as u32,
                PCWSTR(face.as_ptr()),
            );
            let old_font = SelectObject(mem_dc, hfont);
            let _ = SetBkMode(mem_dc, TRANSPARENT);
            let _ = SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));

            let mut local_rc = RECT {
                left: 0,
                top: 0,
                right: rw as i32,
                bottom: rh as i32,
            };
            let align = if center_h {
                windows::Win32::Graphics::Gdi::DT_CENTER
            } else {
                DT_LEFT
            };
            let _ = DrawTextW(
                mem_dc,
                &mut wide,
                &mut local_rc,
                align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let mask = std::slice::from_raw_parts(bits_ptr as *const u8, rw * rh * 4);
            for y in 0..rh {
                for x in 0..rw {
                    let g = mask[(y * rw + x) * 4 + 1];
                    if g > 4 {
                        self.blend_pixel(
                            rect.left + x as i32,
                            rect.top + y as i32,
                            color.0,
                            color.1,
                            color.2,
                            g as f32 / 255.0,
                        );
                    }
                }
            }

            SelectObject(mem_dc, old_font);
            let _ = DeleteObject(hfont);
            SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
    }
}

#[cfg(windows)]
fn render_osd_bitmap(note: &OsdNotification, scale: f32) -> (usize, usize, Vec<u8>) {
    let w = (BASE_OSD_W * scale).round() as usize;
    let h = (BASE_OSD_H * scale).round() as usize;
    let mut s = Surface::new(w, h);

    let accent = if note.progress.is_some() {
        (74u8, 136u8, 255u8)
    } else if note.slot == 0 {
        (229u8, 169u8, 60u8)
    } else if note.is_local {
        (74u8, 136u8, 255u8)
    } else {
        (38u8, 194u8, 129u8)
    };

    s.draw_rounded_pill(
        8.0 * scale,
        6.0 * scale,
        (BASE_OSD_W - 16.0) * scale,
        (BASE_OSD_H - 14.0) * scale,
        14.0 * scale,
        8.0 * scale,
        (20, 22, 28, 0.95),
        (56, 62, 76, 0.92),
        1.2 * scale,
    );

    s.draw_circle(
        40.0 * scale,
        39.0 * scale,
        18.0 * scale,
        (accent.0, accent.1, accent.2, 0.16),
    );
    s.draw_circle(
        40.0 * scale,
        39.0 * scale,
        13.5 * scale,
        (accent.0, accent.1, accent.2, 0.95),
    );

    let badge_txt = if note.slot > 0 {
        note.slot.to_string()
    } else {
        "!".to_string()
    };
    s.draw_gdi_text(
        &badge_txt,
        (17.0 * scale).round() as i32,
        true,
        RECT {
            left: (24.0 * scale).round() as i32,
            top: (22.0 * scale).round() as i32,
            right: (56.0 * scale).round() as i32,
            bottom: (56.0 * scale).round() as i32,
        },
        true,
        (250, 251, 253),
    );

    let title = &note.target_name;
    s.draw_gdi_text(
        title,
        (17.0 * scale).round() as i32,
        true,
        RECT {
            left: (68.0 * scale).round() as i32,
            top: (15.0 * scale).round() as i32,
            right: ((BASE_OSD_W - 22.0) * scale).round() as i32,
            bottom: (39.0 * scale).round() as i32,
        },
        false,
        (238, 240, 244),
    );

    s.draw_gdi_text(
        &note.subtitle,
        (12.5 * scale).round() as i32,
        false,
        RECT {
            left: (68.0 * scale).round() as i32,
            top: (39.0 * scale).round() as i32,
            right: ((BASE_OSD_W - 22.0) * scale).round() as i32,
            bottom: (59.0 * scale).round() as i32,
        },
        false,
        (144, 151, 166),
    );

    if let Some(p) = note.progress {
        let p_clamped = p.clamp(0.0, 1.0);
        let bar_x = 68.0 * scale;
        let bar_y = 63.0 * scale;
        let bar_w = (BASE_OSD_W - 92.0) * scale;
        let bar_h = 4.5 * scale;
        let bar_r = bar_h * 0.5;
        s.draw_rounded_pill(
            bar_x,
            bar_y,
            bar_w,
            bar_h,
            bar_r,
            0.0,
            (40, 44, 56, 0.90),
            (0, 0, 0, 0.0),
            0.0,
        );
        let fill_w = (bar_w * p_clamped).max(bar_h);
        s.draw_rounded_pill(
            bar_x,
            bar_y,
            fill_w,
            bar_h,
            bar_r,
            0.0,
            (74, 136, 255, 0.98),
            (0, 0, 0, 0.0),
            0.0,
        );
    }

    (w, h, s.bgra)
}

#[cfg(windows)]
fn compute_osd_position(corner: OsdCorner, w: i32, h: i32, scale: f32) -> POINT {
    unsafe {
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let margin = (24.0 * scale).round() as i32;
        match corner {
            OsdCorner::BottomCenter => POINT {
                x: work.left + (work.right - work.left - w) / 2,
                y: work.bottom - h - margin,
            },
            OsdCorner::BottomRight => POINT {
                x: work.right - w - margin,
                y: work.bottom - h - margin,
            },
            OsdCorner::TopRight => POINT {
                x: work.right - w - margin,
                y: work.top + margin,
            },
            OsdCorner::TopCenter => POINT {
                x: work.left + (work.right - work.left - w) / 2,
                y: work.top + margin,
            },
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn osd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
fn run_osd_thread(state: Arc<AppState>, rx: Receiver<OsdCommand>) {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name: Vec<u16> = "PCLinkOsdOverlayWin\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(osd_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let init_scale = get_dpi_scale();
        let init_w = (BASE_OSD_W * init_scale).round() as i32;
        let init_h = (BASE_OSD_H * init_scale).round() as i32;

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE,
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            init_w,
            init_h,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("CreateWindowExW for OSD failed: {:?}", e);
                return;
            }
        };

        let mut visible = false;
        let mut is_progress_mode = false;
        let mut anim_start = Instant::now();
        let mut current_pixels: Vec<u8> = Vec::new();
        let mut current_w: usize = init_w as usize;
        let mut current_h: usize = init_h as usize;
        let mut current_pos = POINT { x: 100, y: 100 };

        let fade_in_ms = 110.0f32;
        let hold_ms = 1450.0f32;
        let fade_out_ms = 320.0f32;
        let total_ms = fade_in_ms + hold_ms + fade_out_ms;

        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }

            let wait_timeout = if visible {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(500)
            };

            let mut latest_cmd: Option<OsdCommand> = None;
            if let Ok(c) = rx.recv_timeout(wait_timeout) {
                latest_cmd = Some(c);
                while let Ok(newer) = rx.try_recv() {
                    latest_cmd = Some(newer);
                }
            }

            if let Some(cmd) = latest_cmd {
                match cmd {
                    OsdCommand::CancelProgress => {
                        if is_progress_mode {
                            visible = false;
                            is_progress_mode = false;
                            current_pixels.clear();
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                    }
                    OsdCommand::Show(note) => {
                        let scale = get_dpi_scale();
                        let corner = state.config.read().osd_corner;
                        let (rw, rh, pixels) = render_osd_bitmap(&note, scale);
                        current_w = rw;
                        current_h = rh;
                        current_pixels = pixels;
                        current_pos = compute_osd_position(corner, rw as i32, rh as i32, scale);
                        is_progress_mode = note.progress.is_some();
                        anim_start = Instant::now();
                        if !visible {
                            visible = true;
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        }
                        let initial_alpha = if is_progress_mode { 248 } else { 60 };
                        push_layered_surface(
                            hwnd,
                            current_w,
                            current_h,
                            &current_pixels,
                            current_pos,
                            initial_alpha,
                        );
                    }
                }
            }

            if visible {
                let elapsed = anim_start.elapsed().as_secs_f32() * 1000.0;
                if is_progress_mode {
                    if elapsed > 450.0 {
                        visible = false;
                        is_progress_mode = false;
                        current_pixels.clear();
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                } else if elapsed >= total_ms {
                    visible = false;
                    current_pixels.clear();
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    let alpha_f = if elapsed < fade_in_ms {
                        let t = elapsed / fade_in_ms;
                        1.0 - (1.0 - t).powi(3)
                    } else if elapsed < fade_in_ms + hold_ms {
                        1.0
                    } else {
                        let t = (elapsed - fade_in_ms - hold_ms) / fade_out_ms;
                        (1.0 - t).powi(2)
                    };
                    let alpha_u8 = (alpha_f * 255.0).clamp(0.0, 255.0) as u8;
                    push_layered_surface(
                        hwnd,
                        current_w,
                        current_h,
                        &current_pixels,
                        current_pos,
                        alpha_u8,
                    );
                }
            }
        }
    }
}

#[cfg(windows)]
unsafe fn push_layered_surface(
    hwnd: HWND,
    w: usize,
    h: usize,
    bgra: &[u8],
    pos: POINT,
    global_alpha: u8,
) {
    if bgra.len() != w * h * 4 {
        return;
    }
    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return;
    };

    if !bits_ptr.is_null() {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr as *mut u8, bgra.len());
    }

    let old_obj = SelectObject(mem_dc, hbmp);
    let src_pt = POINT { x: 0, y: 0 };
    let size = SIZE {
        cx: w as i32,
        cy: h as i32,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: global_alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };

    let _ = UpdateLayeredWindow(
        hwnd,
        screen_dc,
        Some(&pos),
        Some(&size),
        mem_dc,
        Some(&src_pt),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );

    SelectObject(mem_dc, old_obj);
    let _ = DeleteObject(hbmp);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
}
