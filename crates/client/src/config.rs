//! 配置持久化：%APPDATA%/p2p-remote/config.json

use std::path::PathBuf;

use anyhow::Result;
use proto::QualityPreset;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// 本机设备 ID（首次生成后固定）
    pub device_id: String,
    /// 远程协助验证码（可手动重新生成）
    pub assist_password: String,
    /// 允许远程协助（被控开关）
    pub allow_assist: bool,
    /// 画质档位
    pub preset: QualityPreset,
}

pub fn config_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("p2p-remote")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn load_config() -> Result<Config> {
    let path = config_path();
    if path.exists() {
        let raw = std::fs::read_to_string(&path)?;
        return Ok(serde_json::from_str(&raw)?);
    }
    let cfg = Config {
        device_id: gen_device_id(),
        assist_password: gen_password(),
        allow_assist: true,
        preset: QualityPreset::default(),
    };
    save_config(&cfg)?;
    Ok(cfg)
}

pub fn save_config(cfg: &Config) -> Result<()> {
    let path = config_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, serde_json::to_string_pretty(cfg)?)?;
    Ok(())
}

/// 短设备 ID：8 位十六进制
fn gen_device_id() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        ^ (std::process::id() as u64) << 32;
    format!("{:08X}", n & 0xFFFF_FFFF)
}

/// UU 风格验证码：8 位大写字母数字（避免易混淆字符）
pub fn gen_password() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut s = String::new();
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    for _ in 0..8 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        s.push(CHARS[((seed >> 33) as usize) % CHARS.len()] as char);
    }
    s
}
