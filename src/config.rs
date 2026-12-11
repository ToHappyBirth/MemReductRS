//! 配置持久化：与 Mem Reduct 相同的键名，兼容 portable 模式。

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::sys;

pub struct Config {
    path: Option<PathBuf>,
    values: BTreeMap<String, String>,
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let mut values = BTreeMap::new();

        if let Some(path) = &path {
            if let Ok(text) = std::fs::read_to_string(path) {
                for line in text.lines() {
                    let line = line.trim();

                    if line.is_empty() || line.starts_with(';') || line.starts_with('[') {
                        continue;
                    }

                    if let Some((key, value)) = line.split_once('=') {
                        values.insert(key.trim().to_string(), value.trim().to_string());
                    }
                }
            }
        }

        Self { path, values }
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let mut text = String::new();

        for (key, value) in &self.values {
            text.push_str(key);
            text.push('=');
            text.push_str(value);
            text.push_str("\r\n");
        }

        // 先写临时文件再替换，避免写到一半崩溃导致配置损坏
        let temp = path.with_extension("tmp");

        if std::fs::write(&temp, &text).is_ok() && std::fs::rename(&temp, path).is_ok() {
            return;
        }

        let _ = std::fs::write(path, text);
    }

    pub fn get_u32(&self, key: &str, default: u32) -> u32 {
        self.values
            .get(key)
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(default)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.values.get(key).map(|value| value.to_lowercase()) {
            Some(value) => matches!(value.as_str(), "1" | "true" | "yes"),
            None => default,
        }
    }

    pub fn set_u32(&mut self, key: &str, value: u32) {
        self.values.insert(key.to_string(), value.to_string());
        self.save();
    }

    pub fn set_bool(&mut self, key: &str, value: bool) {
        self.values.insert(key.to_string(), if value { "true".into() } else { "false".into() });
        self.save();
    }

    // -------------------------------------------------- 语义化访问器

    pub fn reduct_mask(&self) -> u8 {
        (self.get_u32("ReductMask2", sys::MASK_DEFAULT as u32) as u8) & sys::MASK_ALL
    }

    pub fn set_reduct_mask(&mut self, mask: u8) {
        self.set_u32("ReductMask2", mask as u32);
    }

    pub fn limit(&self) -> u32 {
        // 界面上阈值只允许 20% ~ 90%
        self.get_u32("AutoreductValue", 90).clamp(20, 90)
    }

    pub fn interval(&self) -> u32 {
        // 界面上周期只允许 30 ~ 120 分钟
        self.get_u32("AutoreductIntervalValue", 30).clamp(30, 120)
    }

    pub fn tolerance(&self) -> i64 {
        self.get_u32("StatisticLastReduct", 0) as i64
    }

    pub fn set_tolerance(&mut self, timestamp: i64) {
        self.values.insert("StatisticLastReduct".into(), timestamp.to_string());
        self.save();
    }
}

/// portable：可执行文件旁边存在 `memreduct.ini` 时使用它，否则落在 %APPDATA%。
pub fn config_path() -> Option<PathBuf> {
    if let Ok(executable) = std::env::current_exe() {
        if let Some(directory) = executable.parent() {
            let portable = directory.join("memreduct.ini");

            if portable.exists() {
                return Some(portable);
            }
        }
    }

    std::env::var("APPDATA")
        .ok()
        .map(|appdata| PathBuf::from(appdata).join("Henry++").join("Mem Reduct").join("memreduct.ini"))
}
