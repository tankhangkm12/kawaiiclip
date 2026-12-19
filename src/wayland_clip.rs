use crate::config::AppConfig;
use crate::store::{
    ClipItem, ClipKind, ClipStore, PreparedImage, PreparedText, prepare_image_blob, prepare_text,
};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};

const INTERNAL_MIME: &str = "application/x-kawaiiclip-internal";
const MAX_CAPTURE_WORKERS: usize = 6;
const MAX_RETAINED_SOURCES: usize = 2;
const CAPTURE_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Minimal valid US XKB keymap used for zwp_virtual_keyboard_v1.
const MINIMAL_XKB_KEYMAP: &str = r#"xkb_keymap {
	xkb_keycodes "(unnamed)" {
		minimum = 8;
		maximum = 255;
		<LCTL> = 37;
		<LFSH> = 50;
		<AC04> = 41;
		<AB04> = 55;
		indicator 1 = "Caps Lock";
	};
	xkb_types "(unnamed)" {
		virtual_modifiers NumLock;
		type "ONE_LEVEL" {
			modifiers= none;
			level_name[Level1]= "Any";
		};
		type "ALPHABETIC" {
			modifiers= Shift+Lock;
			map[Shift]= Level2;
			map[Lock]= Level2;
			level_name[Level1]= "Base";
			level_name[Level2]= "Caps";
		};
	};
	xkb_compatibility "(unnamed)" {
		interpret Any+AnyOf(all) {
			action= SetMods(modifiers=modMapMods,clearLocks);
		};
	};
	xkb_symbols "(unnamed)" {
		key <LCTL> { [ Control_L ] };
		key <LFSH> { [ Shift_L ] };
		key <AB04> { [ v, V ] };
		modifier_map Shift { <LFSH> };
		modifier_map Control { <LCTL> };
	};
};
"#;

/// Commands sent from UI / tray / CLI to the Wayland clipboard thread.
#[derive(Debug, Clone)]
pub enum WaylandCmd {
    SetClipboard {
        item: ClipItem,
        plain_text: bool,
        auto_paste: bool,
        use_shift_paste: bool,
    },
    SetText {
        text: String,
        auto_paste: bool,
        use_shift_paste: bool,
    },
    TriggerPaste {
        use_shift_paste: bool,
    },
}

/// Shared wake-up pipe writer that safely closes its FD when all handles drop.
#[derive(Clone)]
struct WakePipe {
    write_fd: Arc<OwnedFd>,
}

impl WakePipe {
    fn notify(&self) {
        let byte = [1u8];
        unsafe {
            libc::write(self.write_fd.as_raw_fd(), byte.as_ptr().cast(), 1);
        }
    }
}

/// Handle to send commands to the background Wayland thread.
#[derive(Clone)]
pub struct WaylandHandle {
    tx: Sender<WaylandCmd>,
    wake: WakePipe,
}

impl WaylandHandle {
    pub fn send(&self, cmd: WaylandCmd) {
        let _ = self.tx.send(cmd);
        self.wake.notify();
    }
}

#[derive(Debug, Clone)]
enum ClipboardPayload {
    Text {
        text: String,
        html: Option<String>,
    },
    Image {
        mime: String,
        bytes: Vec<u8>,
    },
}

enum CapturedItem {
    Text(PreparedText),
    Image(PreparedImage),
}

struct WorkerGuard(Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct WaylandState {
    config: AppConfig,
    started_at: Instant,
    seat: Option<wl_seat::WlSeat>,
    data_manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    data_device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    vk_manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    virtual_kb: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    vk_keymap_sent: bool,

    offer_mimes: HashMap<u32, Vec<String>>,
    sources: HashMap<u32, ClipboardPayload>,
    source_order: VecDeque<u32>,
    active_source: Option<ext_data_control_source_v1::ExtDataControlSourceV1>,
    capture_tx: Sender<CapturedItem>,
    wake: WakePipe,
    self_handle: WaylandHandle,
    active_workers: Arc<AtomicUsize>,
    last_internal_set: Option<Instant>,
}

/// Starts the dedicated Wayland thread for clipboard capture, serving, and auto-paste.
pub fn spawn_wayland_thread(
    config: AppConfig,
    store: Arc<Mutex<ClipStore>>,
    on_change: Box<dyn Fn() + Send + Sync>,
) -> std::io::Result<WaylandHandle> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<WaylandCmd>();
    let mut pipe_fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let wake_read_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let wake_write_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    let wake = WakePipe {
        write_fd: Arc::new(wake_write_fd),
    };

    let handle = WaylandHandle {
        tx: cmd_tx,
        wake: wake.clone(),
    };
    let handle_for_thread = handle.clone();

    std::thread::Builder::new()
        .name("kawaiiclip-wayland".into())
        .spawn(move || {
            if let Err(err) = run_wayland_loop(
                config,
                store,
                on_change,
                cmd_rx,
                wake_read_fd,
                wake,
                handle_for_thread,
            ) {
                eprintln!("Wayland clipboard loop exited: {err}");
            }
        })?;

    Ok(handle)
}

fn run_wayland_loop(
    config: AppConfig,
    store: Arc<Mutex<ClipStore>>,
    on_change: Box<dyn Fn() + Send + Sync>,
    cmd_rx: Receiver<WaylandCmd>,
    wake_read_fd: OwnedFd,
    wake: WakePipe,
    self_handle: WaylandHandle,
) -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::connect_to_env()?;
    let display = conn.display();
    let mut event_queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let (capture_tx, capture_rx) = mpsc::channel::<CapturedItem>();
    let mut state = WaylandState {
        config,
        started_at: Instant::now(),
        seat: None,
        data_manager: None,
        data_device: None,
        vk_manager: None,
        virtual_kb: None,
        vk_keymap_sent: false,
        offer_mimes: HashMap::new(),
        sources: HashMap::new(),
        source_order: VecDeque::new(),
        active_source: None,
        capture_tx,
        wake,
        self_handle,
        active_workers: Arc::new(AtomicUsize::new(0)),
        last_internal_set: None,
    };

    let _registry = display.get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    if let (Some(mgr), Some(seat)) = (&state.data_manager, &state.seat) {
        let dev = mgr.get_data_device(seat, &qh, ());
        state.data_device = Some(dev);
    }
    if let (Some(vkm), Some(seat)) = (&state.vk_manager, &state.seat) {
        let vk = vkm.create_virtual_keyboard(seat, &qh, ());
        ensure_keymap(&vk, &mut state.vk_keymap_sent);
        state.virtual_kb = Some(vk);
    }
    event_queue.roundtrip(&mut state)?;
    conn.flush()?;

    loop {
        while let Ok(captured) = capture_rx.try_recv() {
            let mut changed = false;
            match store.lock() {
                Ok(mut guard) => match captured {
                    CapturedItem::Image(prepared) => match guard.upsert_prepared_image(&prepared) {
                        Ok(_) => changed = true,
                        Err(err) => eprintln!("Failed to store image clip: {err}"),
                    },
                    CapturedItem::Text(prepared) => match guard.upsert_prepared_text(&prepared) {
                        Ok(_) => changed = true,
                        Err(err) => eprintln!("Failed to store text clip: {err}"),
                    },
                },
                Err(err) => eprintln!("ClipStore mutex poisoned: {err}"),
            }
            if changed {
                on_change();
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_cmd(&conn, &qh, &mut state, cmd);
        }

        if let Err(err) = event_queue.dispatch_pending(&mut state) {
            eprintln!("Wayland dispatch_pending error: {err}");
        }
        let _ = conn.flush();

        let guard = event_queue.prepare_read();
        let wl_fd = conn.as_fd().as_raw_fd();
        let wake_fd = wake_read_fd.as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // Sleep indefinitely (0% CPU when idle) until Wayland event, command, or capture wakes us.
        let poll_rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if poll_rc < 0 {
            drop(guard);
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Box::new(err));
        }

        if (fds[0].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            drop(guard);
            return Err("Wayland display connection closed".into());
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            if let Some(read_guard) = guard {
                if let Err(err) = read_guard.read() {
                    eprintln!("Wayland read error: {err}");
                }
            }
            if let Err(err) = event_queue.dispatch_pending(&mut state) {
                eprintln!("Wayland dispatch error: {err}");
            }
        } else {
            drop(guard);
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            let mut drain = [0u8; 64];
            unsafe {
                while libc::read(wake_fd, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
            }
        }
    }
}

fn handle_cmd(
    conn: &Connection,
    qh: &QueueHandle<WaylandState>,
    state: &mut WaylandState,
    cmd: WaylandCmd,
) {
    let (payload, auto_paste, use_shift_paste) = match cmd {
        WaylandCmd::TriggerPaste { use_shift_paste } => {
            if let Some(vk) = state.virtual_kb.as_ref().filter(|_| state.vk_keymap_sent) {
                trigger_virtual_paste(vk, conn, state.started_at, use_shift_paste);
            } else {
                std::thread::spawn(move || trigger_ydotool_paste(use_shift_paste));
            }
            return;
        }
        WaylandCmd::SetClipboard {
            item,
            plain_text,
            auto_paste,
            use_shift_paste,
        } => {
            let payload = match item.kind {
                ClipKind::Image => {
                    let Some(path) = item.blob_path else {
                        return;
                    };
                    let Ok(bytes) = std::fs::read(&path) else {
                        eprintln!("Failed to read image blob {:?}", path);
                        return;
                    };
                    ClipboardPayload::Image {
                        mime: item.mime_type,
                        bytes,
                    }
                }
                ClipKind::Html if !plain_text => ClipboardPayload::Text {
                    text: item.text_content.unwrap_or_default(),
                    html: item.html_content,
                },
                _ => ClipboardPayload::Text {
                    text: item.text_content.unwrap_or_default(),
                    html: None,
                },
            };
            (payload, auto_paste, use_shift_paste)
        }
        WaylandCmd::SetText {
            text,
            auto_paste,
            use_shift_paste,
        } => (
            ClipboardPayload::Text { text, html: None },
            auto_paste,
            use_shift_paste,
        ),
    };

    if let (Some(mgr), Some(dev)) = (&state.data_manager, &state.data_device) {
        let source = mgr.create_data_source(qh, ());
        source.offer(INTERNAL_MIME.to_string());
        match &payload {
            ClipboardPayload::Text { html, .. } => {
                source.offer("text/plain;charset=utf-8".to_string());
                source.offer("text/plain".to_string());
                source.offer("UTF8_STRING".to_string());
                if html.is_some() {
                    source.offer("text/html".to_string());
                }
            }
            ClipboardPayload::Image { mime, .. } => {
                source.offer(mime.clone());
            }
        }
        let sid = source.id().protocol_id();
        state.sources.insert(sid, payload);
        state.source_order.push_back(sid);
        while state.source_order.len() > MAX_RETAINED_SOURCES {
            if let Some(old_sid) = state.source_order.pop_front() {
                if old_sid != sid {
                    state.sources.remove(&old_sid);
                }
            }
        }

        state.last_internal_set = Some(Instant::now());
        dev.set_selection(Some(&source));
        state.active_source = Some(source);
        let _ = conn.flush();
    }

    if auto_paste {
        let delay = Duration::from_millis(state.config.auto_paste_delay_ms);
        let handle = state.self_handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            handle.send(WaylandCmd::TriggerPaste { use_shift_paste });
        });
    }
}

fn ensure_keymap(vk: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, flag: &mut bool) {
    if *flag {
        return;
    }
    if let Ok(mut tmp) = tempfile::tempfile() {
        if tmp.write_all(MINIMAL_XKB_KEYMAP.as_bytes()).is_ok()
            && tmp.write_all(&[0]).is_ok()
            && tmp.flush().is_ok()
        {
            let size = (MINIMAL_XKB_KEYMAP.len() + 1) as u32;
            vk.keymap(1, tmp.as_fd(), size);
            *flag = true;
        }
    }
}

fn trigger_virtual_paste(
    vk: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    conn: &Connection,
    started_at: Instant,
    use_shift: bool,
) {
    const KEY_LEFTCTRL: u32 = 29;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_V: u32 = 47;
    const MOD_SHIFT: u32 = 1;
    const MOD_CTRL: u32 = 4;

    let mods = if use_shift {
        MOD_CTRL | MOD_SHIFT
    } else {
        MOD_CTRL
    };

    let ts = || started_at.elapsed().as_millis() as u32;

    vk.key(ts(), KEY_LEFTCTRL, 1);
    if use_shift {
        vk.key(ts(), KEY_LEFTSHIFT, 1);
    }
    vk.modifiers(mods, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(12));

    vk.key(ts(), KEY_V, 1);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(12));

    vk.key(ts(), KEY_V, 0);
    if use_shift {
        vk.key(ts(), KEY_LEFTSHIFT, 0);
    }
    vk.key(ts(), KEY_LEFTCTRL, 0);
    vk.modifiers(0, 0, 0, 0);
    let _ = conn.flush();
}

fn trigger_ydotool_paste(use_shift: bool) {
    let args: &[&str] = if use_shift {
        &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
    } else {
        &["key", "29:1", "47:1", "47:0", "29:0"]
    };
    let _ = std::process::Command::new("ydotool").args(args).status();
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(
                        name,
                        version.min(9),
                        qh,
                        (),
                    ));
                }
                "ext_data_control_manager_v1" if state.data_manager.is_none() => {
                    state.data_manager = Some(
                        registry.bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "zwp_virtual_keyboard_manager_v1" if state.vk_manager.is_none() => {
                    state.vk_manager = Some(
                        registry
                            .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                                name,
                                version.min(1),
                                qh,
                                (),
                            ),
                    );
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(WaylandState: ignore wl_seat::WlSeat);
delegate_noop!(WaylandState: ignore ext_data_control_manager_v1::ExtDataControlManagerV1);
delegate_noop!(WaylandState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(WaylandState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state
                .offer_mimes
                .entry(offer.id().protocol_id())
                .or_default()
                .push(mime_type);
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SelectedMimes {
    hint_mime: Option<String>,
    image_mime: Option<(String, &'static str)>, // (original_mime, canonical_mime)
    text_mime: Option<String>,
    html_mime: Option<String>,
}

fn normalize_mime(m: &str) -> String {
    m.trim().to_ascii_lowercase().replace(' ', "")
}

fn select_mimes(mimes: &[String]) -> SelectedMimes {
    let mut selected = SelectedMimes::default();
    let normalized: Vec<(String, &String)> = mimes.iter().map(|m| (normalize_mime(m), m)).collect();

    for (norm, orig) in &normalized {
        if norm == "x-kde-passwordmanagerhint" {
            selected.hint_mime = Some((*orig).clone());
            break;
        }
    }

    const IMAGE_PREFS: [(&str, &str); 4] = [
        ("image/png", "image/png"),
        ("image/jpeg", "image/jpeg"),
        ("image/jpg", "image/jpeg"),
        ("image/webp", "image/webp"),
    ];
    'img: for (target, canonical) in IMAGE_PREFS {
        for (norm, orig) in &normalized {
            if norm == target {
                selected.image_mime = Some(((*orig).clone(), canonical));
                break 'img;
            }
        }
    }

    const TEXT_PREFS: [&str; 5] = [
        "text/plain;charset=utf-8",
        "utf8_string",
        "text/plain",
        "string",
        "text",
    ];
    'txt: for target in TEXT_PREFS {
        for (norm, orig) in &normalized {
            if norm == target {
                selected.text_mime = Some((*orig).clone());
                break 'txt;
            }
        }
    }

    for (norm, orig) in &normalized {
        if norm == "text/html" || norm.starts_with("text/html;") {
            selected.html_mime = Some((*orig).clone());
            break;
        }
    }

    selected
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.offer_mimes.insert(id.id().protocol_id(), Vec::new());
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                // Clean up primary selection offers so they never leak or corrupt Selection offers.
                if let Some(offer) = id {
                    state.offer_mimes.remove(&offer.id().protocol_id());
                    offer.destroy();
                }
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                let Some(offer) = id else {
                    return;
                };
                let oid = offer.id().protocol_id();
                let mimes = state.offer_mimes.remove(&oid).unwrap_or_default();

                if mimes.iter().any(|m| m == INTERNAL_MIME) {
                    offer.destroy();
                    return;
                }
                if let Some(t) = state.last_internal_set {
                    if t.elapsed() < Duration::from_millis(250) && mimes.is_empty() {
                        offer.destroy();
                        return;
                    }
                }

                let sel = select_mimes(&mimes);
                if sel.image_mime.is_none() && sel.text_mime.is_none() && sel.html_mime.is_none() {
                    offer.destroy();
                    return;
                }

                let prev_workers = state.active_workers.fetch_add(1, Ordering::AcqRel);
                if prev_workers >= MAX_CAPTURE_WORKERS {
                    state.active_workers.fetch_sub(1, Ordering::AcqRel);
                    eprintln!("Dropping clipboard capture: too many concurrent transfers");
                    offer.destroy();
                    return;
                }
                let worker_guard = WorkerGuard(state.active_workers.clone());

                let hint_fd = sel
                    .hint_mime
                    .as_deref()
                    .and_then(|m| begin_receive(&offer, conn, m));
                let img_fd = sel
                    .image_mime
                    .as_ref()
                    .and_then(|(orig, _)| begin_receive(&offer, conn, orig));
                let text_fd = sel
                    .text_mime
                    .as_deref()
                    .and_then(|m| begin_receive(&offer, conn, m));
                let html_fd = sel
                    .html_mime
                    .as_deref()
                    .and_then(|m| begin_receive(&offer, conn, m));

                let _ = conn.flush();

                let tx = state.capture_tx.clone();
                let wake = state.wake.clone();
                let conn_clone = conn.clone();
                let blobs_dir = state.config.blobs_dir.clone();
                let thumbs_dir = state.config.thumbs_dir.clone();
                let max_image_bytes = state.config.max_image_bytes;
                let max_text_bytes = state.config.max_text_bytes;
                let canonical_img_mime = sel.image_mime.map(|(_, c)| c.to_string());

                std::thread::spawn(move || {
                    let _guard = worker_guard;

                    // Slots: 0 = hint, 1 = image, 2 = text, 3 = html
                    let mut requests: Vec<(usize, OwnedFd, usize)> = Vec::new();
                    if let Some(fd) = hint_fd {
                        requests.push((0, fd, 128));
                    }
                    if let Some(fd) = img_fd {
                        requests.push((1, fd, max_image_bytes));
                    }
                    if let Some(fd) = text_fd {
                        requests.push((2, fd, max_text_bytes));
                    }
                    if let Some(fd) = html_fd {
                        requests.push((3, fd, max_text_bytes));
                    }

                    let results = read_fds_with_timeout(requests, CAPTURE_READ_TIMEOUT);

                    // Destroy the offer ONLY after all pipes have finished reading.
                    offer.destroy();
                    let _ = conn_clone.flush();

                    if let Some(Some(hint_bytes)) = results.get(&0) {
                        if String::from_utf8_lossy(hint_bytes).trim() == "secret" {
                            return;
                        }
                    }

                    let img_bytes = results.get(&1).and_then(|v| v.as_ref()).filter(|b| !b.is_empty());
                    let text_str = results
                        .get(&2)
                        .and_then(|v| v.as_ref())
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .filter(|s| !s.is_empty());
                    let html_str = results
                        .get(&3)
                        .and_then(|v| v.as_ref())
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .filter(|s| !s.trim().is_empty());

                    // Prefer text/HTML when an office/IDE app offers rich text + thumbnail image simultaneously;
                    // otherwise prefer image (with fallback to text/HTML if image read failed or was empty).
                    let prefer_text_over_image = text_str.as_deref().is_some_and(|t| {
                        let trimmed = t.trim();
                        html_str.is_some()
                            && !trimmed.is_empty()
                            && !trimmed.starts_with("http://")
                            && !trimmed.starts_with("https://")
                            && !trimmed.starts_with("file://")
                    });

                    let captured = if !prefer_text_over_image
                        && img_bytes.is_some()
                        && canonical_img_mime.is_some()
                    {
                        let bytes = img_bytes.unwrap();
                        let mime = canonical_img_mime.as_deref().unwrap();
                        prepare_image_blob(&blobs_dir, &thumbs_dir, mime, bytes)
                            .map(CapturedItem::Image)
                    } else if let Some(text) = text_str.as_deref() {
                        prepare_text(text, html_str.as_deref()).map(CapturedItem::Text)
                    } else if let Some(html) = html_str.as_deref() {
                        let fallback_text = strip_html_tags(html);
                        let effective = if fallback_text.is_empty() {
                            html
                        } else {
                            &fallback_text
                        };
                        prepare_text(effective, Some(html)).map(CapturedItem::Text)
                    } else if let (Some(bytes), Some(mime)) = (img_bytes, canonical_img_mime.as_deref()) {
                        prepare_image_blob(&blobs_dir, &thumbs_dir, mime, bytes)
                            .map(CapturedItem::Image)
                    } else {
                        None
                    };

                    if let Some(item) = captured {
                        if tx.send(item).is_ok() {
                            wake.notify();
                        }
                    }
                });
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let sid = source.id().protocol_id();
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let Some(payload) = state.sources.get(&sid).cloned() else {
                    return;
                };
                std::thread::spawn(move || {
                    let mut file = File::from(fd);
                    match payload {
                        ClipboardPayload::Text { text, html } => {
                            if mime_type == "text/html" {
                                if let Some(h) = html {
                                    let _ = file.write_all(h.as_bytes());
                                }
                            } else {
                                let _ = file.write_all(text.as_bytes());
                            }
                        }
                        ClipboardPayload::Image { bytes, .. } => {
                            let _ = file.write_all(&bytes);
                        }
                    }
                });
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.sources.remove(&sid);
                state.source_order.retain(|&id| id != sid);
                source.destroy();
            }
            _ => {}
        }
    }
}

fn begin_receive(
    offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
    conn: &Connection,
    mime: &str,
) -> Option<OwnedFd> {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return None;
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    // Set non-blocking ONLY on our read end so poll() can multiplex all FDs cleanly.
    unsafe {
        let flags = libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    offer.receive(mime.to_string(), write_fd.as_fd());
    let _ = conn.flush();
    Some(read_fd)
}

/// Reads multiple non-blocking pipe FDs concurrently with a hard deadline, preventing pipe deadlocks and hangs.
fn read_fds_with_timeout(
    requests: Vec<(usize, OwnedFd, usize)>,
    timeout: Duration,
) -> HashMap<usize, Option<Vec<u8>>> {
    struct Slot {
        key: usize,
        file: File,
        max_bytes: usize,
        buf: Vec<u8>,
        done: bool,
        failed: bool,
    }

    let mut slots: Vec<Slot> = requests
        .into_iter()
        .map(|(key, fd, max_bytes)| Slot {
            key,
            file: File::from(fd),
            max_bytes,
            buf: Vec::new(),
            done: false,
            failed: false,
        })
        .collect();

    let deadline = Instant::now() + timeout;
    let mut chunk = [0u8; 16384];

    loop {
        let active_indices: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.done)
            .map(|(i, _)| i)
            .collect();
        if active_indices.is_empty() {
            break;
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as i32;

        let mut pollfds: Vec<libc::pollfd> = active_indices
            .iter()
            .map(|&idx| libc::pollfd {
                fd: slots[idx].file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                remaining_ms,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            break;
        }

        for (p_idx, &slot_idx) in active_indices.iter().enumerate() {
            let revents = pollfds[p_idx].revents;
            if revents == 0 {
                continue;
            }
            let slot = &mut slots[slot_idx];
            loop {
                match slot.file.read(&mut chunk) {
                    Ok(0) => {
                        slot.done = true;
                        break;
                    }
                    Ok(n) => {
                        if slot.buf.len() + n > slot.max_bytes {
                            slot.failed = true;
                            slot.done = true;
                            break;
                        }
                        slot.buf.extend_from_slice(&chunk[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        slot.failed = true;
                        slot.done = true;
                        break;
                    }
                }
            }
            if (revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                slot.failed = true;
                slot.done = true;
            }
        }
    }

    let mut out = HashMap::new();
    for slot in slots {
        if slot.done && !slot.failed {
            out.insert(slot.key, Some(slot.buf));
        } else {
            out.insert(slot.key, None);
        }
    }
    out
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(1024));
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_mimes_case_insensitively_with_whitespace() {
        let mimes = vec![
            "text/plain; charset=UTF-8".to_string(),
            "TEXT/HTML; charset=utf-8".to_string(),
            "image/JPG".to_string(),
            "X-KDE-PasswordManagerHint".to_string(),
        ];
        let sel = select_mimes(&mimes);
        assert_eq!(sel.text_mime.as_deref(), Some("text/plain; charset=UTF-8"));
        assert_eq!(sel.html_mime.as_deref(), Some("TEXT/HTML; charset=utf-8"));
        assert_eq!(
            sel.image_mime,
            Some(("image/JPG".to_string(), "image/jpeg"))
        );
        assert_eq!(sel.hint_mime.as_deref(), Some("X-KDE-PasswordManagerHint"));
    }

    #[test]
    fn reads_multiple_pipes_concurrently_and_times_out_hung_pipe() {
        let mk_pipe = || {
            let mut fds = [0i32; 2];
            assert_eq!(
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
                0
            );
            let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            unsafe {
                let flags = libc::fcntl(r.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(r.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            (r, w)
        };

        let (r1, w1) = mk_pipe();
        let (r2, w2) = mk_pipe();
        let (r_hung, _w_hung_kept_open) = mk_pipe();

        // Write large data (>64KB pipe buffer) to w2 BEFORE w1 to verify no deadlock!
        let big_payload = vec![b'B'; 128 * 1024];
        let big_clone = big_payload.clone();
        std::thread::spawn(move || {
            let mut f2 = File::from(w2);
            f2.write_all(&big_clone).unwrap();
            drop(f2);
            let mut f1 = File::from(w1);
            f1.write_all(b"hello-text").unwrap();
        });

        let res = read_fds_with_timeout(
            vec![(1, r1, 1024), (2, r2, 256 * 1024), (3, r_hung, 1024)],
            Duration::from_millis(250),
        );

        assert_eq!(res.get(&1).and_then(|v| v.as_deref()), Some(b"hello-text".as_slice()));
        assert_eq!(res.get(&2).and_then(|v| v.as_deref()), Some(big_payload.as_slice()));
        assert_eq!(res.get(&3).and_then(|v| v.as_deref()), None);
    }

    #[test]
    fn strips_basic_html_tags() {
        assert_eq!(
            strip_html_tags("<p>Hello <b>Senpai</b>!</p>"),
            "Hello Senpai!"
        );
    }
}
