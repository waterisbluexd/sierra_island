use std::fs;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub enum WallpaperCommand {
    Prev,
    Next,
}

#[derive(Debug, Clone)]
pub struct WallpaperSnapshot {
    pub current_name: String,
    pub has_prev: bool,
    pub has_next: bool,
}

/// Spawns the wallpaper worker thread. Commands are processed sequentially
/// on that thread, so the external setter commands never block the UI
/// thread and rapid clicks cannot desynchronize the selection.
pub fn spawn_worker() -> (Sender<WallpaperCommand>, Receiver<WallpaperSnapshot>) {
    let (cmd_tx, cmd_rx) = channel();
    let (snap_tx, snap_rx) = channel();
    std::thread::spawn(move || run_worker(cmd_rx, snap_tx));
    (cmd_tx, snap_rx)
}

fn run_worker(cmd_rx: Receiver<WallpaperCommand>, snap_tx: Sender<WallpaperSnapshot>) {
    let mut paths = discover_wallpapers();

    let mut index = 0usize;
    if let Some(current) = current_wallpaper(&paths) {
        if let Some(pos) = paths.iter().position(|p| p == &current) {
            index = pos;
        } else if current.is_file() {
            // Mirror Sierra-Launcher: surface an out-of-directory current
            // wallpaper at the front so its name is shown accurately.
            paths.insert(0, current);
        }
    }

    let _ = snap_tx.send(snapshot(&paths, index));

    while let Ok(cmd) = cmd_rx.recv() {
        if paths.is_empty() {
            continue;
        }
        let target = match cmd {
            WallpaperCommand::Prev => index.saturating_sub(1),
            WallpaperCommand::Next => (index + 1).min(paths.len() - 1),
        };
        if target != index {
            match set_wallpaper(&paths[target]) {
                Ok(()) => index = target,
                Err(e) => eprintln!("[wallpaper] change failed: {e}"),
            }
        }
        let _ = snap_tx.send(snapshot(&paths, index));
    }
}

fn snapshot(paths: &[PathBuf], index: usize) -> WallpaperSnapshot {
    WallpaperSnapshot {
        current_name: paths
            .get(index)
            .map(|p| truncated_display_name(&display_name(p)))
            .unwrap_or_default(),
        has_prev: index > 0,
        has_next: index + 1 < paths.len(),
    }
}

/// Keep the fixed-width field from overflowing on very long file names;
/// the full path is still used for the actual wallpaper change.
fn truncated_display_name(name: &str) -> String {
    const MAX_CHARS: usize = 30;
    if name.chars().count() <= MAX_CHARS {
        name.to_string()
    } else {
        let truncated: String = name.chars().take(MAX_CHARS - 1).collect();
        format!("{truncated}…")
    }
}

fn display_name(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .or_else(|| path.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

fn discover_wallpapers() -> Vec<PathBuf> {
    let Some(dir) = wallpaper_directory() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut images: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && is_supported_image(path))
        .collect();
    images.sort();
    images
}

fn wallpaper_directory() -> Option<PathBuf> {
    config_wallpaper_dir().or_else(default_wallpaper_dir)
}

fn config_wallpaper_dir() -> Option<PathBuf> {
    let contents = read_config_file()?;
    for line in contents.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(eq) = t.find('=') {
            let key = t[..eq].trim();
            if key != "wallpaper_dir" {
                continue;
            }
            let value = t[eq + 1..].trim();
            let path = expand_path(value)?;
            if path.exists() && path.is_dir() {
                return Some(path);
            }
        }
    }
    None
}

fn default_wallpaper_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join("Pictures/Wallpapers");
    if dir.exists() && dir.is_dir() {
        Some(dir)
    } else {
        None
    }
}

fn read_config_file() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let cfg = PathBuf::from(home).join(".config/sierra_launcher/sierra");
    fs::read_to_string(cfg).ok()
}

fn expand_path(value: &str) -> Option<PathBuf> {
    let mut value = value.trim();
    if (value.starts_with('"') && value.ends_with('"'))
        || (value.starts_with('\'') && value.ends_with('\''))
    {
        value = &value[1..value.len() - 1];
    }
    if let Some(stripped) = value.strip_prefix("~/") {
        let home = std::env::var_os("HOME")?;
        return Some(PathBuf::from(home).join(stripped));
    }
    if value == "~" {
        return std::env::var_os("HOME").map(PathBuf::from);
    }
    Some(PathBuf::from(value))
}

fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "svg"
            )
        })
        .unwrap_or(false)
}

/// Mirrors Sierra-Launcher's current-wallpaper detection: a stale env hint,
/// then pywal's records (~/.cache/wal/colors.json `wallpaper` field, then
/// the ~/.cache/wal/wal file), then the most recently modified image.
fn current_wallpaper(paths: &[PathBuf]) -> Option<PathBuf> {
    if let Some(hint) = std::env::var_os("SIERRA_LAUNCHER_WALLPAPER") {
        let path = PathBuf::from(hint);
        if path.exists() && is_supported_image(&path) {
            return Some(path);
        }
    }
    if let Some(path) = pywal_wallpaper(paths) {
        return Some(path);
    }
    paths
        .iter()
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
        .cloned()
}

fn pywal_wallpaper(paths: &[PathBuf]) -> Option<PathBuf> {
    let cache_dir = wal_cache_dir();
    if let Ok(contents) = fs::read_to_string(cache_dir.join("colors.json")) {
        if let Some(raw) = extract_json_string_field(&contents, "wallpaper") {
            let path = PathBuf::from(&raw);
            if path.exists() && is_supported_image(&path) {
                return Some(path);
            }
            if let Some(matched) = match_by_basename(paths, &path) {
                return Some(matched);
            }
        }
    }
    if let Ok(contents) = fs::read_to_string(cache_dir.join("wal")) {
        if let Some(first_line) = contents.lines().next() {
            let path = PathBuf::from(first_line.trim());
            if path.exists() && is_supported_image(&path) {
                return Some(path);
            }
            if let Some(matched) = match_by_basename(paths, &path) {
                return Some(matched);
            }
        }
    }
    None
}

fn wal_cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".cache/wal")
}

fn match_by_basename(paths: &[PathBuf], path: &Path) -> Option<PathBuf> {
    paths
        .iter()
        .find(|candidate| candidate.file_name() == path.file_name())
        .cloned()
}

/// Minimal `"field": "value"` extraction (avoids a JSON dependency just to
/// read pywal's cache). Handles backslash escapes in the value.
fn extract_json_string_field(contents: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let start = contents.find(&needle)? + needle.len();
    let rest = &contents[start..];
    let rest = &rest[rest.find(':')? + 1..];
    let mut chars = rest.trim_start().strip_prefix('"')?.chars();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(value),
            '\\' => value.push(chars.next()?),
            _ => value.push(c),
        }
    }
    None
}

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> std::os::raw::c_int;
    fn signal(signum: std::os::raw::c_int, handler: usize) -> usize;
}

/// Mirrors Sierra-Launcher's wallpaper setting: `wal -i <path> -n`
/// refreshes pywal colors (it does not set the desktop itself), then
/// swaybg is restarted with the new image. Only swaybg processes are
/// signalled. On success the caller advances its index, keeping the
/// widget in sync with the desktop; on failure it does not.
fn set_wallpaper(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("not a file: {}", path.display()));
    }
    if !is_supported_image(path) {
        return Err(format!("unsupported image type: {}", path.display()));
    }

    // swaybg below is what actually changes the wallpaper, so wal
    // failures (missing binary, nonzero exit) are logged, not fatal.
    // Output is captured so wal's terminal color sequences don't spam
    // the terminal the island was launched from.
    match Command::new("wal")
        .arg("-i")
        .arg(path)
        .arg("-n")
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "[wallpaper] wal -i {} -n exited with {}: {}",
            path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => eprintln!(
            "[wallpaper] failed to run wal -i {} -n: {e}",
            path.display()
        ),
    }

    match Command::new("pkill").arg("-x").arg("swaybg").status() {
        Ok(_) => {}
        Err(e) => eprintln!("[wallpaper] failed to run pkill -x swaybg: {e}"),
    }

    let mut swaybg = Command::new("swaybg");
    swaybg
        .arg("-m")
        .arg("fill")
        .arg("-i")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach swaybg from the island's session and process group so it
    // outlives the island: without this it inherits the island's
    // controlling terminal/process group and dies on the same signals
    // (SIGHUP on terminal close, SIGINT on Ctrl-C) that stop the island.
    #[cfg(unix)]
    unsafe {
        swaybg.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // SIGHUP -> SIG_IGN (survives exec), belt and braces.
            signal(1, 1);
            Ok(())
        });
    }
    let mut child = swaybg
        .spawn()
        .map_err(|e| format!("failed to launch swaybg for {}: {e}", path.display()))?;

    // swaybg exits immediately on failure (no display, unreadable image);
    // treat an early exit as a failed change so the index does not advance.
    std::thread::sleep(Duration::from_millis(200));
    match child.try_wait() {
        Ok(None) => Ok(()),
        Ok(Some(status)) => Err(format!(
            "swaybg exited immediately ({status}) for {}",
            path.display()
        )),
        Err(e) => Err(format!("checking swaybg process failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_string_fields() {
        let colors = r##"{"wallpaper": "/home/u/Pictures/Wallpapers/whale.jpg", "special": {"background": "#19120f"}}"##;
        assert_eq!(
            extract_json_string_field(colors, "wallpaper").as_deref(),
            Some("/home/u/Pictures/Wallpapers/whale.jpg")
        );
        assert_eq!(extract_json_string_field(colors, "missing"), None);
        assert_eq!(
            extract_json_string_field(r#"{"wallpaper": "/unterminated"#, "wallpaper"),
            None
        );
    }

    #[test]
    fn display_name_strips_extension() {
        assert_eq!(display_name(Path::new("/a/b/wallhaven-og1.png")), "wallhaven-og1");
        assert_eq!(display_name(Path::new("/a/b/noext")), "noext");
    }

    #[test]
    fn supported_extensions() {
        assert!(is_supported_image(Path::new("a.JPG")));
        assert!(is_supported_image(Path::new("a.webp")));
        assert!(!is_supported_image(Path::new("a.txt")));
        assert!(!is_supported_image(Path::new("noext")));
    }

    /// Manual integration check against the real wal + swaybg backend:
    /// flips the wallpaper one step and back. Run with:
    /// `cargo test -- --ignored --nocapture`
    #[test]
    #[ignore = "changes the real desktop wallpaper (and restores it)"]
    fn worker_changes_real_wallpaper_and_restores() {
        use std::time::Duration;

        let (tx, rx) = spawn_worker();
        let first = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("initial snapshot from worker");
        assert!(
            !first.current_name.is_empty(),
            "no wallpapers discovered (check ~/Pictures/Wallpapers)"
        );

        let (dir_cmd, back_cmd) = if first.has_prev {
            (WallpaperCommand::Prev, WallpaperCommand::Next)
        } else {
            (WallpaperCommand::Next, WallpaperCommand::Prev)
        };

        tx.send(dir_cmd).expect("send step command");
        let second = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("snapshot after change");
        assert_ne!(
            second.current_name, first.current_name,
            "worker command did not change the wallpaper (are wal/swaybg available and working?)"
        );

        tx.send(back_cmd).expect("send restore command");
        let third = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("snapshot after restore");
        assert_eq!(third.current_name, first.current_name);
    }

    struct TestPlatform {
        window: std::rc::Rc<
            slint::platform::software_renderer::MinimalSoftwareWindow,
        >,
    }

    impl slint::platform::Platform for TestPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<
            std::rc::Rc<dyn slint::platform::WindowAdapter>,
            slint::platform::PlatformError,
        > {
            Ok(self.window.clone())
        }
    }

    /// Manual check that synthetic pointer presses reach the wallpaper
    /// arrows inside the real Island component (i.e. the pager drag area
    /// does not swallow them). Run with:
    /// `cargo test -- --ignored --nocapture`
    #[test]
    #[ignore = "synthesizes pointer events into the Island component"]
    fn island_wallpaper_arrows_receive_clicks() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
        use std::cell::Cell;
        use std::rc::Rc;

        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        window.set_size(PhysicalSize::new(320, 60));
        slint::platform::set_platform(Box::new(TestPlatform { window }))
            .expect("set test platform");

        let island = crate::Island::new().expect("create Island");

        let mut registry = crate::containers::ContainerRegistry::new();
        registry.add(
            crate::containers::Container::new(6, "Wallpaper Container")
                .slot(crate::containers::WidgetSlot::new(8).wallpaper()),
        );
        island.global::<crate::ContainerState>().set_containers(
            crate::containers::slint_model::container_registry_to_model(&registry),
        );

        let wallpaper_state = island.global::<crate::WallpaperState>();
        wallpaper_state.set_current_name("whale".into());
        wallpaper_state.set_has_prev(true);
        wallpaper_state.set_has_next(true);

        let prev_count = Rc::new(Cell::new(0));
        let next_count = Rc::new(Cell::new(0));
        let p = prev_count.clone();
        island
            .global::<crate::WallpaperCallbacks>()
            .on_prev(move || p.set(p.get() + 1));
        let n = next_count.clone();
        island
            .global::<crate::WallpaperCallbacks>()
            .on_next(move || n.set(n.get() + 1));

        island.set_visible_requested(true);
        island.show().expect("show Island");
        std::thread::sleep(std::time::Duration::from_millis(300));
        slint::platform::update_timers_and_animations();

        let window = island.window();
        let mut prev_hits = Vec::new();
        let mut next_hits = Vec::new();
        for y in (0..60).step_by(2) {
            for x in (0..320).step_by(2) {
                let before = (prev_count.get(), next_count.get());
                let position = LogicalPosition::new(x as f32, y as f32);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                });
                window.dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
                if prev_count.get() > before.0 {
                    prev_hits.push((x, y));
                }
                if next_count.get() > before.1 {
                    next_hits.push((x, y));
                }
            }
        }

        eprintln!("prev-arrow hit points: {prev_hits:?}");
        eprintln!("next-arrow hit points: {next_hits:?}");
        assert!(!prev_hits.is_empty(), "prev arrow never received a click");
        assert!(!next_hits.is_empty(), "next arrow never received a click");
    }
}
