use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

unsafe extern "C" {
    fn getuid() -> std::os::raw::c_uint;
}

/// Socket path shared by the running instance and `--toggle` clients.
pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("sierra-island.sock");
    }
    let uid = unsafe { getuid() };
    PathBuf::from(format!("/tmp/sierra-island-{uid}.sock"))
}

/// Sends the toggle command to a running instance. Returns true when an
/// instance accepted it (the caller must not start another one).
pub fn try_send_toggle() -> bool {
    try_send_toggle_at(&socket_path())
}

fn try_send_toggle_at(path: &Path) -> bool {
    let mut stream = match UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(b"toggle\n").is_err() {
        return false;
    }
    // Best-effort ack: the server replies only after queueing the toggle.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    let _ = BufReader::new(stream).read_line(&mut line);
    true
}

/// Binds the primary-instance listener at `path`. A stale socket file left
/// by a dead instance is removed and rebound; `AddrInUse` is returned when
/// a live instance owns the path.
fn bind_listener_at(path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                Err(err)
            } else {
                let _ = std::fs::remove_file(path);
                UnixListener::bind(path)
            }
        }
        Err(err) => Err(err),
    }
}

pub fn bind_listener() -> io::Result<UnixListener> {
    bind_listener_at(&socket_path())
}

/// Accepts toggle commands on a background thread and invokes
/// `on_toggle` for each. Never touches the UI thread directly.
pub fn spawn_toggle_server<F>(listener: UnixListener, on_toggle: F)
where
    F: Fn() + Send + 'static,
{
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(read_half) = stream.try_clone() else {
                continue;
            };
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && line.trim() == "toggle" {
                on_toggle();
                let mut writer = stream;
                let _ = writer.write_all(b"ok\n");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn temp_socket_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sierra-island-test-{name}-{}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn socket_path_ends_with_sock_name() {
        assert!(socket_path().ends_with("sierra-island.sock"));
    }

    #[test]
    fn bind_recovers_stale_socket() {
        let path = temp_socket_path("stale");
        let _ = std::fs::remove_file(&path);
        {
            let _listener = UnixListener::bind(&path).expect("bind temp listener");
        }
        // Listener dropped: socket file is stale and must be rebound.
        let listener = bind_listener_at(&path).expect("rebind stale socket");
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn bind_rejects_when_live_instance() {
        let path = temp_socket_path("live");
        let _ = std::fs::remove_file(&path);
        let _listener = bind_listener_at(&path).expect("first bind");
        let err = bind_listener_at(&path).expect_err("second bind must fail");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        drop(_listener);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn toggle_roundtrip() {
        let path = temp_socket_path("toggle");
        let _ = std::fs::remove_file(&path);
        let listener = bind_listener_at(&path).expect("bind listener");
        let (tx, rx) = channel();
        spawn_toggle_server(listener, move || {
            let _ = tx.send(());
        });
        assert!(try_send_toggle_at(&path));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("toggle callback fired");
        let _ = std::fs::remove_file(&path);
    }
}
