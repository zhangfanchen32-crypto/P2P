//! 协议消息定义：控制流消息（QUIC 可靠双向流）+ 视频帧头（QUIC 单向流）
//!
//! 序列化统一用 postcard；跨流的消息由 transport 层做长度前缀分帧。

use serde::{Deserialize, Serialize};

/// 设备信息（设备列表 / 发现用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// 本机设备 ID（启动时生成的短 ID，后续接入信令后可固定）
    pub device_id: String,
    /// 展示名（主机名）
    pub name: String,
    pub os: String,
}

/// 控制流消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello(DeviceInfo),
    AuthRequest {
        id: String,
        password: String,
    },
    AuthResult {
        ok: bool,
        reason: String,
    },
    /// 协商视频参数（被控端 → 控制端，编码开始前发送）
    VideoConfig {
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: String,
    },
    /// 输入事件（控制端 → 被控端）
    Input(InputEvent),
    ClipboardText {
        text: String,
    },
    Heartbeat,
    Disconnect {
        reason: String,
    },
    // ---------- 文件传输（控制流承载：可靠有序） ----------
    FileListReq {
        path: String,
    },
    FileListResp {
        ok: bool,
        reason: String,
        entries: Vec<FileEntry>,
    },
    FilePullReq {
        path: String,
    },
    FilePushReq {
        name: String,
        size: u64,
    },
    FileChunk {
        data: Vec<u8>,
    },
    FileDone {
        ok: bool,
        reason: String,
    },
}

/// 输入事件（均为 Windows 语义；鼠标坐标归一化到 0..65535 以适配 SendInput 绝对模式）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove { x: u16, y: u16 },
    MouseButtonDown { button: u8 }, // 0=左 1=右 2=中
    MouseButtonUp { button: u8 },
    MouseWheel { delta: f32 },
    // Low 16 bits: Windows VK. High 16 bits: optional Windows scan code (including E0).
    KeyDown { keycode: u32 },
    KeyUp { keycode: u32 },
}

/// 视频帧头（单向流分帧：u32 长度 + postcard 帧头 + H.264 数据）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFrameHead {
    /// 采集时间戳（Unix 微秒），端到端延迟测量的基准
    pub capture_ts_us: u64,
    pub frame_idx: u64,
    pub keyframe: bool,
}

/// 视频配置档位（设置页 ↔ 编码器）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityPreset {
    pub name: String,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// 文件列表条目
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

impl Default for QualityPreset {
    fn default() -> Self {
        Self {
            name: "流畅".into(),
            fps: 30,
            bitrate_kbps: 6000,
        }
    }
}
