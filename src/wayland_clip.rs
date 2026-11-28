use crate::config::AppConfig;
use crate::store::{ClipItem, ClipKind, ClipStore};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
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
}

/// Handle to send commands to the background Wayland thread.
#[derive(Clone)]
pub struct WaylandHandle {
    tx: Sender<WaylandCmd>,
    wake_write_fd: i32,
}

impl WaylandHandle {
    pub fn send(&self, cmd: WaylandCmd) {
        let _ = self.tx.send(cmd);
        let byte = [1u8];
        unsafe {
            libc::write(self.wake_write_fd, byte.as_ptr().cast(), 1);
        }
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

struct CapturedOffer {
    text: Option<String>,
    html: Option<String>,
    image: Option<(String, Vec<u8>)>,
}

struct WaylandState {
    seat: Option<wl_seat::WlSeat>,
    data_manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    data_device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    vk_manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    virtual_kb: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    vk_keymap_sent: bool,

    offer_mimes: HashMap<u32, Vec<String>>,
    sources: HashMap<u32, ClipboardPayload>,
    active_source: Option<ext_data_control_source_v1::ExtDataControlSourceV1>,
    capture_tx: Sender<CapturedOffer>,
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
    let wake_read_fd = pipe_fds[0];
    let wake_write_fd = pipe_fds[1];

    std::thread::Builder::new()
        .name("kawaiiclip-wayland".into())
        .spawn(move || {
            if let Err(err) = run_wayland_loop(config, store, on_change, cmd_rx, wake_read_fd) {
                eprintln!("Wayland clipboard loop exited: {err}");
            }
            unsafe {
                libc::close(wake_read_fd);
            }
        })?;

    Ok(WaylandHandle {
        tx: cmd_tx,
        wake_write_fd,
    })
}

fn run_wayland_loop(
    config: AppConfig,
    store: Arc<Mutex<ClipStore>>,
    on_change: Box<dyn Fn() + Send + Sync>,
    cmd_rx: Receiver<WaylandCmd>,
    wake_read_fd: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::connect_to_env()?;
    let display = conn.display();
    let mut event_queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let (capture_tx, capture_rx) = mpsc::channel::<CapturedOffer>();
    let mut state = WaylandState {
        seat: None,
        data_manager: None,
        data_device: None,
        vk_manager: None,
        virtual_kb: None,
        vk_keymap_sent: false,
        offer_mimes: HashMap::new(),
        sources: HashMap::new(),
        active_source: None,
        capture_tx,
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
            if let Ok(mut guard) = store.lock() {
                if let Some((mime, bytes)) = captured.image {
                    if bytes.len() <= config.max_image_bytes
                        && guard.upsert_image(&mime, &bytes).ok().flatten().is_some()
                    {
                        changed = true;
                    }
                } else if let Some(text) = captured.text {
                    if text.len() <= config.max_text_bytes
                        && guard
                            .upsert_text(&text, captured.html.as_deref())
                            .ok()
                            .flatten()
                            .is_some()
                    {
                        changed = true;
                    }
                }
            }
            if changed {
                on_change();
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_cmd(&conn, &qh, &mut state, cmd);
        }

        let _ = event_queue.dispatch_pending(&mut state);
        let _ = conn.flush();

        let guard = event_queue.prepare_read();
        let wl_fd = conn.as_fd().as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let timeout_ms = 50;
        let poll_rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if poll_rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
            if let Some(read_guard) = guard {
                let _ = read_guard.read();
            }
            let _ = event_queue.dispatch_pending(&mut state);
        } else {
            drop(guard);
        }

        if poll_rc > 0 && (fds[1].revents & libc::POLLIN) != 0 {
            let mut drain = [0u8; 64];
            unsafe {
                while libc::read(wake_read_fd, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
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
        state.last_internal_set = Some(Instant::now());
        dev.set_selection(Some(&source));
        state.active_source = Some(source);
        let _ = conn.flush();
    }

    if auto_paste {
        // Give the compositor a brief moment to return focus to the previous window.
        let vk_clone = state.virtual_kb.clone();
        let conn_clone = conn.clone();
        let sent_keymap = state.vk_keymap_sent;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(85));
            if let Some(vk) = vk_clone.filter(|_| sent_keymap) {
                trigger_virtual_paste(&vk, &conn_clone, use_shift_paste);
            } else {
                trigger_ydotool_paste(use_shift_paste);
            }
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

    vk.key(0, KEY_LEFTCTRL, 1);
    if use_shift {
        vk.key(1, KEY_LEFTSHIFT, 1);
    }
    vk.modifiers(mods, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(12));

    vk.key(2, KEY_V, 1);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(12));

    vk.key(3, KEY_V, 0);
    if use_shift {
        vk.key(4, KEY_LEFTSHIFT, 0);
    }
    vk.key(5, KEY_LEFTCTRL, 0);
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
            ext_data_control_device_v1::Event::Selection { id } => {
                let Some(offer) = id else {
                    state.offer_mimes.clear();
                    return;
                };
                let oid = offer.id().protocol_id();
                let mimes = state.offer_mimes.remove(&oid).unwrap_or_default();
                state.offer_mimes.clear();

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
                if mimes.iter().any(|m| m == "x-kde-passwordManagerHint") {
                    if let Some(hint) = receive_mime(&offer, conn, "x-kde-passwordManagerHint", 128)
                    {
                        if String::from_utf8_lossy(&hint).trim() == "secret" {
                            offer.destroy();
                            return;
                        }
                    }
                }

                let image_mime = ["image/png", "image/jpeg", "image/webp"]
                    .into_iter()
                    .find(|target| mimes.iter().any(|m| m == target));

                if let Some(mime) = image_mime {
                    if let Some(read_fd) = begin_receive(&offer, conn, mime) {
                        offer.destroy();
                        let tx = state.capture_tx.clone();
                        let mime_owned = mime.to_string();
                        std::thread::spawn(move || {
                            if let Some(bytes) = read_fd_limited(read_fd, 20 * 1024 * 1024) {
                                let _ = tx.send(CapturedOffer {
                                    text: None,
                                    html: None,
                                    image: Some((mime_owned, bytes)),
                                });
                            }
                        });
                        return;
                    }
                }

                let text_mime = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
                    .into_iter()
                    .find(|target| mimes.iter().any(|m| m == target));

                if let Some(tmime) = text_mime {
                    let text_fd = begin_receive(&offer, conn, tmime);
                    let html_fd = if mimes.iter().any(|m| m == "text/html") {
                        begin_receive(&offer, conn, "text/html")
                    } else {
                        None
                    };
                    offer.destroy();

                    if let Some(tfd) = text_fd {
                        let tx = state.capture_tx.clone();
                        std::thread::spawn(move || {
                            let Some(tbytes) = read_fd_limited(tfd, 2 * 1024 * 1024) else {
                                return;
                            };
                            let text = String::from_utf8_lossy(&tbytes).into_owned();
                            let html = html_fd
                                .and_then(|hfd| read_fd_limited(hfd, 2 * 1024 * 1024))
                                .map(|hb| String::from_utf8_lossy(&hb).into_owned())
                                .filter(|s| !s.trim().is_empty());
                            let _ = tx.send(CapturedOffer {
                                text: Some(text),
                                html,
                                image: None,
                            });
                        });
                    }
                    return;
                }

                offer.destroy();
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
    offer.receive(mime.to_string(), write_fd.as_fd());
    let _ = conn.flush();
    Some(read_fd)
}

fn receive_mime(
    offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
    conn: &Connection,
    mime: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let read_fd = begin_receive(offer, conn, mime)?;
    read_fd_limited(read_fd, max_bytes)
}

fn read_fd_limited(fd: OwnedFd, max_bytes: usize) -> Option<Vec<u8>> {
    let mut file = File::from(fd);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > max_bytes {
                    return None;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(buf)
}
