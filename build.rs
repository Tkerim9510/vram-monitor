#[path = "src/icon.rs"]
mod icon;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const ICO_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const PRODUCT_NAME: &str = "VRAM Monitor";
const COPYRIGHT_YEAR: &str = "2026";

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    for variable in [
        "CARGO_PKG_NAME",
        "CARGO_PKG_VERSION",
        "CARGO_PKG_VERSION_MAJOR",
        "CARGO_PKG_VERSION_MINOR",
        "CARGO_PKG_VERSION_PATCH",
        "CARGO_PKG_VERSION_PRE",
        "CARGO_PKG_AUTHORS",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    // Render the same procedural icon used for the window into a multi-resolution
    // .ico, combine it with Windows VERSIONINFO metadata generated from Cargo
    // package metadata, and compile both into the executable's resources. No
    // binary image files or generated resource scripts are stored in the repository.
    let ico = build_ico();
    fs::write(out_dir.join("icon.ico"), ico).expect("write generated icon.ico");
    fs::write(out_dir.join("app.rc"), build_resource_script()).expect("write generated app.rc");

    let rc = find_rc()
        .expect("rc.exe not found; install the Windows SDK or set the RC environment variable");
    let status = Command::new(&rc)
        .current_dir(&out_dir)
        .args(["/nologo", "/fo", "app.res", "app.rc"])
        .status()
        .expect("run rc.exe");
    assert!(status.success(), "rc.exe failed with {status}");

    println!("cargo:rustc-link-arg={}", out_dir.join("app.res").display());
}

fn build_resource_script() -> String {
    let package_name = env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let major = version_component("CARGO_PKG_VERSION_MAJOR");
    let minor = version_component("CARGO_PKG_VERSION_MINOR");
    let patch = version_component("CARGO_PKG_VERSION_PATCH");
    let prerelease = env::var("CARGO_PKG_VERSION_PRE").unwrap_or_default();
    let authors = env::var("CARGO_PKG_AUTHORS").expect("CARGO_PKG_AUTHORS");
    let author = authors
        .split(':')
        .next()
        .map(str::trim)
        .filter(|author| !author.is_empty())
        .expect("set package.authors in Cargo.toml for Windows version metadata");

    let file_flags = if prerelease.trim().is_empty() {
        "0x0L"
    } else {
        "0x1L"
    };
    let rc_product_name = rc_string(PRODUCT_NAME);
    let rc_version = rc_string(&version);
    let rc_author = rc_string(author);
    let rc_copyright = rc_string(&format!("Copyright (c) {COPYRIGHT_YEAR} {author}"));
    let rc_internal_name = rc_string(&package_name);
    let rc_original_filename = rc_string(&format!("{package_name}.exe"));

    format!(
        r#"1 ICON "icon.ico"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS {file_flags}
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "{rc_author}"
            VALUE "FileDescription", "{rc_product_name}"
            VALUE "FileVersion", "{rc_version}"
            VALUE "InternalName", "{rc_internal_name}"
            VALUE "LegalCopyright", "{rc_copyright}"
            VALUE "OriginalFilename", "{rc_original_filename}"
            VALUE "ProductName", "{rc_product_name}"
            VALUE "ProductVersion", "{rc_version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    )
}

fn version_component(name: &str) -> u16 {
    let raw = env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    raw.parse::<u16>()
        .unwrap_or_else(|_| panic!("{name}={raw} is not a 16-bit Windows version component"))
}

fn rc_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

fn build_ico() -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = ICO_SIZES
        .iter()
        .map(|&size| (size, build_dib(size)))
        .collect();

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * images.len();
    for (size, data) in &images {
        let dimension = if *size == 256 { 0 } else { *size as u8 };
        ico.push(dimension);
        ico.push(dimension);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in &images {
        ico.extend_from_slice(data);
    }
    ico
}

fn build_dib(size: u32) -> Vec<u8> {
    let side = size as usize;
    let rgba = icon::rgba(size);
    let mask_stride = side.div_ceil(32) * 4;
    let xor_size = side * side * 4;
    let and_size = mask_stride * side;

    let mut dib = Vec::with_capacity(40 + xor_size + and_size);
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(side as i32).to_le_bytes());
    dib.extend_from_slice(&((side * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&((xor_size + and_size) as u32).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]);

    // XOR pixels: bottom-up BGRA.
    for y in (0..side).rev() {
        for x in 0..side {
            let offset = (y * side + x) * 4;
            dib.push(rgba[offset + 2]);
            dib.push(rgba[offset + 1]);
            dib.push(rgba[offset]);
            dib.push(rgba[offset + 3]);
        }
    }

    // AND mask: bottom-up, transparent pixels marked for legacy icon consumers.
    for y in (0..side).rev() {
        let mut row = vec![0u8; mask_stride];
        for x in 0..side {
            if rgba[(y * side + x) * 4 + 3] == 0 {
                row[x / 8] |= 1 << (7 - (x % 8));
            }
        }
        dib.extend_from_slice(&row);
    }
    dib
}

fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = env::var_os("RC") {
        let path = PathBuf::from(rc);
        if path.is_file() {
            return Some(path);
        }
    }

    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            let candidate = directory.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    for base in [
        env::var_os("ProgramFiles(x86)"),
        env::var_os("ProgramFiles"),
    ] {
        let Some(root) = base.map(PathBuf::from) else {
            continue;
        };
        let bin = root.join("Windows Kits").join("10").join("bin");
        let Ok(entries) = fs::read_dir(&bin) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        candidates.sort();
        for version_dir in candidates.into_iter().rev() {
            let candidate = version_dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
