//! Build script: generates multi-resolution `assets/pclink.ico` (16/32/48/256px)
//! and embeds Windows app icon + VERSIONINFO resource via Windows SDK `rc.exe`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() != "windows" {
        return;
    }

    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.0.0".to_string());
    let mut ver_nums = pkg_ver
        .split(['.', '-'])
        .take(3)
        .map(|s| s.parse::<u16>().unwrap_or(0));
    let v_major = ver_nums.next().unwrap_or(1);
    let v_minor = ver_nums.next().unwrap_or(0);
    let v_patch = ver_nums.next().unwrap_or(0);
    let ver_commas = format!("{},{},{},0", v_major, v_minor, v_patch);
    let ver_quad = format!("{}.{}.{}.0", v_major, v_minor, v_patch);

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // 1. Generate crisp multi-resolution ICO file in assets/pclink.ico (reused by Inno Setup too!)
    let assets_dir = manifest_dir.join("assets");
    let _ = fs::create_dir_all(&assets_dir);
    let ico_path = assets_dir.join("pclink.ico");
    let ico_bytes = build_multi_res_ico(&[16, 32, 48, 64, 128]);
    fs::write(&ico_path, ico_bytes).expect("write assets/pclink.ico");

    // 2. Write Win32 resource script (.rc)
    let rc_path = out_dir.join("pclink.rc");
    let res_path = out_dir.join("pclink.res");
    let ico_escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
    let rc_content = format!(
        r#"1 ICON "{ico}"

1 VERSIONINFO
FILEVERSION {ver_commas}
PRODUCTVERSION {ver_commas}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080404B0"
    BEGIN
      VALUE "CompanyName", "Caoyuhao"
      VALUE "FileDescription", "PCLink - LAN Keyboard, Mouse, Clipboard, File & Game Streaming"
      VALUE "FileVersion", "{ver_quad}"
      VALUE "InternalName", "pclink"
      VALUE "OriginalFilename", "pclink.exe"
      VALUE "ProductName", "PCLink"
      VALUE "ProductVersion", "{pkg_ver}"
      VALUE "LegalCopyright", "Copyright (c) 2026 Caoyuhao"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0804, 1200
  END
END
"#,
        ico = ico_escaped,
        ver_commas = ver_commas,
        ver_quad = ver_quad,
        pkg_ver = pkg_ver
    );
    fs::write(&rc_path, rc_content).expect("write pclink.rc");

    // 3. Compile .rc -> .res using Windows SDK rc.exe
    if let Some(rc_exe) = find_rc_exe() {
        let status = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status();
        if let Ok(s) = status {
            if s.success() && res_path.exists() {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_root) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for v in versions {
            let candidate = v.join("x64").join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Renders the PCLink linked-devices emblem at `size x size` straight RGBA.
fn render_icon_rgba(size: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; size * size * 4];
    let s = size as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let r = s * 0.24;
            let half = s * 0.45 - r;
            let dx = (fx - cx).abs() - half;
            let dy = (fy - cy).abs() - half;
            let dist = (dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)) - r;
            let bg_cov = (0.5 - dist).clamp(0.0, 1.0);
            if bg_cov <= 0.001 {
                continue;
            }

            let t = ((fx + fy) / (2.0 * s)).clamp(0.0, 1.0);
            let mut cr = 18.0 + t * 20.0;
            let mut cg = 115.0 + t * 90.0;
            let mut cb = 225.0 - t * 65.0;

            let ax = s * 0.34;
            let ay = s * 0.38;
            let bx = s * 0.66;
            let by = s * 0.62;
            let d1 = (fx - ax).hypot(fy - ay) - s * 0.14;
            let d2 = (fx - bx).hypot(fy - by) - s * 0.14;
            let vx = bx - ax;
            let vy = by - ay;
            let proj = (((fx - ax) * vx + (fy - ay) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
            let dl = (fx - (ax + proj * vx)).hypot(fy - (ay + proj * vy)) - s * 0.055;

            let glyph_cov = (0.5 - d1.min(d2).min(dl)).clamp(0.0, 1.0);
            if glyph_cov > 0.0 {
                cr = cr * (1.0 - glyph_cov) + 255.0 * glyph_cov;
                cg = cg * (1.0 - glyph_cov) + 255.0 * glyph_cov;
                cb = cb * (1.0 - glyph_cov) + 255.0 * glyph_cov;
            }

            let idx = (y * size + x) * 4;
            rgba[idx] = cr.clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = cg.clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = cb.clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (bg_cov * 255.0).clamp(0.0, 255.0) as u8;
        }
    }
    rgba
}

/// Encodes a standard Windows multi-resolution `.ico` file using 32-bit BGRA DIB entries.
fn build_multi_res_ico(sizes: &[usize]) -> Vec<u8> {
    let mut images: Vec<(usize, Vec<u8>)> = Vec::new();
    for &sz in sizes {
        let rgba = render_icon_rgba(sz);
        let mut dib = Vec::new();
        // BITMAPINFOHEADER (40 bytes)
        dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&(sz as i32).to_le_bytes()); // biWidth
        dib.extend_from_slice(&((sz * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
        dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
        let img_size = (sz * sz * 4) as u32;
        dib.extend_from_slice(&img_size.to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&[0u8; 16]); // XPels, YPels, ClrUsed, ClrImportant

        // Bottom-up BGRA pixels
        for y in (0..sz).rev() {
            for x in 0..sz {
                let idx = (y * sz + x) * 4;
                dib.push(rgba[idx + 2]);
                dib.push(rgba[idx + 1]);
                dib.push(rgba[idx]);
                dib.push(rgba[idx + 3]);
            }
        }

        // AND mask (1bpp, row padded to 4 bytes, all zeros since alpha channel handles transparency)
        let row_bytes = ((sz + 31) / 32) * 4;
        dib.extend(std::iter::repeat(0u8).take(row_bytes * sz));

        images.push((sz, dib));
    }

    let count = images.len() as u16;
    let mut out = Vec::new();
    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (images.len() as u32) * 16;
    for (sz, dib) in &images {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bit count
        out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += dib.len() as u32;
    }

    for (_, dib) in images {
        out.extend_from_slice(&dib);
    }
    out
}
