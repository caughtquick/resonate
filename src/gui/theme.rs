//! Configuration and runtime theming system for Resonate Studio.
//! Powered by cquifw (CaughtQuick UI Framework).

pub use cquifw::theme::{
    parse_color, with_alpha, AccentOverrides, AppearanceConfig, ColorOverrides, Palette, Theme,
};
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

/// Top-level configuration file schema (`~/.config/resonate-studio/config.toml`).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct StudioConfig {
    #[serde(default)]
    pub appearance: AppearanceConfig,
}

/// Resolves the absolute path to `~/.config/resonate-studio/config.toml`.
pub fn config_path() -> PathBuf {
    cquifw::settings::resolve_config_path("resonate-studio")
}

const DEFAULT_CONFIG_TOML: &str = r##"# ==============================================================================
# Resonate Studio Application Overrides
# File: ~/.config/resonate-studio/config.toml
# ==============================================================================
# Base theming is configured centrally in ~/.config/cquifw/theme.toml.
# This file is strictly for application-specific overrides for Resonate Studio.
# Live reloaded: Edits to this file or ~/.config/cquifw/theme.toml take effect immediately!

[appearance]
# Optional preset override (leave commented to inherit global ~/.config/cquifw theme):
# theme_preset = "catppuccin_mocha"

# Optional app-specific color overrides:
# [appearance.colors]
# bg_main = "#1e1e2e"

# Optional app-specific accent overrides:
# [appearance.accents]
# primary = "#b4befe"
"##;

/// Ensures both `~/.config/cquifw/theme.toml` and `~/.config/resonate-studio/config.toml` exist.
pub fn ensure_config_file() -> StudioConfig {
    let _ = cquifw::theme::ensure_global_theme_file();

    let path = config_path();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, DEFAULT_CONFIG_TOML);
        return toml::from_str(DEFAULT_CONFIG_TOML).unwrap_or_default();
    }

    match fs::read_to_string(&path) {
        Ok(content) => toml::from_str(&content).unwrap_or_else(|e| {
            eprintln!("[resonate-studio] Warning: failed to parse config.toml: {e}");
            toml::from_str(DEFAULT_CONFIG_TOML).unwrap_or_default()
        }),
        Err(_) => toml::from_str(DEFAULT_CONFIG_TOML).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cquifw::ColorExt;

    #[test]
    fn test_parse_color_rgb_and_rgba() {
        let col = parse_color("#1d1c1a").expect("Valid 6-digit hex");
        assert_eq!(col.red(), 0x1d);
        assert_eq!(col.green(), 0x1c);
        assert_eq!(col.blue(), 0x1a);
    }
}
