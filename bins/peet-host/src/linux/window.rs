//! Focusing and resizing host windows.

use std::path::PathBuf;

use peet_capture::linux::peet_wayland::Desktop;

/// Smallest size a viewer may ask for, so a stray request cannot shrink a window to nothing.
const MIN_SIDE: u32 = 64;

/// Restores `id` if minimised and makes it the active window.
pub fn focus(id: u64) -> Result<(), String> {
    Desktop::get()
        .and_then(|d| d.focus_window(id))
        .map_err(|e| e.to_string())
}

/// Resizes `id` to `width` x `height` pixels, title bar included, keeping its top-left corner.
///
/// Wayland has no request for this, so KWin is asked to run a script that does it. Hyprland has a
/// command, but gives a tiled window only what its neighbours leave.
pub fn resize(id: u64, width: u32, height: u32) -> Result<(), String> {
    let desktop = Desktop::get().map_err(|e| e.to_string())?;
    if desktop.is_hyprland() {
        return desktop
            .resize_window(id, width.max(MIN_SIDE), height.max(MIN_SIDE))
            .map_err(|e| e.to_string());
    }
    let window = desktop
        .window(id)
        .ok_or_else(|| format!("window {id:#x} not found"))?;
    if window.minimized {
        return Err("window is minimised".into());
    }
    let script = resize_script(
        &window.uuid,
        f64::from(width.max(MIN_SIDE)) / f64::from(window.bounds.width.max(1)),
        f64::from(height.max(MIN_SIDE)) / f64::from(window.bounds.height.max(1)),
    )
    .ok_or("the window has an unexpected identifier")?;
    super::off_runtime(|| run_script(id, &script))
        .ok_or("the resize panicked")?
        .map_err(|e| e.to_string())
}

/// KWin works in logical units and we in pixels, so the script takes factors rather than sizes.
/// `None` for a UUID that is not one, which must not get into a script.
fn resize_script(uuid: &str, wider: f64, taller: f64) -> Option<String> {
    if !uuid
        .chars()
        .all(|c| c.is_ascii_hexdigit() || "{}-".contains(c))
    {
        return None;
    }
    Some(format!(
        "for (const w of workspace.windowList()) {{
    if (String(w.internalId) !== \"{uuid}\" || !w.resizeable) continue;
    if (w.setMaximize) w.setMaximize(false, false);
    const g = w.frameGeometry;
    w.frameGeometry = {{ x: g.x, y: g.y,
        width: Math.round(g.width * {wider}), height: Math.round(g.height * {taller}) }};
}}
"
    ))
}

fn run_script(id: u64, script: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    const KWIN: Option<&str> = Some("org.kde.KWin");
    const SCRIPTING: Option<&str> = Some("org.kde.kwin.Scripting");
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or("XDG_RUNTIME_DIR is not set")?
        .join("peetconnect");
    std::fs::create_dir_all(&dir)?;
    let name = format!("peetconnect-resize-{id:x}");
    let path = dir.join(format!("{name}.js"));
    std::fs::write(&path, script)?;
    let result = (|| -> zbus::Result<()> {
        let bus = zbus::blocking::Connection::session()?;
        let _ = bus.call_method(KWIN, "/Scripting", SCRIPTING, "unloadScript", &name);
        let number: i32 = bus
            .call_method(
                KWIN,
                "/Scripting",
                SCRIPTING,
                "loadScript",
                &(path.to_string_lossy().as_ref(), &name),
            )?
            .body()
            .deserialize()?;
        let object = format!("/Scripting/Script{number}");
        let ran = bus.call_method(KWIN, object, Some("org.kde.kwin.Script"), "run", &());
        let _ = bus.call_method(KWIN, "/Scripting", SCRIPTING, "unloadScript", &name);
        ran.map(|_| ())
    })();
    let _ = std::fs::remove_file(&path);
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_take_only_uuids() {
        let script = resize_script("{0f5a2c1e-1111-2222-3333-444455556666}", 0.5, 2.0).unwrap();
        assert!(script.contains("\"{0f5a2c1e-1111-2222-3333-444455556666}\""));
        assert!(script.contains("g.width * 0.5") && script.contains("g.height * 2"));
        assert_eq!(resize_script("\"; evil(); \"", 1.0, 1.0), None);
    }
}
