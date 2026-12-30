//! Persisted UI preferences in `%LOCALAPPDATA%\rekord-ripper\ui-prefs.json`
//! (Windows equivalent of macOS `UserDefaults`).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSort {
    pub column: String,
    pub forward: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    pub table_sort_orders: HashMap<String, Vec<SavedSort>>,
    pub discovery_sort_orders: HashMap<String, Vec<SavedSort>>,
    pub collection_default_filters: HashMap<String, String>,
    pub replace_cues: bool,
    pub lock_after_copy: bool,
    pub auto_advance: bool,
    pub auto_check_updates: bool,
    pub inspector_shown: bool,
    pub deck_shown: bool,
    pub deck_points_per_sec: f64,
    pub deck_quantize: bool,
    pub metronome_volume: f32,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            table_sort_orders: HashMap::new(),
            discovery_sort_orders: HashMap::new(),
            collection_default_filters: HashMap::new(),
            replace_cues: false,
            lock_after_copy: false,
            auto_advance: true,
            auto_check_updates: true,
            inspector_shown: true,
            deck_shown: false,
            deck_points_per_sec: 95.0,
            deck_quantize: true,
            metronome_volume: 0.85,
        }
    }
}

impl UiPrefs {
    fn path() -> Option<PathBuf> {
        Some(rekord_ripper::paths::data_dir().ok()?.join("ui-prefs.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}
