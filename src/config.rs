use crate::{hotkeys, quality::Quality};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Player {
    #[default]
    Auto,
    Yandex,
    Spotify,
}
impl Player {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто",
            Self::Yandex => "Яндекс Музыка",
            Self::Spotify => "Spotify",
        }
    }
}

use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoder {
    #[default]
    Auto,
    Nvidia,
    Cpu,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Автоматически",
            Self::Nvidia => "NVIDIA NVENC",
            Self::Cpu => "Процессор · до 1080p и 30 кадров/с",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMethod {
    BitBlt,
    #[default]
    GraphicsCapture,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub accent: [u8; 3],
    pub auto_buffer: bool,
    pub window_identity: Option<String>,
    pub window_mode: bool,
    #[serde(skip)]
    pub window_method: WindowMethod,
    #[serde(skip)]
    pub window: Option<Box<crate::window::Target>>,
    pub check_updates: bool,
    pub prefetch_updates: bool,
    pub replay_overlay: bool,
    pub confirm_clip_delete: bool,
    pub replay_two_tracks: bool,
    pub adapter: u32,
    pub output: u32,
    pub fps: u32,
    pub mbps: u32,
    #[serde(default)]
    pub quality: Quality,
    pub encoder: Encoder,
    pub seconds: u32,
    pub desktop: Option<String>,
    pub mic: Option<String>,
    pub desktop_on: bool,
    pub mic_on: bool,
    pub desktop_gain: f32,
    pub mic_gain: f32,
    pub mic_denoise: bool,
    #[serde(alias = "replay_spotify_duck")]
    pub replay_music_duck: bool,
    pub player: Player,
    pub voice_app: Option<String>,
    pub shortcuts: [hotkeys::Binding; 2],
    pub folder: String,
}
pub const DEFAULT_ACCENT: [u8; 3] = [196, 176, 255];

// Lift very dark custom colors so labels and dark text on filled buttons remain legible.
pub fn readable_accent(rgb: [u8; 3]) -> [u8; 3] {
    let [r, g, b] = rgb.map(f32::from);
    let light = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let lift = ((165. - light) / (255. - light).max(1.)).max(0.);
    rgb.map(|v| (v as f32 + (255. - v as f32) * lift).round() as u8)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            accent: DEFAULT_ACCENT,
            auto_buffer: false,
            window_identity: None,
            window_mode: false,
            window_method: WindowMethod::default(),
            window: None,
            check_updates: true,
            prefetch_updates: false,
            replay_overlay: true,
            confirm_clip_delete: true,
            replay_two_tracks: false,
            adapter: 0,
            output: 0,
            fps: 60,
            mbps: 24,
            quality: Quality::High,
            encoder: Encoder::Auto,
            seconds: 180,
            desktop: None,
            mic: None,
            desktop_on: true,
            mic_on: true,
            desktop_gain: 0.8,
            mic_gain: 0.8,
            mic_denoise: true,
            replay_music_duck: false,
            player: Player::Auto,
            voice_app: None,
            shortcuts: hotkeys::DEFAULTS,
            folder: default_folder(),
        }
    }
}
fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
}
pub fn data_dir() -> PathBuf {
    local_app_data().join("xivReplay")
}
fn default_folder() -> String {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("Videos").join("xivReplay"))
        .unwrap_or_else(|| data_dir().join("clips"))
        .to_string_lossy()
        .into_owned()
}

impl Config {
    pub fn bitblt_window(&self) -> bool {
        self.window_mode && self.window_method == WindowMethod::BitBlt
    }
    pub fn load() -> Self {
        Self::load_from(&local_app_data())
    }

    fn load_from(base: &Path) -> Self {
        fs::read(base.join("xivReplay").join("config.json"))
            .or_else(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    fs::read(base.join("ReplayLite").join("config.json"))
                } else {
                    Err(error)
                }
            })
            .ok()
            .and_then(|contents| Self::decode(&contents).ok())
            .unwrap_or_default()
    }

    pub fn bitrate(&self, monitor: &crate::monitors::Monitor, software: bool) -> u32 {
        self.quality
            .bitrate(&self.source_size(monitor), self.fps, self.mbps, software)
    }
    pub fn source_size(&self, monitor: &crate::monitors::Monitor) -> crate::monitors::Monitor {
        let mut source = monitor.clone();
        if let Some(r) = self.window.as_deref().and_then(|w| w.rect()) {
            source.rect = [r.left, r.top, r.right, r.bottom];
        }
        source
    }

    fn decode(contents: &[u8]) -> serde_json::Result<Self> {
        let contents = contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(contents);
        let mut cfg: Self = serde_json::from_slice(contents)?;
        if cfg.shortcuts[0] == cfg.shortcuts[1]
            || cfg
                .shortcuts
                .iter()
                .any(|b| !b.valid() || hotkeys::MONITORS.contains(b))
        {
            cfg.shortcuts = hotkeys::DEFAULTS;
        }
        cfg.fps = cfg.fps.clamp(15, 120);
        cfg.mbps = cfg.mbps.clamp(2, 100);
        cfg.seconds = cfg.seconds.clamp(10, 600);
        cfg.desktop_gain = cfg.desktop_gain.clamp(0.0, 1.5);
        cfg.mic_gain = cfg.mic_gain.clamp(0.0, 1.5);
        if !Path::new(&cfg.folder).is_absolute() {
            cfg.folder = default_folder();
        }
        Ok(cfg)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        // The UI and tray hotkeys can both write settings.
        static SAVE_LOCK: Mutex<()> = Mutex::new(());
        let _guard = SAVE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let directory = data_dir();
        fs::create_dir_all(&directory)?;
        write_new_config(
            &directory.join("config.json"),
            &serde_json::to_vec_pretty(self)?,
        )?;
        Ok(())
    }
}

fn write_new_config(path: &Path, contents: &[u8]) -> io::Result<()> {
    match fs::read(path) {
        Ok(existing) if existing == contents => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), unique()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
pub fn unique() -> String {
    // Clock ticks may coincide for concurrent exports and capture workers.
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let previous = LAST
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(now.max(last + 1))
        })
        .unwrap();
    now.max(previous + 1).to_string()
}
pub fn tool(name: &str) -> PathBuf {
    let base = std::env::current_exe()
        .unwrap_or_default()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    for p in [
        base.join("tools").join(name),
        base.join(name),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tools")
            .join(name),
    ] {
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(name)
}
pub fn command(name: &str) -> Command {
    hidden_command(&tool(name))
}

// Only run the versioned worker shipped beside the application. In
// particular, do not search PATH or the working directory for this optional exe.
pub fn amd_capture_command() -> Option<Command> {
    #[cfg(test)]
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    #[cfg(not(test))]
    let base = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let worker = base.join("tools").join("xiv-amd-v1.exe");
    worker.is_file().then(|| hidden_command(&worker))
}

fn hidden_command(path: &Path) -> Command {
    let mut c = Command::new(path);
    c.creation_flags(0x08000000); // CREATE_NO_WINDOW
    c
}

#[cfg(test)]
mod tests {
    #[test]
    fn old_manual_capture_settings_do_not_override_automatic_capture() {
        let mut cfg = Config::decode(br#"{"window_method":"bit_blt","window_mode":true,"game_cursor":true,"wgc_monitor":true}"#).unwrap();
        assert!(!cfg.bitblt_window() && !cfg.auto_buffer);
        assert!(cfg.window.is_none() && cfg.window_identity.is_none());
        cfg.auto_buffer = true;
        cfg.window_identity = Some("test-id".into());
        let next = Config::decode(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(next.auto_buffer && next.window_mode && next.window.is_none());
        assert_eq!(next.window_identity.as_deref(), Some("test-id"));
    }
    #[test]
    fn deletion_confirmation_defaults_on_and_can_be_restored() {
        let mut cfg = Config::decode(br#"{"replay_overlay":false}"#).unwrap();
        assert!(cfg.confirm_clip_delete);
        for ask in [false, true] {
            cfg.confirm_clip_delete = ask;
            cfg = Config::decode(&serde_json::to_vec(&cfg).unwrap()).unwrap();
            assert_eq!(cfg.confirm_clip_delete, ask);
        }
    }

    #[test]
    fn accent_is_backward_compatible_and_round_trips() {
        let mut cfg = Config::decode(b"{}").unwrap();
        assert_eq!(cfg.accent, DEFAULT_ACCENT);
        assert_eq!(readable_accent(DEFAULT_ACCENT), DEFAULT_ACCENT);
        assert_eq!(readable_accent([0; 3]), [165; 3]);
        assert_eq!(readable_accent([255; 3]), [255; 3]);
        cfg.accent = [0, 125, 94];
        let saved = serde_json::to_vec(&cfg).unwrap();
        assert_eq!(Config::decode(&saved).unwrap().accent, cfg.accent);
    }

    use super::*;

    #[test]
    fn overlay_survives_upgrade_and_restart() -> anyhow::Result<()> {
        let mut cfg = Config::decode(b"{}")?;
        assert!(cfg.replay_overlay && cfg.check_updates);
        cfg.check_updates = false;
        assert!(!Config::decode(&serde_json::to_vec(&cfg)?)?.check_updates);
        cfg.replay_overlay = false;
        assert!(!Config::decode(&serde_json::to_vec(&cfg)?)?.replay_overlay);
        Ok(())
    }

    #[test]
    fn legacy_settings_keep_user_values_and_repair_out_of_range_fields() -> anyhow::Result<()> {
        let cfg = Config::decode(
            b"\xef\xbb\xbf{\"fps\":999,\"mbps\":1,\"seconds\":60,\"mic_gain\":-1,\"folder\":\"clips\"}",
        )?;
        assert_eq!((cfg.fps, cfg.mbps, cfg.seconds), (120, 2, 60));
        assert_eq!(cfg.mic_gain, 0.0);
        assert_eq!(cfg.quality, Quality::Custom);
        assert_eq!(cfg.encoder, Encoder::Auto);
        assert_eq!(cfg.window_method, WindowMethod::GraphicsCapture);
        assert!(!cfg.auto_buffer);
        assert!(cfg.mic_on);
        assert!(Path::new(&cfg.folder).is_absolute());
        Ok(())
    }

    #[test]
    fn music_and_bindings_roundtrip() {
        let mut cfg = Config {
            shortcuts: [
                hotkeys::Binding { key: 116, mods: 0 },
                hotkeys::Binding { key: 83, mods: 1 },
            ],
            window_method: WindowMethod::GraphicsCapture,
            player: Player::Yandex,
            replay_music_duck: true,
            ..Default::default()
        };
        assert_eq!(
            Config::decode(&serde_json::to_vec(&cfg).unwrap()).unwrap(),
            cfg
        );
        cfg.shortcuts[0] = cfg.shortcuts[1];
        assert_eq!(
            Config::decode(&serde_json::to_vec(&cfg).unwrap())
                .unwrap()
                .shortcuts,
            hotkeys::DEFAULTS
        );
    }
    #[test]
    fn migration_keeps_legacy_paths_and_prefers_new_settings() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("xiv-migrate-{}", unique()));
        fs::create_dir_all(base.join("ReplayLite"))?;
        let legacy = base.join("ReplayLite/config.json");
        fs::write(
            &legacy,
            br#"{"mbps":24,"folder":"D:\\replays","replay_spotify_duck":true}"#,
        )?;
        let cfg = Config::load_from(&base);
        assert_eq!(cfg.folder, r"D:\replays");
        assert!(cfg.replay_music_duck);
        assert_eq!(cfg.mbps, 24);
        fs::create_dir_all(base.join("xivReplay"))?;
        fs::write(
            base.join("xivReplay/config.json"),
            br#"{"quality":"balanced"}"#,
        )?;
        assert_eq!(Config::load_from(&base).quality, Quality::Balanced);
        assert_eq!(Config::decode(&fs::read(legacy)?)?, cfg);
        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[test]
    fn settings_can_replace_an_existing_file_without_retaining_a_temporary_file(
    ) -> anyhow::Result<()> {
        let directory = std::env::temp_dir().join(format!("replay-config-test-{}", unique()));
        fs::create_dir(&directory)?;
        let result = (|| {
            let path = directory.join("config.json");
            write_new_config(&path, br#"{"seconds":180}"#)?;
            write_new_config(&path, br#"{"seconds":600}"#)?;
            assert_eq!(Config::decode(&fs::read(&path)?)?.seconds, 600);
            assert_eq!(fs::read_dir(&directory)?.count(), 1);
            Ok(())
        })();
        fs::remove_dir_all(directory)?;
        result
    }
}
