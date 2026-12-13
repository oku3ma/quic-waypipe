use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::i18n::UiLanguage;

pub const GUI_PREFS_FILENAME: &str = "gui-settings.json";

/// Color theme preference for the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Language preference for the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguageMode {
    Ja,
    En,
    #[default]
    System,
}

impl LanguageMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
            Self::System => "system",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ja" => Some(Self::Ja),
            "en" => Some(Self::En),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    pub fn resolve(self) -> UiLanguage {
        match self {
            Self::Ja => UiLanguage::Ja,
            Self::En => UiLanguage::En,
            Self::System => UiLanguage::detect_from_env(),
        }
    }

    pub fn resolve_with_locale(self, locale: &str) -> UiLanguage {
        match self {
            Self::Ja => UiLanguage::Ja,
            Self::En => UiLanguage::En,
            Self::System => UiLanguage::detect_from_locale(locale),
        }
    }
}

/// Persistent GUI-only preferences stored separately from `config.json` (`DeviceManager`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiPreferences {
    pub theme: ThemeMode,
    pub language: LanguageMode,
}

impl GuiPreferences {
    pub fn load_or_default(config_dir: &Path) -> Self {
        let path = config_dir.join(GUI_PREFS_FILENAME);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed reading GUI preferences; falling back to defaults");
                return Self::default();
            }
        };
        match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "corrupt GUI preferences JSON; falling back to defaults");
                Self::default()
            }
        }
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        fs::create_dir_all(config_dir).with_context(|| {
            format!(
                "failed to create config directory {}",
                config_dir.display()
            )
        })?;
        let path = config_dir.join(GUI_PREFS_FILENAME);
        let tmp_path = config_dir.join(format!(".{GUI_PREFS_FILENAME}.tmp"));
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize GUI preferences")?;
        fs::write(&tmp_path, json)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &path)
            .with_context(|| format!("failed to persist {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_gui_preferences_roundtrip_and_fallback() {
        let dir = make_temp_dir("qwp-ui-prefs");

        // Missing file falls back to ThemeMode::System + LanguageMode::System without failing
        let missing = GuiPreferences::load_or_default(&dir);
        assert_eq!(missing.theme, ThemeMode::System);
        assert_eq!(missing.language, LanguageMode::System);

        // Save and reload custom preferences (explicit language and system language)
        for lang in [LanguageMode::En, LanguageMode::Ja, LanguageMode::System] {
            let prefs = GuiPreferences {
                theme: ThemeMode::Light,
                language: lang,
            };
            prefs.save(&dir).unwrap();
            let loaded = GuiPreferences::load_or_default(&dir);
            assert_eq!(loaded, prefs);
        }

        // Corrupt JSON falls back cleanly
        fs::write(dir.join(GUI_PREFS_FILENAME), "{bad json").unwrap();
        let fallback = GuiPreferences::load_or_default(&dir);
        assert_eq!(fallback.theme, ThemeMode::System);
        assert_eq!(fallback.language, LanguageMode::System);

        assert_eq!(ThemeMode::from_str_opt("LIGHT"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::from_str_opt("dark"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::from_str_opt("system"), Some(ThemeMode::System));
        assert_eq!(ThemeMode::from_str_opt("unknown"), None);

        assert_eq!(LanguageMode::from_str_opt("JA"), Some(LanguageMode::Ja));
        assert_eq!(LanguageMode::from_str_opt("en"), Some(LanguageMode::En));
        assert_eq!(
            LanguageMode::from_str_opt("SYSTEM"),
            Some(LanguageMode::System)
        );
        assert_eq!(LanguageMode::from_str_opt("unknown"), None);

        assert_eq!(
            LanguageMode::Ja.resolve_with_locale("en_US.UTF-8"),
            UiLanguage::Ja
        );
        assert_eq!(
            LanguageMode::En.resolve_with_locale("ja_JP.UTF-8"),
            UiLanguage::En
        );
        assert_eq!(
            LanguageMode::System.resolve_with_locale("ja_JP.UTF-8"),
            UiLanguage::Ja
        );
        assert_eq!(
            LanguageMode::System.resolve_with_locale("en_US.UTF-8"),
            UiLanguage::En
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
