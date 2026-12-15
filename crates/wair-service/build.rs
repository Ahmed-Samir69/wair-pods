use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        resources();
    }
}

/// Icon (the app's) and version info, compiled with the Windows SDK's rc.exe and linked into the exe.
/// Without the SDK the exe builds without them (a warning), so a dev build never breaks.
fn resources() {
    let icon = Path::new("../wair-app/assets/app.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe (Windows SDK) not found: wair-service.exe has no icon or version info");
        return;
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let icon = fs::canonicalize(icon).expect("../wair-app/assets/app.ico");
    let script =
        format!("1 ICON \"{}\"\n{}", rc_path(&icon), version_info("wair-pods Bluetooth service", "wair-service.exe"));
    let rc_file = out.join("service.rc");
    let res = out.join("service.res");
    fs::write(&rc_file, script).expect("write service.rc");
    match Command::new(&rc).args(["/nologo", "/fo"]).arg(&res).arg(&rc_file).status() {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", res.display()),
        Ok(s) => panic!("{} failed ({s}) on {}", rc.display(), rc_file.display()),
        Err(e) => println!("cargo:warning={} did not run ({e}): no Windows resources", rc.display()),
    }
}

// The helpers below are the same as in wair-app's build.rs.

/// The VERSIONINFO block, from the package version (numeric constants: no windows.h needed).
fn version_info(description: &str, file_name: &str) -> String {
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let part = |name: &str| env::var(name).ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let numeric = format!(
        "{},{},{},0",
        part("CARGO_PKG_VERSION_MAJOR"),
        part("CARGO_PKG_VERSION_MINOR"),
        part("CARGO_PKG_VERSION_PATCH")
    );
    format!(
        r#"1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK 0x3F
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "wair-pods"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{file_name}"
      VALUE "OriginalFilename", "{file_name}"
      VALUE "ProductName", "wair-pods"
      VALUE "ProductVersion", "{version}"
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

/// A path as an .rc string literal (backslashes doubled; canonicalize's `\\?\` prefix dropped).
fn rc_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    path.strip_prefix(r"\\?\").unwrap_or(&path).replace('\\', r"\\")
}

/// The newest Windows 10/11 SDK rc.exe: `RC` if set, else under the registry's `KitsRoot10`.
fn find_rc() -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed=RC");
    if let Some(rc) = env::var_os("RC") {
        return Some(PathBuf::from(rc));
    }
    let root = kits_root().unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10"));
    let mut versions: Vec<(Vec<u32>, PathBuf)> = fs::read_dir(root.join("bin"))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let version = name.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u32>>>()?;
            Some((version, e.path()))
        })
        .collect();
    versions.sort();
    let host = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    versions
        .iter()
        .rev()
        .flat_map(|(_, dir)| [dir.join(host).join("rc.exe"), dir.join("x86").join("rc.exe")])
        .find(|p| p.is_file())
}

/// HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots\KitsRoot10, read with reg.exe (no crates).
fn kits_root() -> Option<PathBuf> {
    let output = Command::new("reg")
        .args([r"query", r"HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots", "/v", "KitsRoot10"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find(|l| l.trim_start().starts_with("KitsRoot10"))?;
    let value = line.split_once("REG_SZ")?.1.trim();
    (!value.is_empty()).then(|| PathBuf::from(value))
}
