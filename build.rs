//! Embed the Windows application icon and version resource.
//!
//! Windows' "Open with" chooser and Explorer fall back to the executable name
//! when the file has no `FileDescription`, and to the generic icon when it has
//! no icon resource. The repository ships `assets/nova.ico`; compile it into the
//! binary with the Windows SDK resource compiler. Non-Windows targets and
//! toolchains without `rc.exe` build unchanged.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/nova.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; the executable will not embed its icon");
        return;
    };
    let Some(out_dir) = env::var_os("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    let Some(manifest_dir) = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        return;
    };
    let icon = manifest_dir.join("assets").join("nova.ico");
    if !icon.is_file() {
        println!("cargo:warning=assets/nova.ico is missing; no icon resource embedded");
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let numbers = version_numbers(&version);
    let icon = icon.to_string_lossy().replace('\\', "/");
    let source = out_dir.join("nova-player.rc");
    let resource = out_dir.join("nova-player.res");
    let script = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {a},{b},{c},{d}
PRODUCTVERSION {a},{b},{c},{d}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "mheci"
      VALUE "FileDescription", "Nova Player"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "nova-player"
      VALUE "LegalCopyright", "Copyright (c) 2026 mheci"
      VALUE "OriginalFilename", "nova-player.exe"
      VALUE "ProductName", "Nova Player"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        a = numbers[0],
        b = numbers[1],
        c = numbers[2],
        d = numbers[3],
    );
    if std::fs::write(&source, script).is_err() {
        println!("cargo:warning=could not write the Windows resource script");
        return;
    }
    let status = Command::new(rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg(&source)
        .status();
    match status {
        Ok(status) if status.success() => {
            println!("cargo:rustc-link-arg-bins={}", resource.display());
        }
        _ => println!("cargo:warning=rc.exe failed; the executable will not embed its icon"),
    }
}

fn version_numbers(version: &str) -> [u32; 4] {
    let mut numbers = [0_u32; 4];
    for (slot, part) in numbers.iter_mut().zip(version.split('.')) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        *slot = digits.parse().unwrap_or(0);
    }
    numbers
}

fn find_rc() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("RC") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(paths) = env::var_os("PATH") {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("i686") | Ok("i586") => "x86",
        _ => "x64",
    };
    let kits = env::var_os("ProgramFiles(x86)")
        .or_else(|| env::var_os("ProgramFiles"))
        .map(PathBuf::from)?
        .join("Windows Kits")
        .join("10")
        .join("bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.join(arch).join("rc.exe").is_file())
        .collect();
    versions.sort();
    versions
        .pop()
        .map(|version| version.join(arch).join("rc.exe"))
}
