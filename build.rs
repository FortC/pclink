//! Build script: embeds the Easy-series multi-resolution Windows icon (`assets/icons/icon.ico`,
//! 16/24/32/48/64/128/256px) and dynamic `CARGO_PKG_VERSION` VERSIONINFO via Windows SDK `rc.exe`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icons/icon.ico");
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

    let ico_path = manifest_dir.join("assets").join("icons").join("icon.ico");
    if !ico_path.is_file() {
        panic!("Missing Easy-series Windows icon: {}", ico_path.display());
    }

    // Write Win32 resource script (.rc)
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

    // Compile .rc -> .res using Windows SDK rc.exe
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
