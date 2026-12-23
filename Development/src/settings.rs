use crate::storage;
use serde::{Deserialize, Serialize};
use std::{fs, io};

const DEFAULT_POLL_MS: u32 = 60_000;

/// アプリケーション設定
#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// APIポーリング間隔（ミリ秒）
    pub poll_interval_ms: u32,
    /// デバッグログ出力ON/OFF
    pub log_enabled: bool,
    /// status.json 書き出しON/OFF
    pub status_json_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            poll_interval_ms: DEFAULT_POLL_MS,
            log_enabled: false,
            status_json_enabled: true,
        }
    }
}

fn parse(data: &[u8]) -> io::Result<Settings> {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let mut settings: Settings = serde_json::from_slice(data)?;
    // 0 などを SetTimer に渡すと、極端に短い周期で API を呼び続ける。
    settings.poll_interval_ms = settings.poll_interval_ms.max(DEFAULT_POLL_MS);
    Ok(settings)
}

pub fn load() -> Result<Settings, String> {
    storage::access(storage::SETTINGS, |path| match fs::read(path) {
        Ok(data) => parse(&data),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(err) => Err(err),
    })
}

pub fn save(settings: &Settings) -> Result<(), String> {
    storage::access(storage::SETTINGS, |path| {
        storage::write_json(path, &serde_json::to_vec_pretty(settings)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_and_short_intervals_do_not_reenable_status_output() {
        let settings =
            parse(b"\xef\xbb\xbf{\"poll_interval_ms\":0,\"status_json_enabled\":false}").unwrap();
        assert_eq!(settings.poll_interval_ms, DEFAULT_POLL_MS);
        assert!(!settings.status_json_enabled);
        assert!(
            parse(br#"{"poll_interval_ms":300000}"#)
                .unwrap()
                .status_json_enabled
        );
        assert!(parse(b"{").is_err());
    }
}
