//! `kestrel --portal`: an xdg-desktop-portal backend for `org.freedesktop.impl.portal.FileChooser`,
//! so file dialogs in Firefox and other apps open Kestrel. Each request runs
//! `kestrel --pick ...` as a child process and reads the chosen paths from its stdout.

use crate::picker::{self, Filter, Kind, Request};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.kestrel";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

enum RunningState {
    Starting {
        cancelled: bool,
    },
    Running {
        pid: u32,
        pidfd: Option<std::os::fd::OwnedFd>,
    },
}

/// Pickers in flight: request handle -> state, so `Request.Close` can cancel them safely.
fn running() -> &'static Mutex<HashMap<String, RunningState>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, RunningState>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

fn open_pidfd(pid: u32) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let pid = libc::pid_t::try_from(pid).ok()?;
    if pid <= 0 {
        return None;
    }
    // SAFETY: `SYS_pidfd_open` takes a pid and flags; returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `pidfd_open` succeeded, so `fd` is an open descriptor owned by us.
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn send_sigterm(pid: u32, pidfd: Option<&std::os::fd::OwnedFd>) {
    use std::os::fd::AsRawFd;
    if let Some(fd) = pidfd {
        // SAFETY: `fd` is a valid pidfd; null siginfo uses default kernel info.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            );
        }
    } else if let Ok(p) = libc::pid_t::try_from(pid)
        && p > 0
    {
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(p, libc::SIGTERM) };
    }
}

type Results = HashMap<String, OwnedValue>;

struct RequestObj {
    handle: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestObj {
    fn close(&self) {
        let mut map = running().lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(&self.handle) {
            Some(RunningState::Starting { cancelled }) => *cancelled = true,
            Some(RunningState::Running { pid, pidfd }) => {
                send_sigterm(*pid, pidfd.as_ref());
                map.remove(&self.handle);
            }
            None => {}
        }
    }
}

struct FileChooser;

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    async fn open_file(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, Results) {
        let kind = if flag(&options, "directory") {
            Kind::Folder
        } else {
            Kind::Open
        };
        let req = request(kind, title, &options, app_id, parent_window);
        serve(conn, handle, req).await
    }

    async fn save_file(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, Results) {
        let req = request(Kind::Save, title, &options, app_id, parent_window);
        serve(conn, handle, req).await
    }
}

fn flag(options: &HashMap<String, OwnedValue>, key: &str) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(&**v).ok())
        .unwrap_or(false)
}

fn request(
    kind: Kind,
    title: &str,
    options: &HashMap<String, OwnedValue>,
    app: &str,
    parent: &str,
) -> Request {
    let mut filters = if kind == Kind::Folder {
        Vec::new()
    } else {
        filters(options)
    };
    let filter_index = if kind == Kind::Folder {
        0
    } else if let Some(c) = current_filter(options) {
        if let Some(pos) = filters.iter().position(|f| *f == c) {
            pos
        } else {
            filters.push(c);
            filters.len() - 1
        }
    } else {
        0
    };
    let text = |key: &str| {
        options
            .get(key)
            .and_then(|v| <&str>::try_from(&**v).ok())
            .map(str::to_owned)
    };
    // `current_folder` is a NUL-terminated byte string.
    let dir = byte_path(options, "current_folder");
    let current_file = (kind == Kind::Save)
        .then(|| byte_path(options, "current_file"))
        .flatten();
    Request {
        kind,
        multiple: kind != Kind::Save && flag(options, "multiple"),
        title: title.to_owned(),
        accept_label: unescape_mnemonic(&text("accept_label").unwrap_or_default()),
        dir: current_file
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or(dir)
            .filter(|d| d.is_dir()),
        name: current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| text("current_name"))
            .unwrap_or_default(),
        filters,
        filter_index,
        parent: parent.to_owned(),
        app: app.to_owned(),
        nul: true,
    }
}

/// Strips GTK mnemonic underscores while preserving escaped `__` as a literal `_`.
fn unescape_mnemonic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(c);
        }
    }
    out
}

type RawFilter = (String, Vec<(u32, String)>);

fn filters(options: &HashMap<String, OwnedValue>) -> Vec<Filter> {
    let Some(v) = options.get("filters") else {
        return Vec::new();
    };
    let Some(raw) = (**v)
        .try_clone()
        .ok()
        .and_then(|v| <Vec<RawFilter>>::try_from(v).ok())
    else {
        return Vec::new();
    };
    raw.into_iter()
        .map(|(name, rules)| Filter { name, rules })
        .collect()
}

fn current_filter(options: &HashMap<String, OwnedValue>) -> Option<Filter> {
    let v = options.get("current_filter")?;
    let (name, rules) = RawFilter::try_from((**v).try_clone().ok()?).ok()?;
    Some(Filter { name, rules })
}

fn byte_path(options: &HashMap<String, OwnedValue>, key: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let value = options.get(key)?;
    let bytes = Vec::<u8>::try_from((**value).try_clone().ok()?).ok()?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// Runs a picker and answers the portal: 0 with `uris` when something was chosen, 1 when cancelled.
async fn serve(conn: &zbus::Connection, handle: ObjectPath<'_>, req: Request) -> (u32, Results) {
    let handle = handle.to_string();
    // Register `Starting` before exporting `RequestObj` so an early `Request.Close` is not lost.
    running()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle.clone(), RunningState::Starting { cancelled: false });
    // Registered for the length of the request so the portal can cancel it.
    let _ = conn
        .object_server()
        .at(
            handle.as_str(),
            RequestObj {
                handle: handle.clone(),
            },
        )
        .await;
    let (tx, rx) = async_channel::bounded(1);
    let key = handle.clone();
    let child_req = req.clone();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(run_picker(&child_req, &key));
    });
    let (paths, filter) = rx.recv().await.unwrap_or_default();
    running()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handle);
    let _ = conn
        .object_server()
        .remove::<RequestObj, _>(handle.as_str())
        .await;

    if paths.is_empty() {
        return (1, Results::new());
    }
    let uris: Vec<String> = paths.iter().map(|p| picker::uri(p)).collect();
    let mut results = Results::new();
    if let Ok(v) = OwnedValue::try_from(Value::from(uris)) {
        results.insert("uris".into(), v);
    }
    if let Some(f) = filter.and_then(|i| req.filters.get(i)) {
        let raw: RawFilter = (f.name.clone(), f.rules.clone());
        if let Ok(v) = OwnedValue::try_from(Value::from(raw)) {
            results.insert("current_filter".into(), v);
        }
    }
    (0, results)
}

/// Returns the chosen paths and, when the picker reported one, the index of the filter in use.
fn run_picker(req: &Request, key: &str) -> (Vec<PathBuf>, Option<usize>) {
    use std::os::unix::ffi::OsStrExt;
    {
        let map = running().lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            map.get(key),
            Some(RunningState::Starting { cancelled: true }) | None
        ) {
            return (Vec::new(), None);
        }
    }
    let mut exe = std::env::current_exe().unwrap_or_else(|_| "kestrel".into());
    // After an update the running binary has been replaced on disk.
    if let Some(s) = exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        exe = s.into();
    }
    let child = Command::new(exe)
        .args(req.to_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn();
    let Ok(child) = child else {
        eprintln!("kestrel: could not start the picker");
        return (Vec::new(), None);
    };
    let pid = child.id();
    let pidfd = open_pidfd(pid);
    let early_cancel = {
        let mut map = running().lock().unwrap_or_else(|e| e.into_inner());
        match map.get(key) {
            Some(RunningState::Starting { cancelled: true }) | None => {
                map.remove(key);
                true
            }
            _ => {
                map.insert(key.to_owned(), RunningState::Running { pid, pidfd });
                false
            }
        }
    };
    if early_cancel {
        send_sigterm(pid, open_pidfd(pid).as_ref());
        let _ = child.wait_with_output();
        return (Vec::new(), None);
    }
    let out = child.wait_with_output();
    running()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
    let Ok(out) = out else {
        return (Vec::new(), None);
    };
    let mut paths = Vec::new();
    let mut filter = None;
    for chunk in out.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        if let Some(rest) = chunk.strip_prefix(b"#filter ") {
            if let Ok(s) = std::str::from_utf8(rest) {
                filter = s.trim().parse().ok();
            }
        } else if chunk.starts_with(b"/") {
            paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(chunk)));
        }
    }
    (paths, filter)
}

/// Serves the backend until the D-Bus session disconnects or the process is killed.
pub fn run() -> zbus::Result<()> {
    let conn = zbus::blocking::connection::Builder::session()?
        .name(BUS_NAME)?
        .serve_at(PORTAL_PATH, FileChooser)?
        .build()?;
    let proxy = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    let _ = proxy.receive_name_lost()?.next();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_existing_file_uses_its_parent_and_name() {
        let dir = std::env::temp_dir();
        let file = dir.join("existing.txt");
        let mut bytes = file.as_os_str().as_encoded_bytes().to_vec();
        bytes.push(0);
        let options = HashMap::from([
            (
                "current_file".into(),
                OwnedValue::try_from(Value::from(bytes)).unwrap(),
            ),
            (
                "current_name".into(),
                OwnedValue::from(zbus::zvariant::Str::from("ignored.txt")),
            ),
            (
                "accept_label".into(),
                OwnedValue::from(zbus::zvariant::Str::from("_Export")),
            ),
        ]);
        let req = request(Kind::Save, "Export file", &options, "", "");
        assert_eq!(req.dir, Some(dir));
        assert_eq!(req.name, "existing.txt");
        assert_eq!(req.accept_label, "Export");
        assert_eq!(req.title, "Export file");
    }

    #[test]
    fn folder_picker_honors_multiple_selection() {
        let options = HashMap::from([("multiple".into(), OwnedValue::from(true))]);
        assert!(request(Kind::Folder, "Folders", &options, "", "").multiple);
        assert!(!request(Kind::Save, "Save", &options, "", "").multiple);
    }

    #[test]
    fn filters_and_current_filter_are_read() {
        let images = ("Images".to_string(), vec![(0u32, "*.png".to_string())]);
        let text = ("Text".to_string(), vec![(0u32, "*.txt".to_string())]);
        let options = HashMap::from([
            (
                "filters".into(),
                OwnedValue::try_from(Value::from(vec![images.clone(), text.clone()])).unwrap(),
            ),
            (
                "current_filter".into(),
                OwnedValue::try_from(Value::from(text)).unwrap(),
            ),
        ]);
        let req = request(Kind::Open, "Open", &options, "app", "wayland:h");
        assert_eq!(req.filters.len(), 2);
        assert_eq!(req.filter_index, 1);
        assert_eq!(
            (req.app.as_str(), req.parent.as_str()),
            ("app", "wayland:h")
        );
        assert!(
            request(Kind::Folder, "F", &options, "", "")
                .filters
                .is_empty()
        );
    }
}
