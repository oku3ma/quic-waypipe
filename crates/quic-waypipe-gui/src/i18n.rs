use serde::{Deserialize, Serialize};

/// Supported GUI display languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguage {
    Ja,
    En,
}

impl UiLanguage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ja" => Some(Self::Ja),
            "en" => Some(Self::En),
            _ => None,
        }
    }

    /// Detect preferred language from a POSIX locale string (e.g. `"ja_JP.UTF-8"`).
    pub fn detect_from_locale(locale: &str) -> Self {
        let lower = locale.trim().to_ascii_lowercase();
        if lower == "ja" || lower.starts_with("ja_") || lower.starts_with("ja-") {
            Self::Ja
        } else {
            Self::En
        }
    }

    /// Detect initial UI language from `LC_ALL`, `LC_MESSAGES`, or `LANG` environment variables.
    pub fn detect_from_env() -> Self {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() && trimmed != "C" && trimmed != "POSIX" {
                    return Self::detect_from_locale(trimmed);
                }
            }
        }
        Self::En
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_i18n::t;
    use std::collections::{BTreeMap, BTreeSet};

    fn parse_locale_yaml(raw: &str) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        let mut current_section: Option<String> = None;

        for (line_no, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "_version: 1" {
                continue;
            }
            if !line.starts_with(' ') {
                let section = trimmed
                    .strip_suffix(':')
                    .unwrap_or_else(|| panic!("expected section header on line {}", line_no + 1));
                current_section = Some(section.to_string());
                continue;
            }
            let section = current_section
                .as_ref()
                .unwrap_or_else(|| panic!("key outside section on line {}", line_no + 1));
            let (key, rest) = trimmed
                .split_once(':')
                .unwrap_or_else(|| panic!("expected key: value on line {}", line_no + 1));
            let val_raw = rest.trim();
            let quoted = val_raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or_else(|| {
                    panic!("expected double-quoted string on line {}", line_no + 1)
                });
            let unescaped = quoted.replace("\\n", "\n").replace("\\\"", "\"");
            map.insert(format!("{section}.{}", key.trim()), unescaped);
        }

        map
    }

    fn extract_placeholders(value: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut rest = value;
        while let Some(start) = rest.find("%{") {
            let after = &rest[start + 2..];
            if let Some(end) = after.find('}') {
                out.insert(after[..end].to_string());
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        out
    }

    fn extract_source_t_keys(src: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let bytes = src.as_bytes();
        let mut idx = 0;
        while let Some(rel) = src[idx..].find("t!(") {
            let pos = idx + rel;
            let is_boundary =
                pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
            if is_boundary {
                let after = src[pos + 3..].trim_start();
                if let Some(after_quote) = after.strip_prefix('"') {
                    if let Some(end) = after_quote.find('"') {
                        keys.insert(after_quote[..end].to_string());
                    }
                }
            }
            idx = pos + 3;
        }
        keys
    }

    #[test]
    fn test_locale_detection_and_strings() {
        assert_eq!(UiLanguage::detect_from_locale("ja_JP.UTF-8"), UiLanguage::Ja);
        assert_eq!(UiLanguage::detect_from_locale("JA-JP"), UiLanguage::Ja);
        assert_eq!(UiLanguage::detect_from_locale("ja"), UiLanguage::Ja);
        assert_eq!(UiLanguage::detect_from_locale("en_US.UTF-8"), UiLanguage::En);
        assert_eq!(UiLanguage::detect_from_locale(""), UiLanguage::En);

        assert_eq!(UiLanguage::from_str_opt("ja"), Some(UiLanguage::Ja));
        assert_eq!(UiLanguage::from_str_opt("EN"), Some(UiLanguage::En));
        assert_eq!(UiLanguage::from_str_opt("fr"), None);

        let ja = UiLanguage::Ja.as_str();
        let en = UiLanguage::En.as_str();

        assert_eq!(t!("actions.install", locale = ja), "インストール");
        assert_eq!(t!("actions.install", locale = en), "Install");
        assert_eq!(
            t!("app_info.section_launch_options", locale = ja),
            "アプリ起動オプション"
        );
        assert_eq!(
            t!("app_info.section_launch_options", locale = en),
            "App Launch Options"
        );
        assert_eq!(t!("apps.filter_installed_only", locale = ja), "導入済");
        assert_eq!(t!("apps.filter_installed_only", locale = en), "Installed");
        assert_eq!(t!("menu.language_system", locale = ja), "システム");
        assert_eq!(t!("menu.language_system", locale = en), "System");
        assert_eq!(t!("menu.about", locale = ja), "quic-waypipe について");
        assert_eq!(t!("menu.about", locale = en), "About quic-waypipe");
        assert_eq!(
            t!("app.description", locale = ja),
            "Remote Wayland / XWayland Device & App Manager"
        );
        assert_eq!(
            t!("about.version", locale = ja, version = "0.1.0"),
            "バージョン 0.1.0"
        );
        assert_eq!(
            t!("about.version", locale = en, version = "0.1.0"),
            "Version 0.1.0"
        );
        assert!(!t!("add_device.ph_name", locale = ja).contains("例:"));
        assert!(!t!("add_device.ph_name", locale = en).contains("e.g."));
        assert_eq!(t!("add_device.ph_host", locale = ja), "192.168.122.1");
        assert_eq!(t!("add_device.ph_host", locale = en), "192.168.122.1");
        assert_eq!(t!("add_device.ph_ssh_user", locale = ja), "ubuntu");
        assert_eq!(t!("add_device.ph_ssh_user", locale = en), "ubuntu");
        assert_eq!(t!("ssh_action.lbl_target", locale = ja), "対象");
        assert_eq!(t!("ssh_action.lbl_target", locale = en), "Target");
        assert!(!t!("add_device.desc", locale = ja).is_empty());
        assert!(!t!("add_device.desc", locale = en).is_empty());
        assert!(!t!("add_device.tip_ssh_password", locale = ja).is_empty());
        assert!(!t!("add_device.tip_ssh_password", locale = en).is_empty());
        assert!(!t!("add_device.tip_remote_bin", locale = ja).is_empty());
        assert!(!t!("add_device.tip_remote_bin", locale = en).is_empty());
        assert!(!t!("device_settings.chk_no_gpu", locale = ja).contains("--no-gpu"));
        assert!(!t!("device_settings.chk_no_gpu", locale = en).contains("--no-gpu"));
        assert!(!t!("device_settings.chk_xwayland", locale = ja).contains("--xwayland"));
        assert!(!t!("device_settings.chk_xwayland", locale = en).contains("--xwayland"));
        assert!(!t!("device_settings.chk_single_stream", locale = ja).contains("--single-stream"));
        assert!(!t!("device_settings.chk_single_stream", locale = en).contains("--single-stream"));
        assert!(!t!("options.chk_audio_mic", locale = ja).contains("--audio-mic"));
        assert!(!t!("options.chk_audio_mic", locale = en).contains("--audio-mic"));
        assert_eq!(
            t!("options.lbl_audio_bitrate", locale = ja),
            "音声ビットレート (kbps)"
        );
        assert_eq!(
            t!("options.lbl_audio_bitrate", locale = en),
            "Audio Bitrate (kbps)"
        );
        assert_eq!(t!("actions.tooltip_copy", locale = ja), "コピー");
        assert_eq!(t!("actions.tooltip_copy", locale = en), "Copy");
        assert_eq!(
            t!("status.copied", locale = ja),
            "クリップボードにコピーしました"
        );
        assert_eq!(t!("status.copied", locale = en), "Copied to clipboard");
        for tip in [
            t!("device_settings.tip_profile", locale = ja),
            t!("device_settings.tip_profile", locale = en),
            t!("device_settings.tip_compress", locale = ja),
            t!("device_settings.tip_compress", locale = en),
            t!("device_settings.tip_video", locale = ja),
            t!("device_settings.tip_video", locale = en),
            t!("device_settings.tip_threads", locale = ja),
            t!("device_settings.tip_threads", locale = en),
            t!("options.tip_bulk_threshold", locale = ja),
            t!("options.tip_bulk_threshold", locale = en),
            t!("options.tip_audio", locale = ja),
            t!("options.tip_audio", locale = en),
            t!("options.tip_audio_bitrate", locale = ja),
            t!("options.tip_audio_bitrate", locale = en),
            t!("apps.tooltip_video_error", locale = ja),
            t!("apps.tooltip_video_error", locale = en),
            t!("app_info.badge_video_error", locale = ja),
            t!("app_info.badge_video_error", locale = en),
            t!("app_info.video_error_hw_unsupported_title", locale = ja),
            t!("app_info.video_error_hw_unsupported_title", locale = en),
            t!("app_info.video_error_size_too_small_title", locale = ja),
            t!("app_info.video_error_size_too_small_title", locale = en),
            t!("app_info.video_error_format_unsupported_title", locale = ja),
            t!("app_info.video_error_format_unsupported_title", locale = en),
            t!("app_info.video_error_generic_title", locale = ja),
            t!("app_info.video_error_generic_title", locale = en),
        ] {
            assert!(!tip.is_empty());
        }
        assert_eq!(
            t!(
                "status.saved_app",
                locale = ja,
                name = "App",
                path = "/tmp/app.desktop"
            ),
            "'App' を保存しました (/tmp/app.desktop)"
        );
        assert_eq!(
            t!(
                "status.saved_app_with_icon",
                locale = ja,
                name = "App",
                path = "/tmp/app.desktop"
            ),
            "'App' を保存しました（アイコン連携済み） (/tmp/app.desktop)"
        );
        assert_eq!(
            t!(
                "status.saved_app",
                locale = en,
                name = "App",
                path = "/tmp/app.desktop"
            ),
            "Saved 'App' (/tmp/app.desktop)"
        );
        assert_eq!(
            t!(
                "status.saved_app_with_icon",
                locale = en,
                name = "App",
                path = "/tmp/app.desktop"
            ),
            "Saved 'App' (with icon) (/tmp/app.desktop)"
        );
    }

    #[test]
    fn test_locale_files_key_and_placeholder_parity() {
        let ja_map = parse_locale_yaml(include_str!("../locales/ja.yml"));
        let en_map = parse_locale_yaml(include_str!("../locales/en.yml"));

        assert!(!ja_map.is_empty());
        let ja_keys: BTreeSet<&String> = ja_map.keys().collect();
        let en_keys: BTreeSet<&String> = en_map.keys().collect();
        assert_eq!(ja_keys, en_keys, "ja.yml and en.yml keys must match");

        for (key, ja_val) in &ja_map {
            let en_val = &en_map[key];
            assert!(!ja_val.is_empty(), "empty ja.yml value for key {key}");
            assert!(!en_val.is_empty(), "empty en.yml value for key {key}");
            assert_eq!(
                extract_placeholders(ja_val),
                extract_placeholders(en_val),
                "placeholder mismatch for key {key}"
            );
            assert_ne!(
                t!(key.as_str(), locale = "ja").as_ref(),
                key,
                "rust-i18n failed to resolve ja key {key}"
            );
            assert_ne!(
                t!(key.as_str(), locale = "en").as_ref(),
                key,
                "rust-i18n failed to resolve en key {key}"
            );
        }
    }

    #[test]
    fn test_all_source_t_keys_exist_in_both_locales() {
        let ja_map = parse_locale_yaml(include_str!("../locales/ja.yml"));
        let en_map = parse_locale_yaml(include_str!("../locales/en.yml"));

        let sources = [
            include_str!("ui/mod.rs"),
            include_str!("ui/views.rs"),
            include_str!("ui/modals.rs"),
            include_str!("ui/state.rs"),
        ];

        let mut referenced = BTreeSet::new();
        for src in sources {
            referenced.extend(extract_source_t_keys(src));
        }

        assert!(!referenced.is_empty());
        for key in referenced {
            assert!(ja_map.contains_key(&key), "missing key in ja.yml: {key}");
            assert!(en_map.contains_key(&key), "missing key in en.yml: {key}");
        }
    }
}
