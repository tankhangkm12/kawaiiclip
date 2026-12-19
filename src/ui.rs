use crate::config::AppConfig;
use crate::emoji_data::{EMOJIS, KAOMOJIS, QuickGlyph, SYMBOLS};
use crate::store::{ClipKind, ClipStore, ClipSummary, ensure_thumbnail_for_blob};
use crate::wayland_clip::{WaylandCmd, WaylandHandle};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
const MASCOT_PNG: &[u8] = include_bytes!("../assets/mascot.png");
const MAX_THUMB_CACHE_ENTRIES: usize = 64;
const SEARCH_DEBOUNCE_MS: u64 = 100;
const AUTO_HIDE_GRACE_MS: u128 = 300;

const ANIME_CSS: &str = r#"
window.kawaii-window {
    background-color: rgba(21, 16, 33, 0.95);
    border: 1.5px solid rgba(255, 133, 189, 0.62);
    border-radius: 18px;
    color: #f7eef9;
    font-family: "Noto Sans", "Inter", sans-serif;
}

.kawaii-shell {
    padding: 12px;
}

.kawaii-header {
    padding: 2px 4px 8px 4px;
}

.kawaii-avatar {
    border-radius: 10px;
    border: 1.5px solid rgba(126, 232, 250, 0.7);
}

.kawaii-title {
    font-size: 15px;
    font-weight: 800;
    color: #ffd6ea;
}

.kawaii-subtitle {
    font-size: 11px;
    color: #a99ec4;
}

.kawaii-pill-btn {
    background: rgba(255, 126, 182, 0.14);
    border: 1px solid rgba(255, 126, 182, 0.35);
    border-radius: 999px;
    color: #ffb8d9;
    font-size: 11px;
    font-weight: 700;
    padding: 4px 10px;
    min-height: 0;
}

.kawaii-pill-btn:hover {
    background: rgba(255, 126, 182, 0.28);
    border-color: #ff7eb6;
}

.kawaii-pill-btn.active-mode {
    background: rgba(126, 232, 250, 0.22);
    border-color: #7ee8fa;
    color: #bdf5ff;
}

.kawaii-icon-btn {
    background: rgba(255, 255, 255, 0.05);
    border: 1px solid rgba(255, 255, 255, 0.10);
    border-radius: 9px;
    color: #dfd5f0;
    padding: 4px 8px;
    min-height: 0;
    min-width: 0;
    font-size: 12px;
}

.kawaii-icon-btn:hover {
    background: rgba(255, 126, 182, 0.22);
    border-color: rgba(255, 126, 182, 0.55);
    color: #ffffff;
}

.kawaii-tabs {
    background: rgba(34, 27, 53, 0.85);
    border-radius: 12px;
    padding: 4px;
    border: 1px solid rgba(255, 255, 255, 0.07);
}

.kawaii-tab {
    background: transparent;
    border: none;
    border-radius: 9px;
    color: #b7abd1;
    font-size: 12px;
    font-weight: 700;
    padding: 5px 8px;
    min-height: 0;
}

.kawaii-tab:hover {
    color: #ffe3f1;
    background: rgba(255, 255, 255, 0.05);
}

.kawaii-tab.active-tab {
    background: linear-gradient(135deg, rgba(255, 126, 182, 0.34), rgba(126, 232, 250, 0.26));
    color: #ffffff;
    border: 1px solid rgba(255, 166, 209, 0.55);
}

entry.kawaii-search {
    background: rgba(34, 27, 53, 0.92);
    border: 1px solid rgba(169, 158, 196, 0.28);
    border-radius: 11px;
    color: #f9f2fc;
    padding: 6px 10px;
    font-size: 12.5px;
    min-height: 30px;
}

entry.kawaii-search:focus-within {
    border-color: #ff7eb6;
}

list.kawaii-list {
    background: transparent;
}

list.kawaii-list > row {
    background: transparent;
    padding: 0;
    margin: 0 0 7px 0;
    border-radius: 13px;
}

list.kawaii-list > row:selected .kawaii-card,
list.kawaii-list > row:focus .kawaii-card {
    background: rgba(49, 37, 77, 0.98);
    border-color: #7ee8fa;
}

.kawaii-card {
    background: rgba(36, 28, 56, 0.90);
    border: 1px solid rgba(255, 179, 217, 0.16);
    border-radius: 13px;
    padding: 9px 11px;
}

.kawaii-card:hover {
    background: rgba(46, 35, 71, 0.96);
    border-color: rgba(255, 126, 182, 0.58);
}

.kawaii-card.pinned-card {
    border-color: rgba(255, 126, 182, 0.60);
    background: rgba(47, 30, 62, 0.92);
}

.kawaii-card-text {
    color: #f7eef9;
    font-size: 12.5px;
}

.kawaii-badge {
    background: rgba(126, 232, 250, 0.16);
    color: #8eeeff;
    border-radius: 6px;
    padding: 1px 6px;
    font-size: 10px;
    font-weight: 700;
}

.kawaii-pin-badge {
    background: rgba(255, 126, 182, 0.24);
    color: #ffb3d9;
    border-radius: 6px;
    padding: 1px 6px;
    font-size: 10px;
    font-weight: 700;
}

.kawaii-index-badge {
    background: rgba(255, 255, 255, 0.08);
    color: #cbbfe3;
    border-radius: 6px;
    padding: 1px 6px;
    font-size: 10px;
    font-weight: 700;
}

.kawaii-card-action {
    background: rgba(255, 255, 255, 0.05);
    border: 1px solid transparent;
    border-radius: 7px;
    color: #cfc4e6;
    padding: 2px 6px;
    min-height: 0;
    min-width: 0;
    font-size: 11px;
}

.kawaii-card-action:hover {
    background: rgba(255, 126, 182, 0.25);
    border-color: rgba(255, 126, 182, 0.55);
    color: #ffffff;
}

.kawaii-card-action.pinned {
    color: #ff7eb6;
    background: rgba(255, 126, 182, 0.18);
}

.kawaii-glyph-btn {
    background: rgba(36, 28, 56, 0.90);
    border: 1px solid rgba(255, 179, 217, 0.18);
    border-radius: 10px;
    color: #f8effa;
    padding: 6px 8px;
    min-height: 32px;
    min-width: 36px;
}

.kawaii-glyph-btn:hover {
    background: rgba(255, 126, 182, 0.25);
    border-color: #ff7eb6;
}

.kawaii-emoji-btn {
    font-size: 20px;
    padding: 4px;
    min-width: 42px;
    min-height: 40px;
}

.kawaii-kaomoji-btn {
    font-size: 12px;
    padding: 6px 10px;
}

.kawaii-symbol-btn {
    font-size: 15px;
    min-width: 40px;
    min-height: 38px;
}

.kawaii-thumb {
    border-radius: 8px;
}

.kawaii-empty-title {
    font-size: 13.5px;
    font-weight: 700;
    color: #ffd6ea;
}

.kawaii-empty-sub {
    font-size: 11.5px;
    color: #a99ec4;
}

.kawaii-footer {
    padding-top: 6px;
    border-top: 1px solid rgba(255, 255, 255, 0.07);
    font-size: 10.5px;
    color: #a69ac2;
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Clipboard,
    Emoji,
    Kaomoji,
    Symbols,
}

/// Commands received by the GTK4 main loop from IPC/tray/Wayland threads.
#[derive(Debug, Clone)]
pub enum UiEvent {
    Toggle,
    Show,
    Hide,
    Refresh,
    ClearUnpinned,
    Quit,
}

struct EventQueueShared {
    queue: Mutex<VecDeque<UiEvent>>,
    scheduled: AtomicBool,
}

struct MainThreadUi {
    state: Rc<OverlayState>,
    app: gtk4::Application,
    _hold_guard: gio::ApplicationHoldGuard,
}

thread_local! {
    static MAIN_THREAD_UI: RefCell<Option<MainThreadUi>> = const { RefCell::new(None) };
}

/// Event-driven controller that wakes the GTK4 main loop on demand (0% idle CPU).
#[derive(Clone)]
pub struct UiController {
    shared: Arc<EventQueueShared>,
}

impl UiController {
    fn new() -> Self {
        Self {
            shared: Arc::new(EventQueueShared {
                queue: Mutex::new(VecDeque::new()),
                scheduled: AtomicBool::new(false),
            }),
        }
    }

    pub fn send(&self, ev: UiEvent) {
        if let Ok(mut q) = self.shared.queue.lock() {
            q.push_back(ev);
        }
        if !self.shared.scheduled.swap(true, Ordering::AcqRel) {
            let shared = self.shared.clone();
            glib::MainContext::default().invoke(move || {
                drain_ui_events(&shared);
            });
        }
    }
}

fn drain_ui_events(shared: &Arc<EventQueueShared>) {
    loop {
        shared.scheduled.store(false, Ordering::Release);
        let events: Vec<UiEvent> = match shared.queue.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        if events.is_empty() {
            return;
        }
        let mut should_quit = false;
        MAIN_THREAD_UI.with(|slot| {
            let borrow = slot.borrow();
            let Some(ui) = borrow.as_ref() else {
                return;
            };
            for ev in events {
                match ev {
                    UiEvent::Toggle => ui.state.toggle(),
                    UiEvent::Show => ui.state.show(),
                    UiEvent::Hide => ui.state.hide(),
                    UiEvent::Refresh => {
                        if ui.state.is_visible() {
                            ui.state.refresh_view(true);
                        }
                    }
                    UiEvent::ClearUnpinned => {
                        if let Ok(guard) = ui.state.store.lock() {
                            let _ = guard.clear_unpinned();
                        }
                        ui.state.thumb_cache.borrow_mut().clear();
                        if ui.state.is_visible() {
                            ui.state.refresh_view(false);
                        }
                    }
                    UiEvent::Quit => {
                        if let Ok(guard) = ui.state.store.lock() {
                            guard.checkpoint();
                        }
                        ui.app.quit();
                        should_quit = true;
                        break;
                    }
                }
            }
        });
        if should_quit {
            MAIN_THREAD_UI.with(|slot| {
                *slot.borrow_mut() = None;
            });
            return;
        }
        // Re-check if more events arrived while processing.
        let has_more = shared
            .queue
            .lock()
            .map(|q| !q.is_empty())
            .unwrap_or(false);
        if !has_more {
            return;
        }
    }
}

/// Runs the GTK4 application on the main thread (blocking until quit).
pub fn run_ui_app<F>(
    config: AppConfig,
    store: Arc<Mutex<ClipStore>>,
    wayland: WaylandHandle,
    on_ready: F,
) where
    F: FnOnce(UiController) + 'static,
{
    let app = gtk4::Application::builder()
        .application_id("io.github.tankhangkm12.kawaiiclip")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let ready_cell = RefCell::new(Some(on_ready));

    app.connect_activate(move |app| {
        let hold_guard = app.hold();
        install_css();

        let controller = UiController::new();
        let state = OverlayState::new(
            app,
            config.clone(),
            store.clone(),
            wayland.clone(),
        );

        MAIN_THREAD_UI.with(|slot| {
            *slot.borrow_mut() = Some(MainThreadUi {
                state,
                app: app.clone(),
                _hold_guard: hold_guard,
            });
        });

        if let Some(cb) = ready_cell.borrow_mut().take() {
            cb(controller);
        }
    });

    app.run_with_args::<&str>(&[]);
}

struct OverlayState {
    window: gtk4::ApplicationWindow,
    config: AppConfig,
    store: Arc<Mutex<ClipStore>>,
    wayland: WaylandHandle,

    active_tab: Cell<ActiveTab>,
    term_paste_mode: Cell<bool>,
    suppress_search_signal: Cell<bool>,
    search_debounce_id: RefCell<Option<glib::SourceId>>,
    shown_at: RefCell<Option<Instant>>,
    current_items: RefCell<Vec<ClipSummary>>,
    thumb_cache: RefCell<HashMap<String, gdk::Texture>>,

    search_entry: gtk4::SearchEntry,
    count_label: gtk4::Label,
    term_btn: gtk4::Button,
    clear_btn: gtk4::Button,
    tab_btns: [gtk4::Button; 4],
    content_stack: gtk4::Stack,
    clip_list: gtk4::ListBox,
    glyph_flow: gtk4::FlowBox,
    empty_box: gtk4::Box,
    clip_scroll: gtk4::ScrolledWindow,
}

impl OverlayState {
    fn new(
        app: &gtk4::Application,
        config: AppConfig,
        store: Arc<Mutex<ClipStore>>,
        wayland: WaylandHandle,
    ) -> Rc<Self> {
        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("KawaiiClip")
            .default_width(config.window_width)
            .default_height(config.window_height)
            .resizable(false)
            .decorated(false)
            .build();
        window.add_css_class("kawaii-window");

        // Configure native COSMIC Wayland Layer-Shell positioning (bottom-right corner like Windows).
        window.init_layer_shell();
        window.set_namespace(Some("kawaiiclip"));
        window.set_layer(Layer::Overlay);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Right, true);
        window.set_margin(Edge::Bottom, config.margin_bottom);
        window.set_margin(Edge::Right, config.margin_right);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::None);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        root.add_css_class("kawaii-shell");
        window.set_child(Some(&root));

        // Header
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        header.add_css_class("kawaii-header");
        header.set_valign(gtk4::Align::Start);

        let avatar = gtk4::Image::new();
        avatar.add_css_class("kawaii-avatar");
        avatar.set_pixel_size(38);
        avatar.set_valign(gtk4::Align::Center);
        avatar.set_halign(gtk4::Align::Center);
        if let Some(tex) = texture_from_bytes(ICON_PNG) {
            avatar.set_paintable(Some(&tex));
        }

        let title_col = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        title_col.set_hexpand(true);
        title_col.set_valign(gtk4::Align::Center);
        let title_lbl = gtk4::Label::new(Some("KawaiiClip ✿"));
        title_lbl.add_css_class("kawaii-title");
        title_lbl.set_halign(gtk4::Align::Start);

        let count_label = gtk4::Label::new(Some("0 mục"));
        count_label.add_css_class("kawaii-subtitle");
        count_label.set_halign(gtk4::Align::Start);
        title_col.append(&title_lbl);
        title_col.append(&count_label);

        let term_btn = gtk4::Button::with_label("Ctrl+V");
        term_btn.add_css_class("kawaii-pill-btn");
        term_btn.set_valign(gtk4::Align::Center);
        term_btn.set_tooltip_text(Some(
            "Chuyển chế độ Auto-Paste: Ctrl+V (App thường) / Ctrl+Shift+V (Terminal)",
        ));

        let clear_btn = gtk4::Button::with_label("Clear all");
        clear_btn.add_css_class("kawaii-pill-btn");
        clear_btn.set_valign(gtk4::Align::Center);
        clear_btn.set_tooltip_text(Some("Xóa hết lịch sử (giữ lại các mục đã ghim 📌)"));

        let close_btn = gtk4::Button::with_label("✕");
        close_btn.add_css_class("kawaii-icon-btn");
        close_btn.set_valign(gtk4::Align::Center);
        close_btn.set_tooltip_text(Some("Đóng (Esc)"));

        header.append(&avatar);
        header.append(&title_col);
        header.append(&term_btn);
        header.append(&clear_btn);
        header.append(&close_btn);
        root.append(&header);

        // Tabs bar
        let tabs_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        tabs_box.add_css_class("kawaii-tabs");
        tabs_box.set_homogeneous(true);

        let t_clip = gtk4::Button::with_label("📋 Clipboard");
        let t_emoji = gtk4::Button::with_label("✨ Emoji");
        let t_kaomoji = gtk4::Button::with_label("🌸 Kaomoji");
        let t_symbols = gtk4::Button::with_label("✦ Symbols");
        for btn in [&t_clip, &t_emoji, &t_kaomoji, &t_symbols] {
            btn.add_css_class("kawaii-tab");
            tabs_box.append(btn);
        }
        t_clip.add_css_class("active-tab");
        root.append(&tabs_box);

        // Search box
        let search_entry = gtk4::SearchEntry::new();
        search_entry.add_css_class("kawaii-search");
        search_entry.set_placeholder_text(Some(
            "Tìm nhanh (Ctrl+F hoặc /)... clipboard, emoji, kaomoji",
        ));
        root.append(&search_entry);

        // Content Stack
        let content_stack = gtk4::Stack::new();
        content_stack.set_vexpand(true);

        // Clipboard List + Empty State
        let clip_page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let clip_scroll = gtk4::ScrolledWindow::new();
        clip_scroll.set_vexpand(true);
        clip_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);

        let clip_list = gtk4::ListBox::new();
        clip_list.add_css_class("kawaii-list");
        clip_list.set_selection_mode(gtk4::SelectionMode::Single);
        clip_scroll.set_child(Some(&clip_list));

        let empty_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        empty_box.set_valign(gtk4::Align::Center);
        empty_box.set_halign(gtk4::Align::Center);
        empty_box.set_vexpand(true);

        let mascot = gtk4::Image::new();
        mascot.set_pixel_size(150);
        mascot.set_halign(gtk4::Align::Center);
        mascot.set_valign(gtk4::Align::Center);
        if let Some(tex) = texture_from_bytes(MASCOT_PNG) {
            mascot.set_paintable(Some(&tex));
        }
        let empty_title = gtk4::Label::new(Some("Chưa có gì trong clipboard đâu senpai~ (◕‿◕✿)"));
        empty_title.add_css_class("kawaii-empty-title");
        let empty_sub = gtk4::Label::new(Some("Copy chữ hoặc ảnh bất kỳ, mình sẽ giữ giùm bạn!"));
        empty_sub.add_css_class("kawaii-empty-sub");
        empty_box.append(&mascot);
        empty_box.append(&empty_title);
        empty_box.append(&empty_sub);

        clip_page.append(&clip_scroll);
        clip_page.append(&empty_box);
        content_stack.add_named(&clip_page, Some("clipboard"));

        // Glyph Grid (Emoji / Kaomoji / Symbols)
        let glyph_scroll = gtk4::ScrolledWindow::new();
        glyph_scroll.set_vexpand(true);
        glyph_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        let glyph_flow = gtk4::FlowBox::new();
        glyph_flow.set_valign(gtk4::Align::Start);
        glyph_flow.set_selection_mode(gtk4::SelectionMode::None);
        glyph_flow.set_row_spacing(6);
        glyph_flow.set_column_spacing(6);
        glyph_scroll.set_child(Some(&glyph_flow));
        content_stack.add_named(&glyph_scroll, Some("glyphs"));

        root.append(&content_stack);

        // Footer hint
        let footer = gtk4::Label::new(Some(
            "Ctrl+F / /: tìm · Enter: dán · Shift+Enter: Terminal · Alt+1-9: nhanh · Esc: đóng",
        ));
        footer.add_css_class("kawaii-footer");
        footer.set_halign(gtk4::Align::Start);
        root.append(&footer);

        let state = Rc::new(Self {
            window,
            config,
            store,
            wayland,
            active_tab: Cell::new(ActiveTab::Clipboard),
            term_paste_mode: Cell::new(false),
            suppress_search_signal: Cell::new(false),
            search_debounce_id: RefCell::new(None),
            shown_at: RefCell::new(None),
            current_items: RefCell::new(Vec::new()),
            thumb_cache: RefCell::new(HashMap::new()),
            search_entry,
            count_label,
            term_btn,
            clear_btn,
            tab_btns: [t_clip, t_emoji, t_kaomoji, t_symbols],
            content_stack,
            clip_list,
            glyph_flow,
            empty_box,
            clip_scroll,
        });

        state.wire_events();
        state
    }

    fn wire_events(self: &Rc<Self>) {
        // Close button
        {
            let st = self.clone();
            if let Some(btn) = self
                .window
                .child()
                .and_then(|c| c.first_child())
                .and_then(|h| h.last_child())
                .and_then(|w| w.downcast::<gtk4::Button>().ok())
            {
                btn.connect_clicked(move |_| st.hide());
            }
        }

        // Terminal paste mode toggle
        {
            let st = self.clone();
            self.term_btn.connect_clicked(move |btn| {
                let next = !st.term_paste_mode.get();
                st.term_paste_mode.set(next);
                if next {
                    btn.set_label("Ctrl+Shift+V");
                    btn.add_css_class("active-mode");
                } else {
                    btn.set_label("Ctrl+V");
                    btn.remove_css_class("active-mode");
                }
            });
        }

        // Clear all unpinned
        {
            let st = self.clone();
            self.clear_btn.connect_clicked(move |_| {
                if let Ok(guard) = st.store.lock() {
                    let _ = guard.clear_unpinned();
                }
                st.thumb_cache.borrow_mut().clear();
                st.refresh_view(false);
            });
        }

        // Tabs
        let tabs = [
            ActiveTab::Clipboard,
            ActiveTab::Emoji,
            ActiveTab::Kaomoji,
            ActiveTab::Symbols,
        ];
        for (idx, tab) in tabs.into_iter().enumerate() {
            let st = self.clone();
            self.tab_btns[idx].connect_clicked(move |_| {
                st.set_tab(tab);
            });
        }

        // Debounced search filter
        {
            let st = self.clone();
            self.search_entry.connect_search_changed(move |_| {
                if st.suppress_search_signal.get() {
                    return;
                }
                if let Some(prev) = st.search_debounce_id.borrow_mut().take() {
                    prev.remove();
                }
                let st_timer = st.clone();
                let source_id = glib::timeout_add_local_once(
                    Duration::from_millis(SEARCH_DEBOUNCE_MS),
                    move || {
                        *st_timer.search_debounce_id.borrow_mut() = None;
                        st_timer.refresh_view(false);
                    },
                );
                *st.search_debounce_id.borrow_mut() = Some(source_id);
            });
        }

        // Row activated in ListBox (click or Enter)
        {
            let st = self.clone();
            self.clip_list.connect_row_activated(move |_, row| {
                let idx = row.index();
                if idx >= 0 {
                    st.paste_index(idx as usize, false, None);
                }
            });
        }

        // Auto-hide when losing focus (with grace period after mapping)
        {
            let st = self.clone();
            self.window.connect_is_active_notify(move |win| {
                if !win.is_active() && win.is_visible() {
                    let allow_hide = st
                        .shown_at
                        .borrow()
                        .is_some_and(|t| t.elapsed().as_millis() > AUTO_HIDE_GRACE_MS);
                    if allow_hide {
                        st.hide();
                    }
                }
            });
        }

        // Global keyboard handler on window
        {
            let st = self.clone();
            let key_ctrl = gtk4::EventControllerKey::new();
            key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
            key_ctrl.connect_key_pressed(move |_, keyval, _, modifiers| {
                if keyval == gdk::Key::Escape {
                    st.hide();
                    return glib::Propagation::Stop;
                }

                // Ctrl+F focuses the search box from any tab
                if modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                    && (keyval == gdk::Key::f || keyval == gdk::Key::F)
                {
                    st.search_entry.grab_focus();
                    return glib::Propagation::Stop;
                }

                // Alt+1..9 always quick-pastes in Clipboard tab (even while searching)
                if modifiers.contains(gdk::ModifierType::ALT_MASK) {
                    if let Some(num) = keyval_to_1_9(keyval) {
                        st.paste_index(
                            num - 1,
                            false,
                            Some(modifiers.contains(gdk::ModifierType::SHIFT_MASK)),
                        );
                        return glib::Propagation::Stop;
                    }
                }

                let search_focused = st.is_search_focused();

                // '/' focuses search when not already typing inside the search entry
                if !search_focused && keyval == gdk::Key::slash {
                    st.search_entry.grab_focus();
                    return glib::Propagation::Stop;
                }

                if st.active_tab.get() == ActiveTab::Clipboard {
                    if keyval == gdk::Key::Down {
                        st.move_selection(1);
                        return glib::Propagation::Stop;
                    }
                    if keyval == gdk::Key::Up {
                        st.move_selection(-1);
                        return glib::Propagation::Stop;
                    }
                    if keyval == gdk::Key::Return || keyval == gdk::Key::KP_Enter {
                        let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
                        let idx = st
                            .clip_list
                            .selected_row()
                            .map(|r| r.index().max(0) as usize)
                            .unwrap_or(0);
                        st.paste_index(idx, false, if shift { Some(true) } else { None });
                        return glib::Propagation::Stop;
                    }
                    if !search_focused {
                        if let Some(num) = keyval_to_1_9(keyval) {
                            st.paste_index(num - 1, false, None);
                            return glib::Propagation::Stop;
                        }
                        if keyval == gdk::Key::Delete {
                            if let Some(row) = st.clip_list.selected_row() {
                                let idx = row.index();
                                if idx >= 0 {
                                    st.delete_index(idx as usize);
                                    return glib::Propagation::Stop;
                                }
                            }
                        }
                    }
                }

                glib::Propagation::Proceed
            });
            self.window.add_controller(key_ctrl);
        }
    }

    fn set_tab(self: &Rc<Self>, tab: ActiveTab) {
        self.active_tab.set(tab);
        let active_idx = match tab {
            ActiveTab::Clipboard => 0,
            ActiveTab::Emoji => 1,
            ActiveTab::Kaomoji => 2,
            ActiveTab::Symbols => 3,
        };
        for (i, btn) in self.tab_btns.iter().enumerate() {
            if i == active_idx {
                btn.add_css_class("active-tab");
            } else {
                btn.remove_css_class("active-tab");
            }
        }
        self.clear_btn.set_visible(tab == ActiveTab::Clipboard);
        self.refresh_view(false);
    }

    fn is_visible(&self) -> bool {
        self.window.is_visible()
    }

    fn is_search_focused(&self) -> bool {
        if self.search_entry.has_focus() || self.search_entry.focus_child().is_some() {
            return true;
        }
        gtk4::prelude::RootExt::focus(&self.window)
            .is_some_and(|w| w.is_ancestor(&self.search_entry))
    }

    fn toggle(self: &Rc<Self>) {
        if self.window.is_visible() {
            self.hide();
        } else {
            self.show();
        }
    }

    fn show(self: &Rc<Self>) {
        *self.shown_at.borrow_mut() = Some(Instant::now());
        if let Some(prev) = self.search_debounce_id.borrow_mut().take() {
            prev.remove();
        }
        // Suppress search_changed signal so we only refresh ONCE instead of twice.
        self.suppress_search_signal.set(true);
        self.search_entry.set_text("");
        self.suppress_search_signal.set(false);

        self.set_tab(ActiveTab::Clipboard);
        self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        self.window.set_visible(true);
        self.window.present();
        if let Some(first) = self.clip_list.row_at_index(0) {
            self.clip_list.select_row(Some(&first));
            first.grab_focus();
        } else {
            self.search_entry.grab_focus();
        }
    }

    fn hide(&self) {
        if let Some(prev) = self.search_debounce_id.borrow_mut().take() {
            prev.remove();
        }
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.window.set_visible(false);
    }

    fn move_selection(&self, delta: i32) {
        let count = self.current_items.borrow().len() as i32;
        if count <= 0 {
            return;
        }
        let curr = self
            .clip_list
            .selected_row()
            .map(|r| r.index())
            .unwrap_or(0);
        let next = (curr + delta).clamp(0, count - 1);
        if let Some(row) = self.clip_list.row_at_index(next) {
            self.clip_list.select_row(Some(&row));
            row.grab_focus();
        }
    }

    fn paste_by_id(&self, id: i64, plain_text: bool, shift_override: Option<bool>) {
        let full_item = match self.store.lock() {
            Ok(guard) => {
                let item = guard.get(id).ok().flatten();
                if item.is_some() {
                    let _ = guard.touch(id);
                }
                item
            }
            Err(_) => None,
        };
        let Some(item) = full_item else {
            return;
        };
        let use_shift = shift_override.unwrap_or_else(|| self.term_paste_mode.get());
        self.hide();
        self.wayland.send(WaylandCmd::SetClipboard {
            item,
            plain_text,
            auto_paste: self.config.auto_paste,
            use_shift_paste: use_shift,
        });
    }

    fn paste_index(&self, idx: usize, plain_text: bool, shift_override: Option<bool>) {
        let id = {
            let items = self.current_items.borrow();
            items.get(idx).map(|i| i.id)
        };
        if let Some(id) = id {
            self.paste_by_id(id, plain_text, shift_override);
        }
    }

    fn delete_index(self: &Rc<Self>, idx: usize) {
        let id = {
            let items = self.current_items.borrow();
            items.get(idx).map(|i| i.id)
        };
        if let Some(id) = id {
            if let Ok(guard) = self.store.lock() {
                let _ = guard.delete(id);
            }
            self.refresh_view(true);
        }
    }

    fn refresh_view(self: &Rc<Self>, preserve_position: bool) {
        let query = self.search_entry.text().to_string();
        let tab = self.active_tab.get();

        if tab == ActiveTab::Clipboard {
            self.content_stack.set_visible_child_name("clipboard");
            self.refresh_clipboard_list(&query, preserve_position);
        } else {
            self.content_stack.set_visible_child_name("glyphs");
            self.refresh_glyphs(tab, &query);
        }
    }

    fn refresh_clipboard_list(self: &Rc<Self>, query: &str, preserve_position: bool) {
        let prev_idx = if preserve_position {
            self.clip_list.selected_row().map(|r| r.index().max(0))
        } else {
            None
        };
        let prev_scroll = if preserve_position {
            Some(self.clip_scroll.vadjustment().value())
        } else {
            None
        };

        while let Some(child) = self.clip_list.first_child() {
            self.clip_list.remove(&child);
        }

        let (items, total_count) = match self.store.lock() {
            Ok(guard) => {
                let items = guard.list_summaries(Some(query), 120).unwrap_or_default();
                let count = guard.count().unwrap_or(items.len());
                (items, count)
            }
            Err(_) => (Vec::new(), 0),
        };

        self.count_label
            .set_text(&format!("{total_count} mục đã lưu"));
        let is_empty = items.is_empty();
        self.clip_scroll.set_visible(!is_empty);
        self.empty_box.set_visible(is_empty);

        for (idx, item) in items.iter().enumerate() {
            let row = self.build_clip_row(idx, item);
            self.clip_list.append(&row);
        }

        let count = items.len() as i32;
        *self.current_items.borrow_mut() = items;

        if count > 0 {
            let target_idx = prev_idx.map(|i| i.min(count - 1)).unwrap_or(0);
            if let Some(row) = self.clip_list.row_at_index(target_idx) {
                self.clip_list.select_row(Some(&row));
            }
            if let Some(val) = prev_scroll {
                let adj = self.clip_scroll.vadjustment();
                glib::idle_add_local_once(move || {
                    adj.set_value(val);
                });
            }
        }
    }

    fn load_thumbnail_texture(&self, item: &ClipSummary) -> Option<gdk::Texture> {
        if let Some(tex) = self.thumb_cache.borrow().get(&item.content_hash) {
            return Some(tex.clone());
        }

        let blob_path = item.blob_path.as_deref()?;
        let thumb_path = ensure_thumbnail_for_blob(
            &self.config.thumbs_dir,
            &item.content_hash,
            Path::new(blob_path),
        );
        let load_path = thumb_path.as_deref().unwrap_or_else(|| Path::new(blob_path));
        let tex = gdk::Texture::from_file(&gio::File::for_path(load_path)).ok()?;

        let mut cache = self.thumb_cache.borrow_mut();
        if cache.len() >= MAX_THUMB_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(item.content_hash.clone(), tex.clone());
        Some(tex)
    }

    fn build_clip_row(self: &Rc<Self>, idx: usize, item: &ClipSummary) -> gtk4::ListBoxRow {
        let row = gtk4::ListBoxRow::new();
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        card.add_css_class("kawaii-card");
        if item.pinned {
            card.add_css_class("pinned-card");
        }

        // Top meta row + action buttons
        let meta_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        if idx < 9 {
            let num_badge = gtk4::Label::new(Some(&format!("{}", idx + 1)));
            num_badge.add_css_class("kawaii-index-badge");
            meta_row.append(&num_badge);
        }
        if item.pinned {
            let pin_badge = gtk4::Label::new(Some("📌 Đã ghim"));
            pin_badge.add_css_class("kawaii-pin-badge");
            meta_row.append(&pin_badge);
        }
        let kind_text = match item.kind {
            ClipKind::Image => "Ảnh",
            ClipKind::Html => "HTML",
            ClipKind::Text => "Text",
        };
        let kind_badge = gtk4::Label::new(Some(kind_text));
        kind_badge.add_css_class("kawaii-badge");
        meta_row.append(&kind_badge);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        meta_row.append(&spacer);

        // Plain-text paste action for Text/HTML
        if item.kind != ClipKind::Image {
            let plain_btn = gtk4::Button::with_label("Aa");
            plain_btn.add_css_class("kawaii-card-action");
            plain_btn.set_tooltip_text(Some("Dán dạng chữ thuần (bỏ định dạng)"));
            let st = self.clone();
            let id = item.id;
            plain_btn.connect_clicked(move |_| {
                st.paste_by_id(id, true, None);
            });
            meta_row.append(&plain_btn);
        }

        // Pin button
        let pin_btn = gtk4::Button::with_label(if item.pinned { "📌" } else { "☆" });
        pin_btn.add_css_class("kawaii-card-action");
        if item.pinned {
            pin_btn.add_css_class("pinned");
        }
        pin_btn.set_tooltip_text(Some(if item.pinned { "Bỏ ghim" } else { "Ghim lại" }));
        {
            let st = self.clone();
            let id = item.id;
            pin_btn.connect_clicked(move |_| {
                if let Ok(guard) = st.store.lock() {
                    let _ = guard.toggle_pin(id);
                }
                st.refresh_view(true);
            });
        }
        meta_row.append(&pin_btn);

        // Delete button
        let del_btn = gtk4::Button::with_label("✕");
        del_btn.add_css_class("kawaii-card-action");
        del_btn.set_tooltip_text(Some("Xóa mục này"));
        {
            let st = self.clone();
            let id = item.id;
            let hash = item.content_hash.clone();
            del_btn.connect_clicked(move |_| {
                if let Ok(guard) = st.store.lock() {
                    let _ = guard.delete(id);
                }
                st.thumb_cache.borrow_mut().remove(&hash);
                st.refresh_view(true);
            });
        }
        meta_row.append(&del_btn);
        card.append(&meta_row);

        // Content preview
        if item.kind == ClipKind::Image {
            if let Some(tex) = self.load_thumbnail_texture(item) {
                let pic = gtk4::Picture::for_paintable(&tex);
                pic.add_css_class("kawaii-thumb");
                pic.set_can_shrink(true);
                pic.set_content_fit(gtk4::ContentFit::Contain);
                pic.set_size_request(-1, 105);
                pic.set_halign(gtk4::Align::Fill);
                card.append(&pic);
            } else {
                let lbl = gtk4::Label::new(Some(&item.preview));
                lbl.add_css_class("kawaii-card-text");
                lbl.set_halign(gtk4::Align::Start);
                card.append(&lbl);
            }
        } else {
            let lbl = gtk4::Label::new(Some(&item.preview));
            lbl.add_css_class("kawaii-card-text");
            lbl.set_halign(gtk4::Align::Start);
            lbl.set_xalign(0.0);
            lbl.set_wrap(true);
            lbl.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            lbl.set_lines(3);
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            card.append(&lbl);
        }

        row.set_child(Some(&card));
        row
    }

    fn refresh_glyphs(self: &Rc<Self>, tab: ActiveTab, query: &str) {
        while let Some(child) = self.glyph_flow.first_child() {
            self.glyph_flow.remove(&child);
        }

        let (list, extra_class): (&[QuickGlyph], &str) = match tab {
            ActiveTab::Emoji => (EMOJIS, "kawaii-emoji-btn"),
            ActiveTab::Kaomoji => (KAOMOJIS, "kawaii-kaomoji-btn"),
            _ => (SYMBOLS, "kawaii-symbol-btn"),
        };
        let q = query.trim().to_lowercase();
        let mut shown = 0usize;

        for entry in list {
            if !q.is_empty()
                && !entry.value.to_lowercase().contains(&q)
                && !entry.keywords.to_lowercase().contains(&q)
            {
                continue;
            }
            let btn = gtk4::Button::with_label(entry.value);
            btn.add_css_class("kawaii-glyph-btn");
            btn.add_css_class(extra_class);
            btn.set_tooltip_text(Some(entry.keywords));
            let st = self.clone();
            let value = entry.value.to_string();
            btn.connect_clicked(move |_| {
                let use_shift = st.term_paste_mode.get();
                st.hide();
                st.wayland.send(WaylandCmd::SetText {
                    text: value.clone(),
                    auto_paste: st.config.auto_paste,
                    use_shift_paste: use_shift,
                });
            });
            self.glyph_flow.insert(&btn, -1);
            shown += 1;
        }
        self.count_label.set_text(&format!("{shown} ký tự nhanh"));
    }
}

fn install_css() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(ANIME_CSS);
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn texture_from_bytes(bytes: &[u8]) -> Option<gdk::Texture> {
    let gbytes = glib::Bytes::from(bytes);
    gdk::Texture::from_bytes(&gbytes).ok()
}

fn keyval_to_1_9(keyval: gdk::Key) -> Option<usize> {
    match keyval {
        gdk::Key::_1 | gdk::Key::KP_1 => Some(1),
        gdk::Key::_2 | gdk::Key::KP_2 => Some(2),
        gdk::Key::_3 | gdk::Key::KP_3 => Some(3),
        gdk::Key::_4 | gdk::Key::KP_4 => Some(4),
        gdk::Key::_5 | gdk::Key::KP_5 => Some(5),
        gdk::Key::_6 | gdk::Key::KP_6 => Some(6),
        gdk::Key::_7 | gdk::Key::KP_7 => Some(7),
        gdk::Key::_8 | gdk::Key::KP_8 => Some(8),
        gdk::Key::_9 | gdk::Key::KP_9 => Some(9),
        _ => None,
    }
}
