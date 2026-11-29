<div align="center">
  <img src="assets/icon.png" alt="KawaiiClip Icon" width="128" />
  <h1>KawaiiClip</h1>
  <p><strong>A native Wayland / COSMIC OS-integrated clipboard manager with Windows <code>Win + V</code> workflow and anime-girl styling.</strong></p>
</div>

---

KawaiiClip runs silently in the background as a `systemd --user` daemon, captures your clipboard history directly over Wayland (`ext_data_control_manager_v1`), renders a borderless corner overlay via `zwlr_layer_shell_v1` (never appearing in your dock or taskbar), registers an anime-girl tray icon in your panel, and automatically pastes your selected item into the active window.

<div align="center">
  <img src="assets/mascot.png" alt="KawaiiClip Mascot" width="200" />
</div>

## Features

- **Native OS Integration (No Separate App Window)**
  - Runs as a background `systemd --user` service tied to `cosmic-session.target` / `graphical-session.target`.
  - Uses **Wayland Layer-Shell** (`gtk4-layer-shell` / `Overlay` layer) anchored to the **bottom-right corner** like Windows `Win + V`.
  - Displays a custom anime-girl icon in the top panel via **StatusNotifierItem** (`org.kde.StatusNotifierItem`).
  - Instant `Super + V` toggling via Unix domain socket IPC (`$XDG_RUNTIME_DIR/kawaiiclip.sock`).
- **Full Windows `Win + V` Experience**
  - **Clipboard History**: Captures **Text**, **Rich Text (HTML)**, and **Images** (`PNG`, `JPEG`, `WebP`).
  - **Auto-Paste**: Copies the chosen item back to the clipboard, closes the overlay, returns focus to your previous window, and simulates `Ctrl + V` via `zwp_virtual_keyboard_manager_v1` (with `ydotool` fallback).
  - **Terminal Paste Mode**: Toggle `Ctrl+V` / `Ctrl+Shift+V` in the header or press **`Shift + Enter`** to paste into terminals like `cosmic-term`, `kitty`, or `alacritty`.
  - **Pin / Unpin**: Keep important snippets across restarts and `Clear all`.
  - **Paste as Plain Text (`Aa`)**: Strip HTML formatting when pasting rich text.
  - **Emoji, Kaomoji & Symbols Tabs**: Built-in searchable tabs right inside the popup.
  - **Privacy & Deduplication**: Deduplicates repeated copies in SQLite (`~/.local/share/kawaiiclip/history.db`), stores image blobs locally, and skips sensitive entries marked with `x-kde-passwordManagerHint=secret`.

---

## Requirements

- **Wayland Compositor** supporting:
  - `ext_data_control_manager_v1` (COSMIC, Sway, Hyprland, Niri, etc.)
  - `zwlr_layer_shell_v1`
  - `zwp_virtual_keyboard_manager_v1` (or `ydotool` running for auto-paste)
- **System Dependencies**:
  - Rust toolchain (`rustc` + `cargo`, Rust 1.86+ / Edition 2024)
  - `gtk4` (`>= 4.16`)
  - `gtk4-layer-shell` (`>= 1.3`)
  - `sqlite`
  - `pkg-config` / `gcc`
  - *(Optional fallback for auto-paste)* `ydotool`

### Installing Dependencies

**Arch Linux / CachyOS:**
```bash
sudo pacman -S --needed rust gtk4 gtk4-layer-shell sqlite pkgconf gcc ydotool
```

**Fedora:**
```bash
sudo dnf install rust cargo gtk4-devel gtk4-layer-shell-devel sqlite-devel pkgconf gcc ydotool
```

**Ubuntu / Debian (24.10+ / Sid with GTK4 >= 4.16 & gtk4-layer-shell):**
```bash
sudo apt install cargo rustc libgtk-4-dev libgtk4-layer-shell-dev libsqlite3-dev pkg-config gcc ydotool
```

---

## Quick Install

### Option 1: Prebuilt Binary (GitHub Releases — No Rust Toolchain Needed)

Download the latest `linux-x86_64` archive from the [Releases page](https://github.com/tankhangkm12/kawaiiclip/releases):

```bash
curl -LO https://github.com/tankhangkm12/kawaiiclip/releases/latest/download/kawaiiclip-v0.1.0-linux-x86_64.tar.gz
tar -xzf kawaiiclip-v0.1.0-linux-x86_64.tar.gz
cd kawaiiclip-v0.1.0-linux-x86_64
./install.sh
```

*(Make sure runtime libraries `gtk4`, `gtk4-layer-shell`, and `sqlite` are installed.)*

### Option 2: Build from Source

```bash
git clone https://github.com/tankhangkm12/kawaiiclip.git
cd kawaiiclip
chmod +x install.sh
./install.sh
```

Then bind **`Super + V`** to toggle KawaiiClip (see [Shortcut Setup](#3-bind-super--v-shortcut)).

---

## Manual Installation

### 1. Build & Install Binary and Icon

```bash
git clone https://github.com/tankhangkm12/kawaiiclip.git
cd kawaiiclip
cargo build --release

install -Dm755 target/release/kawaiiclip ~/.local/bin/kawaiiclip
install -Dm644 assets/icon.png ~/.local/share/icons/hicolor/512x512/apps/kawaiiclip.png
gtk-update-icon-cache -f ~/.local/share/icons/hicolor/ 2>/dev/null || true
```

Make sure `~/.local/bin` is in your `$PATH`.

### 2. Enable Background Daemon (`systemd --user`)

Create `~/.config/systemd/user/kawaiiclip.service`:

```ini
[Unit]
Description=KawaiiClip Native COSMIC Clipboard Manager
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=simple
ExecStart=%h/.local/bin/kawaiiclip daemon
Restart=on-failure
RestartSec=2

[Install]
WantedBy=cosmic-session.target
```

> **Note:** On non-COSMIC Wayland desktops (e.g., Sway or Hyprland), change `WantedBy=cosmic-session.target` to `WantedBy=graphical-session.target`.

Enable and start the service:

```bash
systemctl --user daemon-reload
systemctl --user enable --now kawaiiclip.service
kawaiiclip status
```

### 3. Bind `Super + V` Shortcut

**On COSMIC Desktop:**
- Open **COSMIC Settings → Keyboard → Custom Shortcuts → Add shortcut**
  - **Name:** `KawaiiClip`
  - **Command:** `/home/<your-username>/.local/bin/kawaiiclip toggle`
  - **Shortcut:** `Super + V`

Or add the entry directly to `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom`:

```ron
    (
        modifiers: [
            Super,
        ],
        key: "v",
    ): Spawn("/home/<your-username>/.local/bin/kawaiiclip toggle"),
```

**On Hyprland (`~/.config/hypr/hyprland.conf`):**
```ini
bind = SUPER, V, exec, ~/.local/bin/kawaiiclip toggle
```

**On Sway (`~/.config/sway/config`):**
```ini
bindsym $mod+v exec ~/.local/bin/kawaiiclip toggle
```

---

## Keyboard Shortcuts Inside KawaiiClip

| Key | Action |
| --- | --- |
| `Ctrl + F` / `/` | Focus the search bar |
| `↑` / `↓` | Move selection |
| `Enter` / Click | Copy & auto-paste (`Ctrl+V`, or `Ctrl+Shift+V` if Terminal mode is active) |
| `Shift + Enter` | Copy & auto-paste with `Ctrl+Shift+V` (for terminals) |
| `1` – `9` | Quick-paste item #1–9 (when not typing in the search bar) |
| `Alt + 1` – `9` | Quick-paste item #1–9 anytime (even while searching) |
| `Delete` | Delete selected clipboard entry |
| `Esc` / Click outside | Close overlay |

---

## CLI Commands & Service Management

```bash
kawaiiclip toggle   # Toggle popup overlay (auto-starts daemon if needed)
kawaiiclip show     # Show overlay
kawaiiclip hide     # Hide overlay
kawaiiclip clear    # Clear unpinned items
kawaiiclip status   # Check if daemon is running
kawaiiclip quit     # Stop daemon

# Systemd service logs & status
systemctl --user status kawaiiclip.service
journalctl --user -u kawaiiclip.service -f
```

---

## Uninstall

```bash
systemctl --user disable --now kawaiiclip.service
rm -f ~/.config/systemd/user/kawaiiclip.service
systemctl --user daemon-reload
rm -f ~/.local/bin/kawaiiclip
rm -f ~/.local/share/icons/hicolor/512x512/apps/kawaiiclip.png
rm -rf ~/.local/share/kawaiiclip   # Optional: removes saved clipboard history
```
