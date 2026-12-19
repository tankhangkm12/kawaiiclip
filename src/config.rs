use std::path::PathBuf;

/// Application identifiers and runtime configuration for KawaiiClip.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub blobs_dir: PathBuf,
    pub thumbs_dir: PathBuf,
    pub db_path: PathBuf,
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub max_unpinned_items: usize,
    pub max_image_bytes: usize,
    pub max_text_bytes: usize,
    pub auto_paste: bool,
    pub auto_paste_delay_ms: u64,
    pub margin_bottom: i32,
    pub margin_right: i32,
    pub window_width: i32,
    pub window_height: i32,
}

impl AppConfig {
    /// Builds configuration using standard XDG directories.
    pub fn load() -> Self {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
                PathBuf::from(home).join(".local/share")
            });
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let data_dir = data_home.join("kawaiiclip");
        let blobs_dir = data_dir.join("blobs");
        let thumbs_dir = data_dir.join("thumbs");
        let db_path = data_dir.join("history.db");
        let socket_path = runtime_dir.join("kawaiiclip.sock");
        let lock_path = runtime_dir.join("kawaiiclip.lock");

        let auto_paste_delay_ms = std::env::var("KAWAIICLIP_PASTE_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(40, 1000))
            .unwrap_or(120);

        Self {
            data_dir,
            blobs_dir,
            thumbs_dir,
            db_path,
            socket_path,
            lock_path,
            max_unpinned_items: 200,
            max_image_bytes: 20 * 1024 * 1024,
            max_text_bytes: 2 * 1024 * 1024,
            auto_paste: true,
            auto_paste_delay_ms,
            margin_bottom: 18,
            margin_right: 18,
            window_width: 410,
            window_height: 560,
        }
    }

    /// Ensures the persistent data, blob, and thumbnail directories exist.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.blobs_dir)?;
        std::fs::create_dir_all(&self.thumbs_dir)?;
        Ok(())
    }
}
