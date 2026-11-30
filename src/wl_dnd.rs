//! System-wide drag and drop on Wayland, which winit doesn't provide.
//!
//! We open a second wayland-client `Connection` on winit's own `wl_display`
//! and talk to the compositor's data-device protocol directly:
//! * drag out: when an in-app drag leaves the window, `start_drag` hands the
//!   files to the compositor as `text/uri-list`, so browsers, chat apps and
//!   other file managers accept them;
//! * drag in: drops from other apps on our window arrive as `DndEvent::Drop`.
//!
//! Only the Copy action is ever offered or accepted, so no other app will
//! delete files on our behalf (or expect us to delete theirs).

use crate::util;
use eframe::egui::{self, ColorImage, Pos2};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard,
    wl_pointer, wl_pointer::WlPointer, wl_registry::WlRegistry, wl_seat::WlSeat, wl_shm,
    wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, event_created_child};
use wayland_protocols::xdg::foreign::zv2::client::{
    zxdg_imported_v2::ZxdgImportedV2, zxdg_importer_v2::ZxdgImporterV2,
};

const URI_LIST: &str = "text/uri-list";

// Prefer image bytes to browser URLs: URLs can refer to remote or blob resources,
// while Firefox can supply the actual pixels without a separate download.
fn drop_mime(mimes: &[String]) -> Option<&'static str> {
    [
        "image/jpeg",
        "image/jpg",
        "image/png",
        "image/webp",
        "image/gif",
        URI_LIST,
    ]
    .into_iter()
    .find(|mime| mimes.iter().any(|m| m == mime))
}

fn image_name(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("image.png"),
        "image/jpeg" | "image/jpg" => Some("image.jpg"),
        "image/webp" => Some("image.webp"),
        "image/gif" => Some("image.gif"),
        _ => None,
    }
}

fn is_grayscale_image(bytes: &[u8]) -> bool {
    image::load_from_memory(bytes)
        .is_ok_and(|image| matches!(image.color(), image::ColorType::L8 | image::ColorType::L16))
}

// Some sources provide a grayscale JPEG even though their PNG offer is in color.
fn color_jpeg_fallback(png: &[u8]) -> Option<Vec<u8>> {
    let color = image::load_from_memory(png).ok()?.to_rgb8();
    if !color.pixels().any(|p| p[0] != p[1] || p[1] != p[2]) {
        return None;
    }
    let mut output = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90)
        .encode_image(&color)
        .ok()?;
    Some(output)
}

const IMAGE_NAME_MIMES: [&str; 4] = [
    "application/x-moz-file-promise-dest-filename",
    "_NETSCAPE_URL",
    "text/x-moz-url",
    URI_LIST,
];

fn source_image_name(mime: &str, bytes: &[u8], image_mime: &str) -> Option<String> {
    // Mozilla's native text/x-moz-url can be UTF-16; _NETSCAPE_URL is UTF-8.
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.get(1) == Some(&0) {
        let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
        String::from_utf16(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .ok()?
    } else if bytes.starts_with(&[0xfe, 0xff]) || bytes.first() == Some(&0) {
        let bytes = bytes.strip_prefix(&[0xfe, 0xff]).unwrap_or(bytes);
        String::from_utf16(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_be_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .ok()?
    } else {
        std::str::from_utf8(bytes).ok()?.to_owned()
    };
    let name = if mime == IMAGE_NAME_MIMES[0] {
        text.trim_end_matches('\0').trim().to_owned()
    } else {
        let url = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))?;
        let rest = ["https://", "http://", "file://"]
            .into_iter()
            .find_map(|prefix| url.strip_prefix(prefix))?;
        let path = rest.find('/').map(|i| &rest[i..])?;
        let path = path.split(['?', '#']).next()?;
        crate::fsops::percent_decode(path.rsplit('/').next()?)
    };
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    // The browser may encode a JPEG source as PNG during transfer.
    let ext = Path::new(image_name(image_mime)?).extension()?.to_str()?;
    let source_ext = Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let name = if source_ext.eq_ignore_ascii_case(ext)
        || (ext == "jpg" && source_ext.eq_ignore_ascii_case("jpeg"))
    {
        name
    } else {
        Path::new(&name).with_extension(ext).to_str()?.to_owned()
    };
    (name.len() <= 255).then_some(name)
}

/// `KESTREL_DEBUG=1` traces the drag-and-drop protocol on stderr.
macro_rules! trace {
    ($($arg:tt)*) => {
        if std::env::var_os("KESTREL_DEBUG").is_some() {
            eprintln!("[dnd] {}", format!($($arg)*));
        }
    };
}

/// Whether pasted files are copied or moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipOp {
    Copy,
    Cut,
}

impl ClipOp {
    /// The file operation a paste of this kind performs.
    pub fn job_kind(self) -> crate::ops::JobKind {
        match self {
            ClipOp::Copy => crate::ops::JobKind::Copy,
            ClipOp::Cut => crate::ops::JobKind::Move,
        }
    }
}

/// What the system clipboard holds, from our point of view.
pub enum ClipRead {
    /// We set it ourselves (the app's internal clipboard is authoritative).
    Ours,
    Files {
        paths: Vec<PathBuf>,
        op: ClipOp,
    },
    /// An image (MIME type) with no file list, such as a screenshot.
    Image(String),
    Nothing,
}

const GNOME_FILES: &str = "x-special/gnome-copied-files";

pub enum DndEvent {
    /// Something from another app (or our own outgoing drag) hovers the window.
    Hover {
        pos: Pos2,
    },
    Leave,
    Drop {
        paths: Vec<PathBuf>,
        pos: Pos2,
        own: bool,
    },
    Image {
        name: String,
        bytes: Vec<u8>,
        pos: Pos2,
    },
    Error(String),
}

#[derive(Default)]
struct Shared {
    /// Serial of the last button press on our window; `start_drag` needs it.
    press_serial: Option<u32>,
    pointer_on_us: bool,
    /// Our outgoing drag is in progress.
    dragging_out: bool,
    /// Serial of the latest key or button event; `set_selection` needs one.
    input_serial: Option<u32>,
    /// Generation of the clipboard source we own, if we own the selection.
    own_selection: Option<u64>,
    /// Plain text of the clipboard source we own.
    own_text: String,
    own_files: bool,
    selection_gen: u64,
    /// The current selection (clipboard) offer from another client.
    selection: Option<WlDataOffer>,
}

struct SourceData {
    uri_list: String,
    plain: String,
    gnome: String,
    /// Clipboard sources carry their generation; drag sources don't.
    clipboard: Option<u64>,
    /// Keeps the drag icon's buffer alive for the duration of the drag.
    icon: Mutex<Option<Icon>>,
}

struct Icon {
    surface: WlSurface,
    buffer: WlBuffer,
    pool: WlShmPool,
    _fd: OwnedFd,
}

impl Icon {
    fn replace_buffer(&mut self, buffer: WlBuffer, pool: WlShmPool, fd: OwnedFd) {
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        let old_buf = std::mem::replace(&mut self.buffer, buffer);
        let old_pool = std::mem::replace(&mut self.pool, pool);
        old_buf.destroy();
        old_pool.destroy();
        self._fd = fd;
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        self.surface.destroy();
    }
}

enum DispatchTask {
    UpdateDragIcon {
        data: std::sync::Weak<SourceData>,
        image: ColorImage,
    },
    DropPrimaryDone {
        id: u64,
        result: std::io::Result<Vec<u8>>,
    },
    DropNameDone {
        id: u64,
        mime: &'static str,
        bytes: Option<Vec<u8>>,
    },
    DropPngFallbackDone {
        id: u64,
        png: Option<Vec<u8>>,
    },
}

struct PendingDrop {
    offer: WlDataOffer,
    mime: &'static str,
    mimes: Vec<String>,
    pos: Pos2,
    own: bool,
    bytes: Vec<u8>,
    source_name: Option<String>,
    remaining_name_mimes: Vec<&'static str>,
}

const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

fn wake_pipe(fd: &OwnedFd) {
    // SAFETY: writes one byte from a live stack buffer to our own open non-blocking pipe fd.
    let _ = unsafe {
        libc::write(
            std::os::fd::AsRawFd::as_raw_fd(fd),
            [1u8].as_ptr().cast(),
            1,
        )
    };
}

fn drain_pipe(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: reads into a live stack buffer from our own non-blocking pipe fd.
        let n = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n <= 0 {
            break;
        }
    }
}

#[derive(Default)]
struct OfferData {
    mimes: Mutex<Vec<String>>,
}

/// Shares the existing data device; opening another one would steal drag-and-drop.
struct ClipboardWriter {
    conn: Connection,
    qh: QueueHandle<State>,
    shared: Arc<Mutex<Shared>>,
    manager: WlDataDeviceManager,
    device: WlDataDevice,
}

impl ClipboardWriter {
    fn set_text(&self, text: &str) -> bool {
        let data = SourceData {
            uri_list: String::new(),
            plain: text.to_string(),
            gnome: String::new(),
            clipboard: None,
            icon: Mutex::new(None),
        };
        self.set_selection(data, &[])
    }

    fn set_selection(&self, mut data: SourceData, extra: &[&str]) -> bool {
        let mut shared = self.shared.lock().expect("lock poisoned");
        let Some(serial) = shared.input_serial else {
            return false;
        };
        shared.selection_gen += 1;
        let generation = shared.selection_gen;
        data.clipboard = Some(generation);
        let plain = data.plain.clone();
        let files = !data.uri_list.is_empty();
        let source = self.manager.create_data_source(&self.qh, Arc::new(data));
        for mime in extra.iter().copied().chain([
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
            "TEXT",
        ]) {
            source.offer(mime.into());
        }
        self.device.set_selection(Some(&source), serial);
        shared.own_selection = Some(generation);
        shared.own_text = plain;
        shared.own_files = files;
        drop(shared);
        self.conn.flush().is_ok()
    }
}

struct ClipboardOutput {
    writer: Option<ClipboardWriter>,
}

impl egui::Plugin for ClipboardOutput {
    fn debug_name(&self) -> &'static str {
        "Kestrel clipboard"
    }

    fn output_hook(&mut self, _ctx: &egui::Context, output: &mut egui::FullOutput) {
        // This runs after label selection's end-of-pass copy output, too.
        if let Some(writer) = &self.writer {
            route_text_output(output, |text| writer.set_text(text));
        }
    }
}

fn route_text_output(output: &mut egui::FullOutput, mut write: impl FnMut(&str) -> bool) {
    output
        .platform_output
        .commands
        .retain(|command| !matches!(command, egui::OutputCommand::CopyText(text) if write(text)));
}

pub struct WlDnd {
    ctx: egui::Context,
    conn: Connection,
    qh: QueueHandle<State>,
    shared: Arc<Mutex<Shared>>,
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    pointer: WlPointer,
    keyboard: WlKeyboard,
    surface: WlSurface,
    compositor: WlCompositor,
    shm: WlShm,
    /// xdg-foreign importer; `None` when the compositor lacks it.
    importer: Option<ZxdgImporterV2>,
    /// Keeps the parent link alive for the window lifetime.
    imported: Option<ZxdgImportedV2>,
    rx: Receiver<DndEvent>,
    task_tx: Sender<DispatchTask>,
    /// Writing to this wakes `dispatch_loop` to process `task_tx`.
    cmd_tx: Arc<OwnedFd>,
    /// Writing to this stops the dispatch thread.
    wake_tx: OwnedFd,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WlDnd {
    /// Stops the dispatch thread while the display is still alive, so its
    /// proxies aren't destroyed after winit has freed the connection.
    fn drop(&mut self) {
        // The output plugin must release its proxies before winit frees the display.
        self.ctx.plugin::<ClipboardOutput>().lock().writer = None;
        wake_pipe(&self.wake_tx);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(imported) = self.imported.take() {
            imported.destroy();
        }
        self.pointer.release();
        self.keyboard.release();
        self.device.release();
        let _ = self.conn.flush();
    }
}

/// Dispatches our event queue until `wake` becomes readable or the connection fails.
fn dispatch_loop(
    mut queue: wayland_client::EventQueue<State>,
    mut state: State,
    wake: OwnedFd,
    cmd_rx: OwnedFd,
    task_rx: Receiver<DispatchTask>,
) {
    use std::os::fd::AsRawFd;
    let qh = queue.handle();
    loop {
        drain_pipe(&cmd_rx);
        while let Ok(task) = task_rx.try_recv() {
            state.handle_task(task, &qh);
        }
        if queue.dispatch_pending(&mut state).is_err() || queue.flush().is_err() {
            break;
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cmd_rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid array of three `pollfd`s.
        if unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) } < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 {
            drop(guard);
            state.cleanup_offers();
            let _ = queue.flush();
            return; // WlDnd dropped; the display is still alive, so normal cleanup is safe.
        }
        if fds[2].revents != 0 {
            drop(guard);
            continue;
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    // The connection is broken and may already be freed: skip the proxy destructors.
    std::mem::forget(queue);
    std::mem::forget(state);
}

impl WlDnd {
    /// Hooks into winit's Wayland connection.
    ///
    /// # Safety
    /// `display` and `surface` must be the live `wl_display` / `wl_surface`
    /// pointers of our window and outlive this object.
    pub unsafe fn new(
        display: *mut c_void,
        surface: *mut c_void,
        ctx: egui::Context,
    ) -> Result<Self, String> {
        // SAFETY: the caller guarantees `display` is a live `wl_display` (see `# Safety`).
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let seat: WlSeat = globals.bind(&qh, 1..=7, ()).map_err(|e| e.to_string())?;
        let manager: WlDataDeviceManager =
            globals.bind(&qh, 3..=3, ()).map_err(|e| e.to_string())?;
        let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(|e| e.to_string())?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| e.to_string())?;
        let importer: Option<ZxdgImporterV2> = globals.bind(&qh, 1..=1, ()).ok();
        // SAFETY: the caller guarantees `surface` is a live `wl_surface` (see `# Safety`).
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }
            .map_err(|e| e.to_string())?;
        let surface = WlSurface::from_id(&conn, surface_id).map_err(|e| e.to_string())?;
        let pointer = seat.get_pointer(&qh, ());
        let keyboard = seat.get_keyboard(&qh, ());
        let device = manager.get_data_device(&seat, &qh, ());

        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = channel();
        let (task_tx, task_rx) = channel();
        let (wake_rx, wake_tx) =
            pipe(libc::O_CLOEXEC | libc::O_NONBLOCK).map_err(|e| e.to_string())?;
        let (cmd_rx, cmd_tx) =
            pipe(libc::O_CLOEXEC | libc::O_NONBLOCK).map_err(|e| e.to_string())?;
        let cmd_tx = Arc::new(cmd_tx);
        let state = State {
            our_surface: surface.id(),
            conn: conn.clone(),
            shm: shm.clone(),
            shared: shared.clone(),
            tx,
            task_tx: task_tx.clone(),
            cmd_tx: cmd_tx.clone(),
            ctx: ctx.clone(),
            offer: None,
            pos: Pos2::ZERO,
            next_drop_id: 1,
            pending_drops: std::collections::HashMap::new(),
        };
        let thread = std::thread::Builder::new()
            .name("wayland-dnd".into())
            .spawn(move || dispatch_loop(queue, state, wake_rx, cmd_rx, task_rx))
            .map_err(|e| e.to_string())?;
        conn.flush().map_err(|e| e.to_string())?;
        let wl = Self {
            ctx,
            conn,
            qh,
            shared,
            manager,
            device,
            pointer,
            keyboard,
            surface,
            compositor,
            shm,
            importer,
            imported: None,
            rx,
            task_tx,
            cmd_tx,
            wake_tx,
            thread: Some(thread),
        };
        wl.ctx.add_plugin(ClipboardOutput {
            writer: Some(wl.clipboard_writer()),
        });
        Ok(wl)
    }

    /// Makes our window a child of the foreign toplevel named by an xdg-foreign `handle`.
    /// No-op when the compositor lacks xdg-foreign.
    pub fn set_parent(&mut self, handle: &str) {
        let Some(importer) = &self.importer else {
            return;
        };
        if let Some(old) = self.imported.take() {
            old.destroy();
        }
        let imported = importer.import_toplevel(handle.to_owned(), &self.qh, ());
        imported.set_parent_of(&self.surface);
        self.imported = Some(imported);
        let _ = self.conn.flush();
    }

    pub fn poll(&self) -> Vec<DndEvent> {
        self.rx.try_iter().collect()
    }

    pub fn dragging_out(&self) -> bool {
        self.shared.lock().expect("lock poisoned").dragging_out
    }

    /// Hands `paths` to the compositor as a system drag. Must be called while
    /// the mouse button that started the drag is still held.
    pub fn start_drag(&self, paths: &[PathBuf]) -> bool {
        let mut shared = self.shared.lock().expect("lock poisoned");
        trace!(
            "start_drag {} paths, serial {:?}, on_us {}",
            paths.len(),
            shared.press_serial,
            shared.pointer_on_us
        );
        let Some(serial) = shared.press_serial else {
            return false;
        };
        if paths.is_empty() || shared.dragging_out {
            return false;
        }
        let data = Arc::new(source_data(paths, ClipOp::Copy, None));
        let source = self.manager.create_data_source(&self.qh, data.clone());
        for mime in [
            URI_LIST,
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
        ] {
            source.offer(mime.into());
        }
        source.set_actions(DndAction::Copy);
        let icon = self.make_icon(&drag_icon(paths));
        self.device.start_drag(
            Some(&source),
            &self.surface,
            icon.as_ref().map(|i| &i.surface),
            serial,
        );
        if let Some(icon) = icon {
            icon.surface.commit();
            *data.icon.lock().expect("lock poisoned") = Some(icon);
        }
        shared.dragging_out = true;
        drop(shared);
        let _ = self.conn.flush();

        // Swap in a real thumbnail for images once it's rendered. Keep all Wayland proxy
        // calls on the joined dispatch thread so closing the window can't UAF `wl_display`.
        let renderer = paths.first().and_then(|p| {
            let ext = p.extension()?.to_string_lossy().to_lowercase();
            crate::thumbs::renderer_for(&ext).filter(|_| paths.len() == 1)
        });
        if let Some(r) = renderer {
            let path = paths[0].clone();
            let weak = Arc::downgrade(&data);
            let task_tx = self.task_tx.clone();
            let cmd_tx = self.cmd_tx.clone();
            std::thread::spawn(move || {
                let Ok(rendered) = crate::thumbs::render(&path, r, 96) else {
                    return;
                };
                if task_tx
                    .send(DispatchTask::UpdateDragIcon {
                        data: weak,
                        image: rendered.image,
                    })
                    .is_ok()
                {
                    wake_pipe(&cmd_tx);
                }
            });
        }
        true
    }

    /// Puts files on the system clipboard, in the formats file managers and browsers read.
    pub fn set_clipboard_files(&self, paths: &[PathBuf], op: ClipOp) -> bool {
        self.set_selection(source_data(paths, op, None), &[URI_LIST, GNOME_FILES])
    }

    pub fn set_clipboard_text(&self, text: &str) -> bool {
        self.clipboard_writer().set_text(text)
    }

    fn clipboard_writer(&self) -> ClipboardWriter {
        ClipboardWriter {
            conn: self.conn.clone(),
            qh: self.qh.clone(),
            shared: self.shared.clone(),
            manager: self.manager.clone(),
            device: self.device.clone(),
        }
    }

    fn set_selection(&self, data: SourceData, extra: &[&str]) -> bool {
        self.clipboard_writer().set_selection(data, extra)
    }

    /// Reads text from the clipboard. egui-winit's own clipboard is X11-only here
    /// (smithay-clipboard is patched out), so text pastes come from our data device.
    pub fn read_clipboard_text(&self) -> Option<String> {
        let offer = {
            let shared = self.shared.lock().expect("lock poisoned");
            if shared.own_selection.is_some() {
                trace!("paste text: ours");
                return Some(shared.own_text.clone());
            }
            trace!("paste text: offer {:?}", shared.selection.is_some());
            shared.selection.clone()?
        };
        let mimes = offer
            .data::<OfferData>()
            .map(|d| d.mimes.lock().expect("lock poisoned").clone())
            .unwrap_or_default();
        let mime = [
            "text/plain;charset=utf-8",
            "UTF8_STRING",
            "text/plain",
            "STRING",
            "TEXT",
        ]
        .into_iter()
        .find(|m| mimes.iter().any(|x| x == m));
        trace!("paste text: mimes {mimes:?} -> {mime:?}");
        let text = receive(&self.conn, &offer, mime?);
        trace!("paste text: got {:?}", text.as_ref().map(|t| t.len()));
        text
    }

    /// Reads files from the clipboard (blocks briefly while the owner sends them).
    pub fn read_clipboard(&self) -> ClipRead {
        let offer = {
            let shared = self.shared.lock().expect("lock poisoned");
            if shared.own_selection.is_some() {
                if shared.own_files {
                    return ClipRead::Ours;
                }
                let paths = crate::app::parse_path_list(&shared.own_text);
                return if paths.is_empty() {
                    ClipRead::Nothing
                } else {
                    ClipRead::Files {
                        paths,
                        op: ClipOp::Copy,
                    }
                };
            }
            match &shared.selection {
                Some(o) => o.clone(),
                None => return ClipRead::Nothing,
            }
        };
        let mimes = offer
            .data::<OfferData>()
            .map(|d| d.mimes.lock().expect("lock poisoned").clone())
            .unwrap_or_default();
        if ![GNOME_FILES, URI_LIST]
            .iter()
            .any(|m| mimes.iter().any(|x| x == m))
            && let Some((mime, _)) = crate::ops::CLIPBOARD_IMAGES
                .iter()
                .find(|(m, _)| mimes.iter().any(|x| x == m))
        {
            return ClipRead::Image(mime.to_string());
        }
        let pick = [
            GNOME_FILES,
            URI_LIST,
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
        ]
        .into_iter()
        .find(|m| mimes.iter().any(|x| x == m));
        let Some(mime) = pick else {
            return ClipRead::Nothing;
        };
        let Some(text) = receive(&self.conn, &offer, mime) else {
            return ClipRead::Nothing;
        };
        let (paths, op) = match mime {
            GNOME_FILES => {
                let mut lines = text.lines();
                let op = if lines.next() == Some("cut") {
                    ClipOp::Cut
                } else {
                    ClipOp::Copy
                };
                (parse_uri_list(&lines.collect::<Vec<_>>().join("\n")), op)
            }
            URI_LIST => (parse_uri_list(&text), ClipOp::Copy),
            _ => (crate::app::parse_path_list(&text), ClipOp::Copy),
        };
        if paths.is_empty() {
            ClipRead::Nothing
        } else {
            ClipRead::Files { paths, op }
        }
    }

    fn make_icon(&self, img: &ColorImage) -> Option<Icon> {
        let (buffer, pool, fd) = shm_buffer(&self.shm, &self.qh, img)?;
        let surface = self.compositor.create_surface(&self.qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        Some(Icon {
            surface,
            buffer,
            pool,
            _fd: fd,
        })
    }
}

fn source_data(paths: &[PathBuf], op: ClipOp, clipboard: Option<u64>) -> SourceData {
    let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
    SourceData {
        uri_list: uris.iter().map(|u| format!("{u}\r\n")).collect(),
        plain: paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        gnome: format!(
            "{}\n{}",
            if op == ClipOp::Cut { "cut" } else { "copy" },
            uris.join("\n")
        ),
        clipboard,
        icon: Mutex::new(None),
    }
}

/// Creates a pipe with the given `pipe2` flags, returning (read end, write end).
fn pipe(flags: libc::c_int) -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors `pipe2` writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `pipe2` succeeded, so both descriptors are open and exclusively ours.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Asks the offer's owner for `mime` and reads it, giving up after a second.
fn receive(conn: &Connection, offer: &WlDataOffer, mime: &str) -> Option<String> {
    receive_bytes(conn, offer, mime).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn receive_bytes(conn: &Connection, offer: &WlDataOffer, mime: &str) -> Option<Vec<u8>> {
    receive_bytes_with_timeout(
        conn,
        offer,
        mime,
        std::time::Duration::from_secs(1),
        MAX_TEXT_BYTES,
    )
}

fn receive_bytes_with_timeout(
    conn: &Connection,
    offer: &WlDataOffer,
    mime: &str,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let (read, write) = pipe(libc::O_CLOEXEC).ok()?;
    offer.receive(mime.into(), write.as_fd());
    drop(write);
    conn.flush().ok()?;
    read_pipe_bounded(read, timeout, max_bytes).ok()
}

/// Reads from a Wayland data pipe with a deadline, byte cap, and `EINTR` retry.
fn read_pipe_bounded(
    read: OwnedFd,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::from(read);
    let mut out = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 8192];
    loop {
        let left = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        if left == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for data",
            ));
        }
        let mut pfd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(&file),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, left) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for data",
            ));
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::FileTooLarge,
                        "dropped data exceeds size limit",
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Writes `bytes` to a Wayland data pipe with a timeout so a non-reading peer can't leak a thread.
fn write_pipe_with_timeout(fd: OwnedFd, bytes: &[u8], timeout: std::time::Duration) {
    use std::os::fd::AsRawFd;
    // SAFETY: `fd` is an open file descriptor owned by us.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut file = std::fs::File::from(fd);
    let deadline = std::time::Instant::now() + timeout;
    let mut pos = 0;
    while pos < bytes.len() {
        let left = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        if left == 0 {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, left) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            break;
        }
        match file.write(&bytes[pos..]) {
            Ok(0) => break,
            Ok(n) => pos += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }
}

/// Copies an image into a shared-memory buffer (ARGB8888, premultiplied).
fn shm_buffer(
    shm: &WlShm,
    qh: &QueueHandle<State>,
    img: &ColorImage,
) -> Option<(WlBuffer, WlShmPool, OwnedFd)> {
    let [w, h] = img.size;
    if w == 0 || h == 0 {
        return None;
    }
    let stride = w.checked_mul(4)?;
    let size = stride.checked_mul(h)?;
    let w_i32 = i32::try_from(w).ok()?;
    let h_i32 = i32::try_from(h).ok()?;
    let stride_i32 = i32::try_from(stride).ok()?;
    let size_i32 = i32::try_from(size).ok()?;
    // SAFETY: the name is a NUL-terminated C string literal.
    let fd = unsafe { libc::memfd_create(c"kestrel-drag-icon".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `memfd_create` succeeded, so `fd` is open and exclusively ours.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let mut bytes = Vec::with_capacity(size);
    for px in &img.pixels {
        // Color32 is premultiplied RGBA; Wayland wants little-endian ARGB, i.e. BGRA bytes.
        let [r, g, b, a] = px.to_array();
        bytes.extend_from_slice(&[b, g, r, a]);
    }
    file.write_all(&bytes).ok()?;
    let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        w_i32,
        h_i32,
        stride_i32,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    Some((buffer, pool, OwnedFd::from(file)))
}

/// A simple file/folder pictogram with a count badge, drawn without a renderer.
fn drag_icon(paths: &[PathBuf]) -> ColorImage {
    const S: usize = 64;
    let mut img = ColorImage::filled([S, S], egui::Color32::TRANSPARENT);
    let first = &paths[0];
    let is_dir = first.is_dir();
    let ext = first
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let color = crate::theme::category_color(util::category(&ext, is_dir));
    if is_dir {
        fill_rect(&mut img, 8, 14, 24, 8, color.gamma_multiply(0.75));
        fill_rect(&mut img, 8, 20, 48, 34, color);
    } else {
        fill_rect(&mut img, 14, 6, 36, 50, color.gamma_multiply(0.3));
        fill_rect(&mut img, 14, 44, 36, 12, color);
    }
    if paths.len() > 1 {
        // Badge dots: one per item, up to five.
        for i in 0..paths.len().min(5) {
            fill_circle(
                &mut img,
                54.0 - i as f32 * 9.0,
                9.0,
                4.5,
                crate::theme::pal().accent,
            );
        }
    }
    img
}

fn fill_rect(img: &mut ColorImage, x: usize, y: usize, w: usize, h: usize, c: egui::Color32) {
    let width = img.size[0];
    for yy in y..(y + h).min(img.size[1]) {
        for xx in x..(x + w).min(width) {
            img.pixels[yy * width + xx] = c;
        }
    }
}

fn fill_circle(img: &mut ColorImage, cx: f32, cy: f32, r: f32, c: egui::Color32) {
    let width = img.size[0];
    for y in 0..img.size[1] {
        for x in 0..width {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            if d <= r {
                img.pixels[y * width + x] = c;
            }
        }
    }
}

pub fn file_uri(p: &Path) -> String {
    crate::util::file_uri(p)
}

fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        // `file:///path` or `file://host/path`: drop an optional host part, require a leading `/`.
        .filter_map(|rest| {
            if rest.starts_with('/') {
                Some(rest)
            } else {
                rest.find('/').map(|i| &rest[i..])
            }
        })
        .map(|p| PathBuf::from(std::ffi::OsString::from_vec(percent_decode_bytes(p))))
        .collect()
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- event handling

struct State {
    our_surface: ObjectId,
    conn: Connection,
    shm: WlShm,
    shared: Arc<Mutex<Shared>>,
    tx: Sender<DndEvent>,
    task_tx: Sender<DispatchTask>,
    cmd_tx: Arc<OwnedFd>,
    ctx: egui::Context,
    offer: Option<(WlDataOffer, &'static str)>,
    pos: Pos2,
    next_drop_id: u64,
    pending_drops: std::collections::HashMap<u64, PendingDrop>,
}

impl State {
    fn emit(&self, ev: DndEvent) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint();
    }

    fn cleanup_offers(&mut self) {
        if let Some((offer, _)) = self.offer.take() {
            offer.destroy();
        }
        for (_, drop) in self.pending_drops.drain() {
            drop.offer.destroy();
        }
        if let Some(sel) = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .selection
            .take()
        {
            sel.destroy();
        }
    }

    fn handle_task(&mut self, task: DispatchTask, qh: &QueueHandle<State>) {
        match task {
            DispatchTask::UpdateDragIcon { data, image } => {
                let Some(data) = data.upgrade() else { return };
                let mut slot = data.icon.lock().unwrap_or_else(|e| e.into_inner());
                let Some(icon) = slot.as_mut() else { return };
                if let Some((buffer, pool, fd)) = shm_buffer(&self.shm, qh, &image) {
                    icon.replace_buffer(buffer, pool, fd);
                    let _ = self.conn.flush();
                }
            }
            DispatchTask::DropPrimaryDone { id, result } => {
                let Some(mut pending) = self.pending_drops.remove(&id) else {
                    return;
                };
                match result {
                    Err(e) => {
                        pending.offer.finish();
                        pending.offer.destroy();
                        let _ = self.conn.flush();
                        self.emit(DndEvent::Error(format!(
                            "Could not receive dropped image or files: {e}"
                        )));
                    }
                    Ok(bytes) if bytes.is_empty() => {
                        pending.offer.finish();
                        pending.offer.destroy();
                        let _ = self.conn.flush();
                        self.emit(DndEvent::Error("The source sent no image or files".into()));
                    }
                    Ok(bytes) => {
                        pending.bytes = bytes;
                        if image_name(pending.mime).is_some() {
                            pending.remaining_name_mimes = IMAGE_NAME_MIMES
                                .into_iter()
                                .filter(|m| pending.mimes.iter().any(|offered| offered == m))
                                .collect();
                        }
                        self.advance_drop(id, pending);
                    }
                }
            }
            DispatchTask::DropNameDone { id, mime, bytes } => {
                let Some(mut pending) = self.pending_drops.remove(&id) else {
                    return;
                };
                if let Some(metadata) = bytes
                    && let Some(name) = source_image_name(mime, &metadata, pending.mime)
                {
                    pending.source_name = Some(name);
                    pending.remaining_name_mimes.clear();
                }
                self.advance_drop(id, pending);
            }
            DispatchTask::DropPngFallbackDone { id, png } => {
                let Some(mut pending) = self.pending_drops.remove(&id) else {
                    return;
                };
                if let Some(png) = png
                    && let Some(color_jpeg) = color_jpeg_fallback(&png)
                {
                    pending.bytes = color_jpeg;
                }
                self.finish_drop(pending);
            }
        }
    }

    fn advance_drop(&mut self, id: u64, mut pending: PendingDrop) {
        if !pending.remaining_name_mimes.is_empty() {
            let name_mime = pending.remaining_name_mimes.remove(0);
            if let Ok((read, write)) = pipe(libc::O_CLOEXEC) {
                pending.offer.receive(name_mime.into(), write.as_fd());
                drop(write);
                let _ = self.conn.flush();
                let task_tx = self.task_tx.clone();
                let cmd_tx = self.cmd_tx.clone();
                self.pending_drops.insert(id, pending);
                std::thread::spawn(move || {
                    let bytes =
                        read_pipe_bounded(read, std::time::Duration::from_secs(1), MAX_TEXT_BYTES)
                            .ok();
                    if task_tx
                        .send(DispatchTask::DropNameDone {
                            id,
                            mime: name_mime,
                            bytes,
                        })
                        .is_ok()
                    {
                        wake_pipe(&cmd_tx);
                    }
                });
                return;
            }
        }
        if matches!(pending.mime, "image/jpeg" | "image/jpg")
            && pending.mimes.iter().any(|m| m == "image/png")
            && is_grayscale_image(&pending.bytes)
            && let Ok((read, write)) = pipe(libc::O_CLOEXEC)
        {
            pending.offer.receive("image/png".into(), write.as_fd());
            drop(write);
            let _ = self.conn.flush();
            let task_tx = self.task_tx.clone();
            let cmd_tx = self.cmd_tx.clone();
            self.pending_drops.insert(id, pending);
            std::thread::spawn(move || {
                let png =
                    read_pipe_bounded(read, std::time::Duration::from_secs(10), MAX_IMAGE_BYTES)
                        .ok();
                if task_tx
                    .send(DispatchTask::DropPngFallbackDone { id, png })
                    .is_ok()
                {
                    wake_pipe(&cmd_tx);
                }
            });
            return;
        }
        self.finish_drop(pending);
    }

    fn finish_drop(&self, pending: PendingDrop) {
        pending.offer.finish();
        pending.offer.destroy();
        let _ = self.conn.flush();
        let event = match image_name(pending.mime) {
            Some(name) => DndEvent::Image {
                name: pending.source_name.unwrap_or_else(|| name.into()),
                bytes: pending.bytes,
                pos: pending.pos,
            },
            None => {
                let paths = parse_uri_list(&String::from_utf8_lossy(&pending.bytes));
                if paths.is_empty() {
                    DndEvent::Error("The drop contains no local files or image data".into())
                } else {
                    DndEvent::Drop {
                        paths,
                        pos: pending.pos,
                        own: pending.own,
                    }
                }
            }
        };
        self.emit(event);
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(
    WlSeat,
    WlDataDeviceManager,
    WlCompositor,
    WlSurface,
    WlShm,
    WlShmPool,
    WlBuffer,
    ZxdgImporterV2,
    ZxdgImportedV2
);

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().expect("lock poisoned");
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                shared.pointer_on_us = surface.id() == state.our_surface;
                trace!("pointer enter, ours: {}", shared.pointer_on_us);
            }
            wl_pointer::Event::Leave { .. } => shared.pointer_on_us = false,
            wl_pointer::Event::Button {
                serial,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if shared.pointer_on_us => {
                trace!("press serial {serial}");
                shared.press_serial = Some(serial);
                shared.input_serial = Some(serial);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let serial = match event {
            wl_keyboard::Event::Enter { serial, .. } | wl_keyboard::Event::Key { serial, .. } => {
                serial
            }
            _ => return, // the keymap fd is closed when dropped
        };
        state.shared.lock().expect("lock poisoned").input_serial = Some(serial);
    }
}

impl Dispatch<WlDataSource, Arc<SourceData>> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        data: &Arc<SourceData>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                trace!("source send {mime_type}");
                let bytes = match mime_type.as_str() {
                    URI_LIST => data.uri_list.clone(),
                    GNOME_FILES => data.gnome.clone(),
                    _ => data.plain.clone(),
                };
                // A pipe holds ~64 KiB; write off-thread with a timeout so a slow/stalled reader
                // can't stall dispatch or leak a thread forever.
                std::thread::spawn(move || {
                    write_pipe_with_timeout(
                        fd,
                        bytes.as_bytes(),
                        std::time::Duration::from_secs(5),
                    );
                });
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                trace!("source ended: {event:?}");
                source.destroy();
                let mut shared = state.shared.lock().expect("lock poisoned");
                match data.clipboard {
                    // Another client took the clipboard.
                    Some(generation) if shared.own_selection == Some(generation) => {
                        shared.own_selection = None
                    }
                    Some(_) => {}
                    None => {
                        data.icon.lock().expect("lock poisoned").take();
                        shared.dragging_out = false;
                    }
                }
                state.ctx.request_repaint();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                trace!(
                    "device enter ours={} offer={}",
                    surface.id() == state.our_surface,
                    id.is_some()
                );
                if let Some((old, _)) = state.offer.take() {
                    old.destroy();
                }
                if surface.id() != state.our_surface {
                    if let Some(offer) = id {
                        offer.destroy();
                    }
                    return;
                }
                let Some(offer) = id else { return };
                let mimes = offer
                    .data::<OfferData>()
                    .map(|d| d.mimes.lock().expect("lock poisoned").clone())
                    .unwrap_or_default();
                let mime = drop_mime(&mimes);
                trace!("drop formats {mimes:?}, accepting {mime:?}");
                if let Some(mime) = mime {
                    offer.accept(serial, Some(mime.into()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    state.pos = Pos2::new(x as f32, y as f32);
                    state.emit(DndEvent::Hover { pos: state.pos });
                    state.offer = Some((offer, mime));
                } else {
                    offer.accept(serial, None);
                    offer.destroy();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if state.offer.is_some() {
                    state.pos = Pos2::new(x as f32, y as f32);
                    state.emit(DndEvent::Hover { pos: state.pos });
                }
            }
            wl_data_device::Event::Leave => {
                if let Some((offer, _)) = state.offer.take() {
                    offer.destroy();
                }
                state.emit(DndEvent::Leave);
            }
            wl_data_device::Event::Selection { id } => {
                let mut shared = state.shared.lock().expect("lock poisoned");
                if let Some(old) = std::mem::replace(&mut shared.selection, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Drop => {
                trace!("device drop, offer={}", state.offer.is_some());
                let Some((offer, mime)) = state.offer.take() else {
                    return;
                };
                state.emit(DndEvent::Leave);
                let Ok((read, write)) = pipe(libc::O_CLOEXEC) else {
                    offer.destroy();
                    return;
                };
                offer.receive(mime.into(), write.as_fd());
                drop(write); // libwayland dup'd it when marshalling
                let _ = conn.flush();
                let mimes = offer
                    .data::<OfferData>()
                    .map(|d| d.mimes.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    .unwrap_or_default();
                let own = state
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .dragging_out;
                let id = state.next_drop_id;
                state.next_drop_id += 1;
                state.pending_drops.insert(
                    id,
                    PendingDrop {
                        offer,
                        mime,
                        mimes,
                        pos: state.pos,
                        own,
                        bytes: Vec::new(),
                        source_name: None,
                        remaining_name_mimes: Vec::new(),
                    },
                );
                let max_bytes = if image_name(mime).is_some() {
                    MAX_IMAGE_BYTES
                } else {
                    MAX_TEXT_BYTES
                };
                let task_tx = state.task_tx.clone();
                let cmd_tx = state.cmd_tx.clone();
                std::thread::spawn(move || {
                    let result =
                        read_pipe_bounded(read, std::time::Duration::from_secs(10), max_bytes);
                    if task_tx
                        .send(DispatchTask::DropPrimaryDone { id, result })
                        .is_ok()
                    {
                        wake_pipe(&cmd_tx);
                    }
                });
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<WlDataOffer, OfferData> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            data.mimes.lock().expect("lock poisoned").push(mime_type);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_names_come_from_source_urls_and_match_transferred_format() {
        assert_eq!(
            source_image_name(
                "_NETSCAPE_URL",
                b"https://example.com/photos/Red%20fox.jpg?size=large#image\nPage title",
                "image/png"
            ),
            Some("Red fox.png".into())
        );
        assert_eq!(
            source_image_name(
                URI_LIST,
                "# comment\r\nfile:///tmp/Лиса.png\r\n".as_bytes(),
                "image/png"
            ),
            Some("Лиса.png".into())
        );
        assert_eq!(
            source_image_name(IMAGE_NAME_MIMES[0], b"original.jpeg", "image/jpeg"),
            Some("original.jpeg".into())
        );
        assert_eq!(
            source_image_name(
                "_NETSCAPE_URL",
                b"https://example.com/render?filename=fox.jpg",
                "image/png"
            ),
            Some("render.png".into())
        );
        let utf16: Vec<u8> = "https://example.com/Лиса.jpg\nImage title"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            source_image_name("text/x-moz-url", &utf16, "image/png"),
            Some("Лиса.png".into())
        );
    }

    #[test]
    fn unsafe_or_missing_source_names_use_the_default() {
        for url in [
            "https://example.com/",
            "https://example.com",
            "blob:https://example.com/uuid",
            "data:image/png;base64,abc",
            "https://example.com/%2e%2e",
            "https://example.com/a%2Fb.png",
            "https://example.com/a%5Cb.png",
            "https://example.com/a%00b.png",
            "https://example.com/a%0Ab.png",
        ] {
            assert_eq!(
                source_image_name(URI_LIST, url.as_bytes(), "image/png"),
                None,
                "{url}"
            );
        }
        for name in ["../outside.png", "..", "", "a/b.png"] {
            assert_eq!(
                source_image_name(IMAGE_NAME_MIMES[0], name.as_bytes(), "image/png"),
                None
            );
        }
    }

    #[test]
    fn browser_images_prefer_binary_data_and_file_drags_keep_uri_lists() {
        let firefox = [
            URI_LIST,
            "text/x-moz-url",
            "text/html",
            "image/jpeg",
            "image/png",
        ]
        .map(String::from);
        assert_eq!(drop_mime(&firefox), Some("image/jpeg"));
        assert_eq!(image_name(drop_mime(&firefox).unwrap()), Some("image.jpg"));
        assert_eq!(drop_mime(&["image/png".into()]), Some("image/png"));
        assert_eq!(
            drop_mime(&[URI_LIST.into(), "text/plain".into()]),
            Some(URI_LIST)
        );
        assert_eq!(drop_mime(&["image/jpeg".into()]), Some("image/jpeg"));
        assert_eq!(drop_mime(&["text/html".into(), "text/plain".into()]), None);
    }

    #[test]
    fn grayscale_jpeg_can_be_replaced_with_color_from_png() {
        use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;

        let encode_png = |pixel| {
            let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb(pixel)));
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, ImageFormat::Png).unwrap();
            bytes.into_inner()
        };
        let jpeg = color_jpeg_fallback(&encode_png([220, 40, 10])).unwrap();
        let pixel = image::load_from_memory(&jpeg).unwrap().to_rgb8()[(0, 0)];
        assert!(pixel[0] > pixel[1] * 2);
        assert!(color_jpeg_fallback(&encode_png([80, 80, 80])).is_none());
        assert!(!is_grayscale_image(&jpeg));
        let mut grayscale = Cursor::new(Vec::new());
        DynamicImage::new_luma8(2, 2)
            .write_to(&mut grayscale, ImageFormat::Jpeg)
            .unwrap();
        assert!(is_grayscale_image(&grayscale.into_inner()));
    }

    #[test]
    fn text_output_uses_wayland_and_keeps_backend_fallback() {
        let mut output = egui::FullOutput::default();
        output.platform_output.commands = vec![
            egui::OutputCommand::CopyText("Привет\nworld".into()),
            egui::OutputCommand::OpenUrl(egui::OpenUrl::new_tab("https://example.com")),
            egui::OutputCommand::CopyText("fallback".into()),
        ];
        let mut copied = Vec::new();
        route_text_output(&mut output, |text| {
            copied.push(text.to_owned());
            text != "fallback"
        });
        assert_eq!(copied, ["Привет\nworld", "fallback"]);
        assert_eq!(output.platform_output.commands.len(), 2);
        assert!(
            matches!(&output.platform_output.commands[0], egui::OutputCommand::OpenUrl(url) if url.url == "https://example.com")
        );
        assert!(
            matches!(&output.platform_output.commands[1], egui::OutputCommand::CopyText(text) if text == "fallback")
        );
    }

    #[test]
    fn uri_round_trip() {
        let p = PathBuf::from("/tmp/a b/ü#1.txt");
        let uri = file_uri(&p);
        assert_eq!(uri, "file:///tmp/a%20b/%C3%BC%231.txt");
        assert_eq!(
            parse_uri_list(&format!("{uri}\r\n# comment\r\nfile://host/etc/x\r\n")),
            vec![p, PathBuf::from("/etc/x")]
        );
    }
}
