//! Single instance: the first process listens on a Unix socket, later ones send it a command and leave.
//! The same file is in every Fast app (FastHello holds the master): change it there and copy it to the others.
//! The module knows no command names; each app decides its own ("show" in the plain-window apps).
//! An app that runs one instance per thing (FastEdit: one per project folder) names the thing with a key: `send_keyed`
//! and `claim_keyed` use `<crate>-<key>.sock`, and the unkeyed `send` and `claim` are the same calls with an empty key.
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// Room for a path (PATH_MAX) after a command word.
const MAX_COMMAND: u64 = 4200;

/// `<crate name>.sock` in the runtime directory (`<crate name>-<key>.sock` with a key). None without `XDG_RUNTIME_DIR`:
/// a shared directory such as `/tmp` would let other users block the socket or send commands to it. None too for a key
/// that is not a plain file name, so a key can never point outside the directory.
fn socket_path(key: &str) -> Option<PathBuf> {
    if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let name = if key.is_empty() {
        format!("{}.sock", env!("CARGO_PKG_NAME"))
    } else {
        format!("{}-{key}.sock", env!("CARGO_PKG_NAME"))
    };
    // Every `flatpak run` gets its own sandbox, and only this per-app directory is shared between them
    // (the rest of the runtime dir is a private tmpfs).
    Some(match std::env::var("FLATPAK_ID") {
        Ok(app) => dir.join("app").join(app).join(name),
        Err(_) => dir.join(name),
    })
}

/// Send `command` to a running instance. Returns false if none is listening.
#[allow(dead_code)] // an app that runs one instance per key uses only the keyed calls
pub fn send(command: &str) -> bool {
    send_keyed("", command)
}

/// `send` to the instance that owns `key`.
#[allow(dead_code)] // only the apps with one instance per key call it
pub fn send_keyed(key: &str, command: &str) -> bool {
    socket_path(key).is_some_and(|path| send_to(&path, command))
}

fn send_to(path: &Path, command: &str) -> bool {
    match UnixStream::connect(path) {
        Ok(mut stream) => stream.write_all(format!("{command}\n").as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// Become the running instance. `on_command` is called on a background thread for each command.
/// Returns true when another instance already owns the socket (two starts can race past `send`): `command` has been
/// forwarded to it and the caller must just return. Any other failure is logged and false is returned, so the app
/// still starts (a second copy is then possible, but an app that works beats one that never shows).
#[allow(dead_code)] // an app that runs one instance per key uses only the keyed calls
pub fn claim(command: &str, on_command: impl Fn(String) + Send + 'static) -> bool {
    claim_keyed("", command, on_command)
}

/// `claim` the instance for `key`.
#[allow(dead_code)] // only the apps with one instance per key call it
pub fn claim_keyed(key: &str, command: &str, on_command: impl Fn(String) + Send + 'static) -> bool {
    let started = socket_path(key)
        .ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is not set or the key is not a plain name"))
        .and_then(|path| listen_at(&path, on_command));
    match started {
        Ok(()) => false,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            send_keyed(key, command);
            true
        }
        Err(e) => {
            eprintln!("single-instance socket unavailable ({e}); running without single-instance mode");
            false
        }
    }
}

fn listen_at(path: &Path, on_command: impl Fn(String) + Send + 'static) -> std::io::Result<()> {
    // Held until the bind is settled: without it, a second start could delete the socket a first one just bound.
    let lock = std::fs::File::create(path.with_extension("lock"))?;
    lock.lock()?;
    let listener = match UnixListener::bind(path) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Err(e);
            }
            // Nobody answers: stale socket from a crashed run. If another start removes and binds
            // it first, this bind fails with AddrInUse too, and the caller forwards as above.
            let _ = std::fs::remove_file(path);
            UnixListener::bind(path)?
        }
        other => other?,
    };
    drop(lock);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // One slow or silent client must not block the others (a hung `--toggle` is useless);
            // commands are short (a word, maybe a path), so cap the length and the total time too: a timeout per
            // read alone lets a client that drips one byte at a time hold this thread for minutes.
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let end = Instant::now() + Duration::from_secs(1);
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 512]);
            let complete = loop {
                if buf.len() as u64 >= MAX_COMMAND || Instant::now() >= end {
                    break false;
                }
                match stream.read(&mut chunk) {
                    Ok(0) => break true,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.contains(&b'\n') {
                            break true;
                        }
                    }
                    Err(_) => break false,
                }
            };
            let line = String::from_utf8(buf).unwrap_or_default();
            // Not trimmed: the end of `open <path>` may be a space that belongs to the file's name.
            let command = line.lines().next().unwrap_or("");
            // A start's liveness probe connects and sends nothing: an empty command, dropped here.
            if complete && !command.is_empty() {
                on_command(command.to_string());
            }
        }
    });
    Ok(())
}

/// Brings a plain window back in front of the others: un-minimize, show, and ask the window manager for focus.
/// The popups (FastClipboard, FastMoji) have their own focus handling and never call it.
#[allow(dead_code)]
pub fn raise(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.set_minimized(false);
    let _ = window.show();
    window.with_winit_window(|w| w.focus_window());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_socket(name: &str) -> PathBuf {
        let app = env!("CARGO_PKG_NAME");
        let dir = std::env::temp_dir().join(format!("{app}-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{app}.sock"))
    }

    #[test]
    fn second_listener_is_refused_and_commands_reach_the_first() {
        let path = temp_socket("busy");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        let second = listen_at(&path, |_| {});
        assert_eq!(second.unwrap_err().kind(), ErrorKind::AddrInUse);
        assert!(send_to(&path, "toggle"));
        // The second start's probe sent nothing, so the first command seen is the real one.
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "toggle");
    }

    #[test]
    fn simultaneous_starts_after_a_crash_leave_one_live_instance() {
        let path = temp_socket("race");
        drop(UnixListener::bind(&path).unwrap()); // stale file
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let starts: Vec<_> = (0..8)
            .map(|_| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    listen_at(&path, |_| {})
                })
            })
            .collect();
        let results: Vec<_> = starts.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
        assert!(
            results.iter().flatten().count() == 1 && send_to(&path, "show"),
            "the winner must stay reachable"
        );
    }

    #[test]
    fn a_command_keeps_the_spaces_at_the_end_of_a_path() {
        let path = temp_socket("spaces");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        assert!(send_to(&path, "open /x/a.txt "));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "open /x/a.txt ");
    }

    #[test]
    fn a_key_names_its_own_socket_and_cannot_leave_the_runtime_directory() {
        // The environment is shared by the tests of the process, so only the name is checked here.
        let name = |key: &str| socket_path(key).map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
        if std::env::var_os("XDG_RUNTIME_DIR").is_some() {
            let app = env!("CARGO_PKG_NAME");
            assert_eq!(name(""), Some(format!("{app}.sock")));
            assert_eq!(name("ab12"), Some(format!("{app}-ab12.sock")));
        }
        for bad in ["../x", "a/b", "a.b", "a b", "é"] {
            assert_eq!(socket_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn instances_with_different_keys_do_not_hear_each_other() {
        let (a, b) = (temp_socket("key-a"), temp_socket("key-b"));
        let (tx, rx) = mpsc::channel();
        listen_at(&a, move |c| tx.send(c).unwrap()).unwrap();
        listen_at(&b, |_| {}).unwrap();
        assert!(send_to(&a, "show"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "show");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn stale_socket_file_is_replaced() {
        let path = temp_socket("stale");
        drop(UnixListener::bind(&path).unwrap()); // a crashed run leaves the file behind
        assert!(!send_to(&path, "show"), "nobody listens on a stale socket");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        assert!(send_to(&path, "show"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "show");
    }
}
