//! Plugin configuration (`config.yaml`).
//!
//! [`Config`] is a small YAML-serializable struct holding brightness, label
//! style, the display mode of the small status window, and the stats polling
//! interval. Paths are resolved relative to the executable first (OpenDeck's
//! working directory on Windows is unpredictable) and values are clamped by
//! [`Config::validate`] so a bad config cannot panic the daemon. See
//! `docs/configuration.md`.

use anyhow::{Context, Result};
use log::warn;
use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Display-mode byte: PC stats (CPU/RAM/GPU).
pub const WINDOW_MODE_STATUS: u8 = 0;
/// Display-mode byte: clock.
pub const WINDOW_MODE_CLOCK: u8 = 1;
/// Display-mode byte: cleared/blank screen.
pub const WINDOW_MODE_CLEAR: u8 = 2;

/// tokio's `interval` panics on a zero period, and `sysinfo` needs roughly
/// `MINIMUM_CPU_UPDATE_INTERVAL` (~200 ms) between CPU refreshes to compute a
/// meaningful delta — a faster interval reports 0/stale load.
const MIN_STATS_INTERVAL_MS: u64 = 200;
const MAX_STATS_INTERVAL_MS: u64 = 60_000;

/// Persistent plugin configuration.
///
/// Missing YAML fields fall back to their defaults. `filepath` is internal
/// (not serialized) and records where [`Config::save`] writes.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "default_brightness", deserialize_with = "de_brightness")]
    pub brightness: u8,
    #[serde(default, deserialize_with = "de_label_style")]
    pub label_style: HashMap<String, serde_json::Value>,
    #[serde(default = "default_display_mode", deserialize_with = "de_display_mode")]
    pub display_mode: u8,
    #[serde(
        default = "default_stats_interval",
        deserialize_with = "de_stats_interval"
    )]
    pub stats_interval_ms: u64,
    #[serde(skip)]
    pub filepath: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brightness: default_brightness(),
            label_style: HashMap::new(),
            display_mode: default_display_mode(),
            stats_interval_ms: default_stats_interval(),
            filepath: None,
        }
    }
}

fn default_brightness() -> u8 {
    100
}
fn default_display_mode() -> u8 {
    WINDOW_MODE_STATUS
}
fn default_stats_interval() -> u64 {
    1000
}

/// Extract an integer from a loosely typed YAML value. Out-of-range values
/// are repaired later by [`Config::validate`] instead of discarding the whole
/// file.
fn yaml_int(value: Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|v| v.min(i64::MAX as u64) as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn de_brightness<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(yaml_int(value)
        .map(|v| v.clamp(0, u8::MAX as i64) as u8)
        .unwrap_or_else(default_brightness))
}

fn de_display_mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(yaml_int(value)
        .map(|v| v.clamp(0, u8::MAX as i64) as u8)
        .unwrap_or_else(default_display_mode))
}

fn de_stats_interval<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(yaml_int(value)
        .map(|v| u64::try_from(v).unwrap_or(0))
        .unwrap_or_else(default_stats_interval))
}

fn de_label_style<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, serde_json::Value>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(HashMap::new()),
        Value::Mapping(map) => Ok(map
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.as_str()?.to_string();
                serde_json::to_value(v).ok().map(|v| (key, v))
            })
            .collect()),
        other => {
            warn!(
                "Invalid label_style in config ({}), using defaults",
                serde_yaml::to_string(&other)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| "<unprintable>".to_string())
            );
            Ok(HashMap::new())
        }
    }
}

impl Config {
    /// Resolve a user-supplied config path.
    /// OpenDeck on Windows launches the plugin with an unpredictable CWD,
    /// so a relative path like `config.yaml` is first tried next to the
    /// executable (the plugin folder), then against the CWD.
    pub fn resolve_path<P: AsRef<Path>>(path: P) -> PathBuf {
        let path = path.as_ref();
        if path.is_absolute() {
            return path.to_path_buf();
        }
        // 1) Next to the executable (OpenDeck plugin folder).
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let candidate = dir.join(path);
            if candidate.exists() {
                return candidate;
            }
            // Remember the exe-dir candidate even if it doesn't exist yet,
            // so first-run saves land next to the plugin, not in a random CWD.
            // Only do this when CWD doesn't have the file.
            if !path.exists() {
                return candidate;
            }
        }
        // 2) Fall back to CWD-relative.
        path.to_path_buf()
    }

    /// Clamp/repair user-editable values so a bad config cannot panic the
    /// daemon or leave the device in an undefined display mode.
    pub fn validate(&mut self) {
        self.brightness = self.brightness.min(100);
        self.stats_interval_ms = self
            .stats_interval_ms
            .clamp(MIN_STATS_INTERVAL_MS, MAX_STATS_INTERVAL_MS);
        if self.display_mode > WINDOW_MODE_CLEAR {
            warn!(
                "Invalid display_mode {} in config, falling back to status",
                self.display_mode
            );
            self.display_mode = WINDOW_MODE_STATUS;
        }
    }

    /// Parse, validate and repair YAML config text. An empty document (or one
    /// with only comments) yields the defaults; out-of-range typed values are
    /// repaired by [`Config::validate`] without discarding valid sibling
    /// fields.
    fn from_yaml(content: &str) -> Result<Self> {
        let value: Value = serde_yaml::from_str(content).context("Failed to parse YAML config")?;
        let mut config: Config = if value.is_null() {
            Config::default()
        } else {
            serde_yaml::from_value(value).context("Failed to parse YAML config")?
        };
        config.validate();
        Ok(config)
    }

    /// Read, parse, validate and resolve `path`. Records the resolved path in
    /// `filepath` so later saves go to the same location.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = Self::resolve_path(path);
        let content = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {:?}", path))?;

        let mut config = Self::from_yaml(&content)
            .with_context(|| format!("Failed to parse YAML config: {:?}", path))?;
        config.filepath = Some(path);

        Ok(config)
    }

    /// Serialize to YAML and write to `filepath` (no-op if unset), creating
    /// parent directories as needed.
    pub fn save(&self) -> Result<()> {
        if let Some(ref path) = self.filepath {
            let content =
                serde_yaml::to_string(self).with_context(|| "Failed to serialize config")?;
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create config dir: {:?}", parent))?;
            }
            fs::write(path, content)
                .with_context(|| format!("Failed to write config file: {:?}", path))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let mut config = Config::default();
        config.validate();
        assert_eq!(config.brightness, 100);
        assert_eq!(config.display_mode, WINDOW_MODE_STATUS);
        assert_eq!(config.stats_interval_ms, 1000);
    }

    #[test]
    fn validate_repairs_invalid_values() {
        let mut config = Config {
            brightness: 250,
            display_mode: 9,
            stats_interval_ms: 0,
            ..Config::default()
        };
        config.validate();
        assert_eq!(config.brightness, 100);
        assert_eq!(config.display_mode, WINDOW_MODE_STATUS);
        assert_eq!(config.stats_interval_ms, MIN_STATS_INTERVAL_MS);

        config.stats_interval_ms = u64::MAX;
        config.validate();
        assert_eq!(config.stats_interval_ms, MAX_STATS_INTERVAL_MS);
    }

    #[test]
    fn yaml_missing_fields_use_defaults() {
        let mut config: Config = serde_yaml::from_str("brightness: 30\n").unwrap();
        config.validate();
        assert_eq!(config.brightness, 30);
        assert_eq!(config.display_mode, WINDOW_MODE_STATUS);
        assert_eq!(config.stats_interval_ms, 1000);
    }

    #[test]
    fn out_of_range_yaml_values_clamp_without_discarding_other_fields() {
        let config = Config::from_yaml(
            "brightness: 300\nstats_interval_ms: -5\ndisplay_mode: 300\nlabel_style:\n  size: 12\n",
        )
        .unwrap();
        assert_eq!(config.brightness, 100);
        assert_eq!(config.stats_interval_ms, MIN_STATS_INTERVAL_MS);
        assert_eq!(config.display_mode, WINDOW_MODE_STATUS);
        assert_eq!(config.label_style.get("size"), Some(&serde_json::json!(12)));

        // A valid display_mode survives an out-of-range sibling field.
        let config = Config::from_yaml("brightness: 300\ndisplay_mode: 1\n").unwrap();
        assert_eq!(config.display_mode, WINDOW_MODE_CLOCK);
        assert_eq!(config.brightness, 100);
    }

    #[test]
    fn stats_interval_below_sysinfo_minimum_is_raised() {
        let config = Config::from_yaml("stats_interval_ms: 100\n").unwrap();
        assert_eq!(config.stats_interval_ms, MIN_STATS_INTERVAL_MS);
        assert!(config.stats_interval_ms >= 200);
    }

    #[test]
    fn empty_yaml_document_uses_defaults() {
        let config = Config::from_yaml("").unwrap();
        assert_eq!(config.brightness, 100);
        assert_eq!(config.display_mode, WINDOW_MODE_STATUS);
        assert_eq!(config.stats_interval_ms, 1000);

        let config = Config::from_yaml("# only a comment\n").unwrap();
        assert_eq!(config.stats_interval_ms, 1000);
    }

    #[test]
    fn non_mapping_label_style_falls_back_to_empty() {
        let config = Config::from_yaml("label_style: [1, 2]\nbrightness: 40\n").unwrap();
        assert!(config.label_style.is_empty());
        assert_eq!(config.brightness, 40);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("rs-ulanzi-d200-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");

        let config = Config {
            filepath: Some(path.clone()),
            display_mode: WINDOW_MODE_CLOCK,
            ..Config::default()
        };
        config.save().unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.display_mode, WINDOW_MODE_CLOCK);
        assert_eq!(loaded.filepath.as_deref(), Some(path.as_path()));

        fs::remove_dir_all(&dir).unwrap();
    }
}
