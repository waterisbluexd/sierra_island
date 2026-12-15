use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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
/// on that thread, so IPC never blocks the UI thread and rapid clicks
/// cannot desynchronize the selection.
pub fn spawn_worker() -> (Sender<WallpaperCommand>, Receiver<WallpaperSnapshot>) {
    let (cmd_tx, cmd_rx) = channel();
    let (snap_tx, snap_rx) = channel();
    std::thread::spawn(move || run_worker(cmd_rx, snap_tx));
    (cmd_tx, snap_rx)
}

fn run_worker(cmd_rx: Receiver<WallpaperCommand>, snap_tx: Sender<WallpaperSnapshot>) {
    let mut paths = discover_wallpapers();

    let mut index = 0usize;
    if let Some(current) = ipc_query() {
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
            match ipc_change(&paths[target]) {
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

/// gSlapper's socket path is whatever `-I <path>` it was started with.
/// Resolution order: explicit env override, then an existing socket in
/// $XDG_RUNTIME_DIR, then the documented /tmp example path.
fn resolve_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SIERRA_ISLAND_GSLAPPER_SOCKET")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let mut candidates = Vec::new();
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(rt).join("gslapper.sock"));
    }
    candidates.push(PathBuf::from("/tmp/gslapper.sock"));
    for candidate in &candidates {
        if candidate.exists() {
            return candidate.clone();
        }
    }
    candidates.into_iter().next().unwrap()
}

fn ipc_request_at(socket: &Path, command: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("connect {}: {e}", socket.display()))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok();
    stream
        .write_all(command.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

fn ipc_query() -> Option<PathBuf> {
    ipc_query_at(&resolve_socket_path())
}

fn ipc_query_at(socket: &Path) -> Option<PathBuf> {
    ipc_request_at(socket, "query")
        .ok()
        .and_then(|response| parse_query_response(&response))
}

fn parse_query_response(response: &str) -> Option<PathBuf> {
    let rest = response.strip_prefix("STATUS:")?.trim();
    let mut tokens = rest.split_whitespace();
    tokens.next()?;
    tokens.next()?;
    let path = tokens.collect::<Vec<_>>().join(" ");
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

fn ipc_change(path: &Path) -> Result<(), String> {
    ipc_change_at(&resolve_socket_path(), path)
}

fn ipc_change_at(socket: &Path, path: &Path) -> Result<(), String> {
    let response = ipc_request_at(socket, &format!("change {}", path.display()))?;
    if response.starts_with("OK") {
        Ok(())
    } else {
        Err(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_query_responses() {
        assert_eq!(
            parse_query_response("STATUS: playing image /home/u/Pictures/Wallpapers/whale.jpg"),
            Some(PathBuf::from("/home/u/Pictures/Wallpapers/whale.jpg"))
        );
        assert_eq!(
            parse_query_response("STATUS: paused video /home/u/my clips/a b.mp4"),
            Some(PathBuf::from("/home/u/my clips/a b.mp4"))
        );
        assert_eq!(parse_query_response("ERROR: nope"), None);
        assert_eq!(parse_query_response("STATUS: playing image"), None);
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

    #[test]
    fn ipc_roundtrip_against_mock_server() {
        let socket = std::env::temp_dir().join(format!("sierra-wallpaper-test-{}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind mock socket");
        let server_socket = socket.clone();
        let server = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let response = if line.starts_with("query") {
                        "STATUS: playing image /walls/current.jpg\n"
                    } else if line.starts_with("change ") {
                        "OK: transition started\n"
                    } else {
                        "ERROR: unknown command\n"
                    };
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });

        assert_eq!(
            ipc_query_at(&socket),
            Some(PathBuf::from("/walls/current.jpg"))
        );
        assert!(ipc_change_at(&socket, Path::new("/walls/next.png")).is_ok());

        drop(server);
        let _ = fs::remove_file(&server_socket);
    }

    /// Manual integration check against the real gSlapper daemon:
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
            "worker command did not change the wallpaper (is gSlapper IPC on?)"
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
