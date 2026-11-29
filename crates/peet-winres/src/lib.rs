//! Build-script helper that gives a PeetConnect executable its Windows resources: the app
//! icon (`assets/peetconnect.ico`) and a VERSIONINFO block, so Explorer, the taskbar,
//! Task Manager and the file properties dialog show PeetConnect rather than a blank exe.
//!
//! The icon gets resource ID 1 because GPUI's Windows backend loads exactly that
//! (`LoadImageW(module, 1, IMAGE_ICON)`) for its window class, which puts it in the
//! title bar, taskbar and Alt+Tab. Use from a binary's `build.rs`:
//!
//! ```ignore
//! fn main() {
//!     peet_winres::embed("PeetConnect Viewer");
//! }
//! ```
//!
//! Does nothing when the target is not Windows, so the same `build.rs` works on every
//! platform.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Embed the icon and version info into the binary being built. `description` becomes
/// the FileDescription, which Task Manager shows as the process name.
///
/// # Panics
///
/// Panics (failing the build) when called outside a build script or when the resource
/// compiler fails.
pub fn embed(description: &str) {
    embed_with_icons(description, &[]);
}

/// [`embed`] plus extra icon resources: `(resource id, file name under assets/)`. IDs must
/// not be 1, which is the app icon.
///
/// # Panics
///
/// As [`embed`], and when an icon file is missing.
pub fn embed_with_icons(description: &str, extra: &[(u16, &str)]) {
    embed_resources(description, extra, false);
}

/// [`embed_with_icons`] plus an application manifest that binds Common Controls 6. Task
/// dialogs (`TaskDialogIndirect`) exist only there; without the manifest an executable that
/// imports them does not start.
///
/// # Panics
///
/// As [`embed_with_icons`].
pub fn embed_with_icons_and_common_controls(description: &str, extra: &[(u16, &str)]) {
    embed_resources(description, extra, true);
}

const COMMON_CONTROLS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;

fn embed_resources(description: &str, extra: &[(u16, &str)], common_controls: bool) {
    let mut icons = vec![(1, asset_path("peetconnect.ico"))];
    for &(id, file) in extra {
        assert_ne!(id, 1, "icon resource 1 is the app icon");
        icons.push((id, asset_path(file)));
    }
    for (_, path) in &icons {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let name = env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME is set for build scripts");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is set");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set for build scripts"));
    let script_path = out_dir.join("peetconnect.rc");
    let mut script = resource_script(&icons, &name, &version, description);
    if common_controls {
        let manifest = out_dir.join("peetconnect.manifest");
        fs::write(&manifest, COMMON_CONTROLS_MANIFEST).expect("write manifest");
        // 1 = CREATEPROCESS_MANIFEST_RESOURCE_ID, 24 = RT_MANIFEST.
        let _ = writeln!(script, r#"1 24 "{}""#, rc_path(&manifest));
    }
    fs::write(&script_path, script).expect("write resource script");

    embed_resource::compile(&script_path, embed_resource::NONE)
        .manifest_optional()
        .expect("compile Windows resources");
}

/// A file in `assets/`, found relative to this crate so callers need no paths.
fn asset_path(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets")
        .join(file)
        .canonicalize()
        .unwrap_or_else(|_| panic!("assets/{file} exists (regenerate with `cargo xtask icons`)"))
}

/// A path as an rc string literal body: backslashes doubled, and canonicalize's `\\?\`
/// prefix (which rc does not understand) removed.
fn rc_path(path: &Path) -> String {
    let path = path.display().to_string();
    path.strip_prefix(r"\\?\")
        .unwrap_or(&path)
        .replace('\\', r"\\")
}

/// The `.rc` source. Numeric constants instead of `winver.h` names keep it independent
/// of the SDK include path.
fn resource_script(
    icons: &[(u16, PathBuf)],
    name: &str,
    version: &str,
    description: &str,
) -> String {
    let numeric = numeric_version(version);
    let mut rc = String::new();
    for (id, path) in icons {
        let _ = writeln!(rc, r#"{id} ICON "{}""#, rc_path(path));
    }
    let _ = write!(
        rc,
        r#"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK 0x3f
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "PeetConnect contributors"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{name}"
      VALUE "LegalCopyright", "Copyright (c) 2026 PeetConnect contributors. MIT License."
      VALUE "OriginalFilename", "{name}.exe"
      VALUE "ProductName", "PeetConnect"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    rc
}

/// `0.1.0` / `1.2.3-beta` → `0,1,0,0` / `1,2,3,0` for the binary version fields.
fn numeric_version(version: &str) -> String {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts: Vec<u16> = core.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    parts.resize(4, 0);
    parts
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_version_pads_and_strips_prerelease() {
        assert_eq!(numeric_version("0.1.0"), "0,1,0,0");
        assert_eq!(numeric_version("1.2.3-beta.1"), "1,2,3,0");
        assert_eq!(numeric_version("2.0"), "2,0,0,0");
    }

    #[test]
    fn resource_script_escapes_icon_path() {
        let rc = resource_script(
            &[
                (1, PathBuf::from(r"\\?\C:\src\assets\peetconnect.ico")),
                (2, PathBuf::from(r"C:\src\assets\tray-active.ico")),
            ],
            "peet-viewer",
            "0.1.0",
            "PeetConnect Viewer",
        );
        assert!(rc.starts_with(
            "1 ICON \"C:\\\\src\\\\assets\\\\peetconnect.ico\"\n2 ICON \"C:\\\\src\\\\assets\\\\tray-active.ico\"\n"
        ));
        assert!(rc.contains(r#"VALUE "OriginalFilename", "peet-viewer.exe""#));
        assert!(rc.contains("FILEVERSION 0,1,0,0"));
    }
}
