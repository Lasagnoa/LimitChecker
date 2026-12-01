use crate::storage;
use serde::{Deserialize, Serialize};
use std::{fs, io};

// デフォルト値定数
const DEFAULT_POLL_MS: u32 = 60_000; // デフォルト更新間隔: 1分
const DEFAULT_LOG_ENABLED: bool = false; // デバッグログ: OFF
const DEFAULT_STATUS_JSON_ENABLED: bool = true; // status.json 書き出し: ON

fn default_status_json_enabled() -> bool {
    DEFAULT_STATUS_JSON_ENABLED
}

/// アプリケーション設定
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// APIポーリング間隔（ミリ秒）
    pub poll_interval_ms: u32,
    /// デバッグログ出力ON/OFF
    #[serde(default)]
    pub log_enabled: bool,
    /// status.json 書き出しON/OFF
    #[serde(default = "default_status_json_enabled")]
    pub status_json_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            poll_interval_ms: DEFAULT_POLL_MS,
            log_enabled: DEFAULT_LOG_ENABLED,
            status_json_enabled: DEFAULT_STATUS_JSON_ENABLED,
        }
    }
}

pub fn load() -> Result<Settings, String> {
    storage::access(storage::SETTINGS, |path| match fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(err) => Err(err),
    })
}

pub fn save(settings: &Settings) -> Result<(), String> {
    storage::access(storage::SETTINGS, |path| {
        storage::write_json(path, &serde_json::to_vec_pretty(settings)?)
    })
}
