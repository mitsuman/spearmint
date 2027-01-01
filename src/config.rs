//! Small, dependency-light settings store. The file is ordinary JSON kept in
//! the platform's standard configuration directory.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::fs::{SortKey, SortSpec};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeName {
    #[default]
    Mint,
    Amber,
    Sakura,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilerFontSize {
    Small,
    #[default]
    Standard,
    Large,
    ExtraLarge,
}

impl FilerFontSize {
    pub const ALL: [Self; 4] = [Self::Small, Self::Standard, Self::Large, Self::ExtraLarge];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "小",
            Self::Standard => "標準",
            Self::Large => "大",
            Self::ExtraLarge => "特大",
        }
    }

    pub fn scale(self) -> f32 {
        match self {
            Self::Small => 0.9,
            Self::Standard => 1.0,
            Self::Large => 1.15,
            Self::ExtraLarge => 1.3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpEntry {
    pub label: String,
    pub path: String,
}

/// Initial catalog for the `J` jump list. Only folders that already exist are
/// included, so the list is immediately useful without pointing at dead paths.
pub fn default_jump_dirs() -> Vec<JumpEntry> {
    let home = crate::fs::home_dir();
    let mut entries = Vec::new();
    for (label, path) in [
        ("ホーム", home.clone()),
        ("デスクトップ", home.join("Desktop")),
        ("ダウンロード", home.join("Downloads")),
        ("ドキュメント", home.join("Documents")),
    ] {
        if path.is_dir() {
            entries.push(JumpEntry {
                label: label.to_owned(),
                path: path.to_string_lossy().into_owned(),
            });
        }
    }
    entries
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub show_hidden: bool,
    pub scanlines: bool,
    /// Show the keyboard hint line at the bottom of the main window.
    pub show_key_hints: bool,
    /// Text size used by the file panes (names, columns, path, footer, and
    /// thumbnail captions).
    pub filer_font_size: FilerFontSize,
    pub theme: ThemeName,
    pub sort_left: SortSpec,
    pub sort_right: SortSpec,
    /// Per-pane display filters set with `:`. Empty means all files.
    #[serde(default)]
    pub file_mask_left: String,
    #[serde(default)]
    pub file_mask_right: String,
    /// Repeat the current audio track instead of advancing the queue.
    #[serde(default)]
    pub audio_loop_one: bool,
    /// Per-pane migration history (`H`) and Alt+Left/Alt+Right stacks.
    /// Valid SSH / SCP paths are kept; ephemeral WebDAV mounts and remote
    /// archive cache paths are not.
    #[serde(default)]
    pub history_left: Vec<String>,
    #[serde(default)]
    pub history_right: Vec<String>,
    #[serde(default)]
    pub back_left: Vec<String>,
    #[serde(default)]
    pub back_right: Vec<String>,
    #[serde(default)]
    pub forward_left: Vec<String>,
    #[serde(default)]
    pub forward_right: Vec<String>,
    /// Paths are stored as lossy strings; they are validated on startup.
    pub left_path: Option<String>,
    pub right_path: Option<String>,
    #[serde(default = "default_jump_dirs")]
    pub jump_dirs: Vec<JumpEntry>,
    /// Empty means the built-in editor. A non-empty value is a full path or
    /// command resolved when the setting is saved.
    #[serde(default)]
    pub external_editor: String,
    /// Successful manually entered OS network targets, newest first.
    #[serde(default)]
    pub saved_network_targets: Vec<String>,
    /// Successful manually entered SSH / SCP targets, newest first.
    #[serde(default)]
    pub saved_remote_targets: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            show_hidden: false,
            scanlines: true,
            show_key_hints: true,
            filer_font_size: FilerFontSize::Standard,
            theme: ThemeName::Mint,
            sort_left: SortSpec::new(SortKey::Name, false),
            sort_right: SortSpec::new(SortKey::Name, false),
            file_mask_left: String::new(),
            file_mask_right: String::new(),
            audio_loop_one: false,
            history_left: Vec::new(),
            history_right: Vec::new(),
            back_left: Vec::new(),
            back_right: Vec::new(),
            forward_left: Vec::new(),
            forward_right: Vec::new(),
            left_path: None,
            right_path: None,
            jump_dirs: default_jump_dirs(),
            external_editor: String::new(),
            saved_network_targets: Vec::new(),
            saved_remote_targets: Vec::new(),
        }
    }
}

pub fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        crate::fs::home_dir()
            .join("Library")
            .join("Application Support")
            .join("Spearmint")
            .into()
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("Spearmint"))
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("spearmint"));
            }
        }
        crate::fs::home_dir()
            .join(".config")
            .join("spearmint")
            .into()
    }
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("config.json"))
}

pub fn plugins_dir() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("plugins"))
}

pub fn load_config() -> Config {
    let Some(path) = config_path() else {
        return Config::default();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Config::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_config(config: &Config) -> Result<(), String> {
    let Some(path) = config_path() else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("設定フォルダを作成できません: {e}"))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, text).map_err(|e| format!("設定を書き込めません: {e}"))?;
    if let Err(e) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("設定を保存できません: {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_hints_are_visible_by_default_and_can_be_hidden() {
        let defaults = Config::default();
        assert!(defaults.show_key_hints);

        // Existing config files without the field keep the hint line visible.
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert!(legacy.show_key_hints);

        let hidden: Config = serde_json::from_str(r#"{"show_key_hints": false}"#).unwrap();
        assert!(!hidden.show_key_hints);
        let round_trip: Config =
            serde_json::from_str(&serde_json::to_string(&hidden).unwrap()).unwrap();
        assert!(!round_trip.show_key_hints);
    }

    #[test]
    fn saved_connection_targets_default_empty_and_round_trip() {
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert!(legacy.saved_network_targets.is_empty());
        assert!(legacy.saved_remote_targets.is_empty());

        let config = Config {
            saved_network_targets: vec!["smb://nas/share".to_owned()],
            saved_remote_targets: vec!["alice@server:/srv/www".to_owned()],
            ..Config::default()
        };
        let encoded = serde_json::to_string(&config).unwrap();
        let loaded: Config = serde_json::from_str(&encoded).unwrap();
        assert_eq!(loaded.saved_network_targets, config.saved_network_targets);
        assert_eq!(loaded.saved_remote_targets, config.saved_remote_targets);
    }

    #[test]
    fn filer_font_size_defaults_to_standard_and_round_trips() {
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.filer_font_size, FilerFontSize::Standard);

        let large: Config = serde_json::from_str(r#"{"filer_font_size": "large"}"#).unwrap();
        assert_eq!(large.filer_font_size, FilerFontSize::Large);
        let round_trip: Config =
            serde_json::from_str(&serde_json::to_string(&large).unwrap()).unwrap();
        assert_eq!(round_trip.filer_font_size, FilerFontSize::Large);

        let scales: Vec<f32> = FilerFontSize::ALL.iter().map(|size| size.scale()).collect();
        assert!(scales.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(FilerFontSize::Standard.scale(), 1.0);
        assert!(serde_json::from_str::<Config>(r#"{"filer_font_size": "huge"}"#).is_err());
    }
}
