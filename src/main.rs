mod config;
mod emoji_data;
mod store;
mod tray;
mod ui;
mod wayland_clip;

use config::AppConfig;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use store::ClipStore;
use tray::{TrayCallbacks, spawn_tray};
use ui::{UiController, UiEvent, run_ui_app};
use wayland_clip::spawn_wayland_thread;

const IPC_TIMEOUT: Duration = Duration::from_secs(2);

fn main() {
    let config = AppConfig::load();
    let arg = std::env::args().nth(1).unwrap_or_else(|| "toggle".into());

    match arg.as_str() {
        "daemon" => run_daemon(config),
        "toggle" | "show" | "hide" | "clear" | "quit" => {
            if send_ipc_command(&config, &arg).is_err() {
                if arg == "toggle" || arg == "show" {
                    // Start daemon in background if not yet running, then ask it to show.
                    let _ = spawn_detached_daemon();
                    for _ in 0..25 {
                        std::thread::sleep(Duration::from_millis(80));
                        if send_ipc_command(&config, "show").is_ok() {
                            return;
                        }
                    }
                    eprintln!("KawaiiClip daemon failed to start.");
                    std::process::exit(1);
                } else {
                    eprintln!("KawaiiClip daemon is not running.");
                    std::process::exit(1);
                }
            }
        }
        "status" => match send_ipc_command(&config, "ping") {
            Ok(resp) => println!("KawaiiClip daemon running: {resp}"),
            Err(err) => {
                eprintln!("KawaiiClip daemon not running: {err}");
                std::process::exit(1);
            }
        },
        _ => {
            eprintln!("Usage: kawaiiclip [daemon|toggle|show|hide|clear|status|quit]");
            std::process::exit(2);
        }
    }
}

fn acquire_instance_lock(config: &AppConfig) -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&config.lock_path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

fn run_daemon(config: AppConfig) {
    if let Err(err) = config.ensure_dirs() {
        eprintln!("Failed to initialize data dirs: {err}");
        std::process::exit(1);
    }

    let Some(_lock_guard) = acquire_instance_lock(&config) else {
        eprintln!("KawaiiClip daemon is already running.");
        return;
    };

    let store = match ClipStore::open(&config) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(err) => {
            eprintln!("Failed to open SQLite store: {err}");
            std::process::exit(1);
        }
    };

    let ui_slot: Arc<Mutex<Option<UiController>>> = Arc::new(Mutex::new(None));
    let ui_slot_wl = ui_slot.clone();

    let wayland = match spawn_wayland_thread(
        config.clone(),
        store.clone(),
        Box::new(move || {
            if let Ok(guard) = ui_slot_wl.lock() {
                if let Some(ctrl) = guard.as_ref() {
                    ctrl.send(UiEvent::Refresh);
                }
            }
        }),
    ) {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("Failed to start Wayland thread: {err}");
            std::process::exit(1);
        }
    };

    let ui_slot_ready = ui_slot.clone();
    let config_ipc = config.clone();
    let store_shutdown = store.clone();
    run_ui_app(config, store, wayland, move |controller| {
        if let Ok(mut guard) = ui_slot_ready.lock() {
            *guard = Some(controller.clone());
        }

        // Start Unix socket IPC server for instant `kawaiiclip toggle` from Super+V.
        let ctrl_ipc = controller.clone();
        std::thread::Builder::new()
            .name("kawaiiclip-ipc".into())
            .spawn(move || run_ipc_server(&config_ipc, ctrl_ipc))
            .ok();

        // Register anime girl icon in COSMIC's top panel Status Area.
        let ctrl_toggle = controller.clone();
        let ctrl_clear = controller.clone();
        let ctrl_quit = controller;
        spawn_tray(TrayCallbacks {
            on_toggle: Arc::new(move || ctrl_toggle.send(UiEvent::Toggle)),
            on_clear: Arc::new(move || ctrl_clear.send(UiEvent::ClearUnpinned)),
            on_quit: Arc::new(move || ctrl_quit.send(UiEvent::Quit)),
        });
    });

    if let Ok(guard) = store_shutdown.lock() {
        guard.checkpoint();
    }
}

fn run_ipc_server(config: &AppConfig, ctrl: UiController) {
    let _ = std::fs::remove_file(&config.socket_path);
    let listener = match UnixListener::bind(&config.socket_path) {
        Ok(l) => l,
        Err(err) => {
            eprintln!("Failed to bind IPC socket {:?}: {err}", config.socket_path);
            return;
        }
    };

    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() {
            let cmd = line.trim();
            let ev = match cmd {
                "toggle" => Some(UiEvent::Toggle),
                "show" => Some(UiEvent::Show),
                "hide" => Some(UiEvent::Hide),
                "clear" => Some(UiEvent::ClearUnpinned),
                "quit" => Some(UiEvent::Quit),
                _ => None,
            };
            if let Some(ev) = ev {
                ctrl.send(ev);
            }
            let mut writer = stream;
            let _ = writer.write_all(b"ok\n");
        }
    }
}

fn send_ipc_command(config: &AppConfig, cmd: &str) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(&config.socket_path)?;
    stream.set_read_timeout(Some(IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    stream.write_all(cmd.as_bytes())?;
    stream.write_all(b"\n")?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp)?;
    Ok(resp.trim().to_string())
}

fn spawn_detached_daemon() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}
