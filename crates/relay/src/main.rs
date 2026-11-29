//! 信令 + 中继服务（部署在 VPS 上的单二进制）
//!
//! Phase 0/1 未启用跨网：此文件为占位骨架。
//! Phase 2 实现内容：
//! - 设备注册表（device_id → 当前地址/在线状态，心跳保活）
//! - 信令：双方经此交换 NAT 映射地址 → UDP 打洞
//! - 中继：打洞失败时转发 E2E 密文流

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    tracing::info!("relay 占位：跨网信令/中继在 Phase 2 实现");
    Ok(())
}
