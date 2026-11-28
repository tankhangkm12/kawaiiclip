use ksni::blocking::TrayMethods;
use ksni::{Icon, MenuItem, Tray};

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

/// Callbacks triggered from the COSMIC top-panel StatusNotifierItem icon.
#[derive(Clone)]
pub struct TrayCallbacks {
    pub on_toggle: std::sync::Arc<dyn Fn() + Send + Sync>,
    pub on_clear: std::sync::Arc<dyn Fn() + Send + Sync>,
    pub on_quit: std::sync::Arc<dyn Fn() + Send + Sync>,
}

struct KawaiiTray {
    icon_pixmap: Vec<Icon>,
    callbacks: TrayCallbacks,
}

impl Tray for KawaiiTray {
    fn id(&self) -> String {
        "kawaiiclip".into()
    }

    fn title(&self) -> String {
        "KawaiiClip (Super+V)".into()
    }

    fn icon_name(&self) -> String {
        "kawaiiclip".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icon_pixmap.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "KawaiiClip 🌸".into(),
            description: "Bấm để mở lịch sử Clipboard (Super + V)".into(),
            icon_name: "kawaiiclip".into(),
            icon_pixmap: Vec::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.callbacks.on_toggle)();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            MenuItem::Standard(ksni::menu::StandardItem {
                label: "Mở / Ẩn KawaiiClip (Super+V)".into(),
                activate: Box::new(|tray: &mut Self| (tray.callbacks.on_toggle)()),
                ..Default::default()
            }),
            MenuItem::Standard(ksni::menu::StandardItem {
                label: "Xóa lịch sử chưa ghim".into(),
                activate: Box::new(|tray: &mut Self| (tray.callbacks.on_clear)()),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(ksni::menu::StandardItem {
                label: "Thoát KawaiiClip".into(),
                activate: Box::new(|tray: &mut Self| (tray.callbacks.on_quit)()),
                ..Default::default()
            }),
        ]
    }
}

/// Spawns the StatusNotifierItem tray icon integrated into COSMIC's top panel.
pub fn spawn_tray(callbacks: TrayCallbacks) {
    let icon_pixmap = decode_tray_icon();
    std::thread::Builder::new()
        .name("kawaiiclip-tray".into())
        .spawn(move || {
            let tray = KawaiiTray {
                icon_pixmap,
                callbacks,
            };
            match tray.spawn() {
                Ok(_handle) => {
                    // Keep the handle alive inside this background thread.
                    loop {
                        std::thread::park();
                    }
                }
                Err(err) => {
                    eprintln!("Could not register COSMIC tray icon: {err}");
                }
            }
        })
        .ok();
}

fn decode_tray_icon() -> Vec<Icon> {
    let Ok(img) = image::load_from_memory(ICON_PNG) else {
        return Vec::new();
    };
    let mut pixmaps = Vec::new();
    for size in [24u32, 48u32, 64u32] {
        let resized = img
            .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        let mut argb = Vec::with_capacity((size * size * 4) as usize);
        for px in resized.pixels() {
            // StatusNotifierItem expects network-endian ARGB32 bytes.
            argb.push(px[3]);
            argb.push(px[0]);
            argb.push(px[1]);
            argb.push(px[2]);
        }
        pixmaps.push(Icon {
            width: size as i32,
            height: size as i32,
            data: argb,
        });
    }
    pixmaps
}
