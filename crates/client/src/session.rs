//! 会话（进程内）：采集 → 硬编 → QUIC → 解码 → 渲染 的完整管线 + 会话窗口
//!
//! 两种使用方式：
//! - `pipeline::spawn`：只起管线线程（rig 独立工具用，配自己的事件循环）
//! - `Session`：进程内会话窗口（launcher 用，窗口默认隐藏，连接后显示）

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use capture::{now_us, DesktopCapturer};
use decode::{pack_nv12, ColorMatrix, MfDecoder};
use encode::MfEncoder;
use proto::{ControlMsg, InputEvent, VideoFrameHead};
use crate::incoming_file::IncomingFile;
use crate::view::{DesktopPointer, DesktopViewport};
use tao::event::{ElementState, WindowEvent};
use tao::keyboard::{KeyCode, ModifiersState};
use tao::window::Fullscreen;
use tao::window::Window;

pub const BIND_ADDR: &str = "127.0.0.1:47474";
const BT709_CODEC: &str = "H264/BT709-limited";
// A fixed-size postcard tuple suffix is invisible to older AuthRequest readers.
const BT709_CAPABILITY: [u8; 4] = *b"C709";
const QUALITY_TAG: [u8; 4] = *b"FPS1";
const DETAIL_TAG: [u8; 4] = *b"HQ01";
const DETAIL_KBPS_1080P: u32 = 40_000;

fn encoder_bitrate(fps: u32, preset_kbps: u32, width: u32, height: u32) -> u32 {
    if (fps, preset_kbps) != (60, DETAIL_KBPS_1080P) { return preset_kbps; }
    let pixels = u64::from(width) * u64::from(height);
    // Even smaller desktops get more detail than the fixed 20 Mbps preset.
    (pixels.min(3 * 1920 * 1080) * u64::from(DETAIL_KBPS_1080P) / (1920 * 1080))
        .max(30_000) as u32
}

// Keep the auth frame byte-compatible with the previous BT.709 release.
// Older hosts ignore the following heartbeat and keep their local preset.
async fn send_session_request(
    tx: &mut (impl tokio::io::AsyncWrite + Unpin), auth: ControlMsg, preset: &proto::QualityPreset,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut frames = Vec::new();
    transport::send_ctrl(&mut frames, &(auth, BT709_CAPABILITY)).await?;
    if (preset.fps, preset.bitrate_kbps) == (60, DETAIL_KBPS_1080P) {
        // Older hosts parse the supported 20 Mbps pair and ignore the optional suffix.
        transport::send_ctrl(&mut frames, &(ControlMsg::Heartbeat, QUALITY_TAG, 60u32, 20_000u32, DETAIL_TAG)).await?;
    } else {
        transport::send_ctrl(&mut frames, &(ControlMsg::Heartbeat, QUALITY_TAG, preset.fps, preset.bitrate_kbps)).await?;
    }
    tx.write_all(&frames).await?;
    Ok(())
}

async fn requested_quality(
    rx: &mut (impl tokio::io::AsyncBufRead + Unpin),
    fallback: (u32, u32),
) -> Result<((u32, u32), Option<ControlMsg>)> {
    use tokio::io::AsyncBufReadExt;
    // Old controllers wait for VideoConfig immediately after authenticating.
    match tokio::time::timeout(Duration::from_millis(250), rx.fill_buf()).await {
        Err(_) => return Ok((fallback, None)),
        Ok(result) => { anyhow::ensure!(!result?.is_empty(), "控制端已断开"); }
    }
    let body = tokio::time::timeout(Duration::from_secs(8), transport::read_control_body(rx)).await??;
    let (message, suffix) = postcard::take_from_bytes::<ControlMsg>(&body)?;
    if matches!(message, ControlMsg::Heartbeat) && suffix.starts_with(&QUALITY_TAG) {
        let ((fps, bitrate), extra) = postcard::take_from_bytes::<(u32, u32)>(&suffix[QUALITY_TAG.len()..])?;
        anyhow::ensure!(matches!((fps, bitrate), (30, 6000) | (60, 12000) | (60, 20000)), "不支持的画质档位");
        let detail = (fps, bitrate) == (60, 20_000) && extra == DETAIL_TAG;
        return Ok(((fps, if detail { DETAIL_KBPS_1080P } else { bitrate }), None));
    }
    Ok((fallback, Some(message)))
}

fn stream_matrix(codec: &str) -> ColorMatrix {
    if codec == BT709_CODEC { ColorMatrix::Bt709 } else { ColorMatrix::Legacy }
}

fn frame_clock(fps: u32) -> tokio::time::Interval {
    let mut timer = tokio::time::interval(Duration::from_secs_f64(1.0 / fps.max(1) as f64));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer
}

#[cfg(test)]
#[tokio::test]
async fn fps_request_overrides_host_preset_and_preserves_legacy_auth() -> Result<()> {
    use tokio::io::{AsyncReadExt, BufReader};
    for (fps, bitrate_kbps) in [(30, 6000), (60, 12000), (60, 20000), (60, DETAIL_KBPS_1080P)] {
        let preset = proto::QualityPreset { fps, bitrate_kbps, name: "test".into() };
        let mut wire = Vec::new();
        let auth = ControlMsg::AuthRequest { id: "test".into(), password: "test".into() };
        send_session_request(&mut wire, auth, &preset).await?;
        if bitrate_kbps == DETAIL_KBPS_1080P {
            let mut legacy = BufReader::new(&wire[..]);
            let _ = transport::read_control_body(&mut legacy).await?;
            let heartbeat = transport::read_control_body(&mut legacy).await?;
            let (_, suffix) = postcard::take_from_bytes::<ControlMsg>(&heartbeat)?;
            assert_eq!(postcard::from_bytes::<(u32,u32)>(&suffix[QUALITY_TAG.len()..])?, (60,20_000));
        }
        let mut reader = BufReader::new(&wire[..]);
        let body = transport::read_control_body(&mut reader).await?;
        assert_eq!(&postcard::take_from_bytes::<ControlMsg>(&body)?.1[..], BT709_CAPABILITY);
        let (quality, first) = requested_quality(&mut reader, (30, 6000)).await?;
        assert_eq!(quality, (fps, bitrate_kbps));
        assert!(first.is_none());
        assert_eq!(reader.read(&mut [0; 1]).await?, 0);
    }
    let (_old_client, stream) = tokio::io::duplex(128);
    let (quality, _) = requested_quality(&mut BufReader::new(stream), (30, 6000)).await?;
    assert_eq!(quality, (30, 6000));
    Ok(())
}

#[test]
fn detail_bitrate_follows_source_pixels() {
    for (width, height, expected) in [(1280,720,30_000), (1920,1080,40_000),
        (1440,2560,71_111), (3840,2160,120_000)] {
        assert_eq!(encoder_bitrate(60, DETAIL_KBPS_1080P, width, height), expected);
        assert_eq!(encoder_bitrate(60, 20_000, width, height), 20_000);
    }
}

fn read_auth_capabilities(body: &[u8]) -> Result<(ControlMsg, ColorMatrix)> {
    let (auth, suffix) = postcard::take_from_bytes::<ControlMsg>(body)?;
    let matrix = if suffix == BT709_CAPABILITY { ColorMatrix::Bt709 } else { ColorMatrix::Legacy };
    Ok((auth, matrix))
}

#[cfg(test)]
#[test]
fn color_negotiation_is_compatible_with_legacy_clients() {
    let auth = ControlMsg::AuthRequest { id: "test".into(), password: "test".into() };
    let legacy = postcard::to_allocvec(&auth).unwrap();
    let modern = postcard::to_allocvec(&(auth, BT709_CAPABILITY)).unwrap();
    assert!(matches!(read_auth_capabilities(&legacy).unwrap().1, ColorMatrix::Legacy));
    assert!(matches!(read_auth_capabilities(&modern).unwrap().1, ColorMatrix::Bt709));
    assert!(matches!(postcard::from_bytes::<ControlMsg>(&modern).unwrap(),
        ControlMsg::AuthRequest { id, password } if id == "test" && password == "test"));
    assert!(matches!(stream_matrix("H264"), ColorMatrix::Legacy));
    assert!(matches!(stream_matrix(BT709_CODEC), ColorMatrix::Bt709));
}

/// 无 tty 环境下 stdout 块缓冲会丢日志：统一走 stderr 并立即 flush
macro_rules! logln {
    ($($t:tt)*) => {{
        let mut err = std::io::stderr().lock();
        let _ = std::io::Write::write_all(&mut err, format!($($t)*).as_bytes());
        let _ = std::io::Write::flush(&mut err);
    }};
}
pub(crate) use logln;

// ==================== 管线线程 ====================

pub mod pipeline {
    use super::*;
    use encode::{MfEncoder, SyncMfEncoder};

    /// 编码器封装：优先硬件（异步 MFT，单次 ProcessOutput 修正后重试），
    /// 初始化或首帧失败一次性回退软件（同步 MFT）
    pub(crate) enum EncoderAny {
        Hw(MfEncoder),
        Sw(SyncMfEncoder),
    }

    impl EncoderAny {
        pub(crate) fn encode(
            &mut self,
            nv12: &[u8],
            ts_us: u64,
        ) -> Result<Vec<encode::EncodedPacket>> {
            match self {
                Self::Hw(e) => e.encode(nv12, ts_us),
                Self::Sw(e) => e.encode(nv12, ts_us),
            }
        }
    }

    /// 无 tty 环境下 stdout 块缓冲会导致日志丢失：统一走 stderr 并立即 flush
    macro_rules! logln {
        ($($t:tt)*) => {{
            let mut err = std::io::stderr().lock();
            let _ = std::io::Write::write_all(&mut err, format!($($t)*).as_bytes());
            let _ = std::io::Write::flush(&mut err);
        }};
    }
    pub(crate) use logln;

    /// 启动被控端 + 控制端接收两组线程。`stop` 置位后线程自行退出。
    pub fn spawn(
        fps: u32,
        bitrate: u32,
        inject: bool,
        frame_tx: mpsc::SyncSender<Nv12Frame>,
        input_rx: tokio::sync::mpsc::Receiver<InputEvent>,
        stop: std::sync::Arc<AtomicBool>,
        frame_notify: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Vec<std::thread::JoinHandle<()>> {
        let mut handles = Vec::new();
        let stop2 = stop.clone();
        let notify2 = frame_notify.clone();
        handles.push(
            std::thread::Builder::new()
                .name("agent".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build();
                    match rt {
                        Ok(rt) => {
                            if let Err(e) = rt.block_on(agent_loop(fps, bitrate, inject, stop2)) {
                                logln!("[agent] 管线出错: {e:#}\n");
                            }
                        }
                        Err(e) => logln!("[agent] runtime 建失败: {e}\n"),
                    }
                })
                .expect("spawn agent"),
        );
        handles.push(
            std::thread::Builder::new()
                .name("server".into())
                .spawn(move || {
                    // MfDecoder 含 COM 接口（!Send）：current-thread runtime + LocalSet
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            logln!("[server] runtime 建失败: {e}\n");
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    if let Err(e) =
                        local.block_on(&rt, server_loop(frame_tx, input_rx, stop, notify2))
                    {
                        logln!("[server] 管线出错: {e:#}\n");
                    }
                })
                .expect("spawn server"),
        );
        handles
    }

    async fn agent_loop(fps: u32, bitrate: u32, inject: bool, stop: ArcStop) -> Result<()> {
        let conn = transport::connect(super::BIND_ADDR.parse()?).await?;
        logln!("[agent] QUIC 已连接\n");
        let (mut ctrl_tx, ctrl_rx) = conn.open_bi().await?;
        let mut video = conn.open_uni().await?;

        let mut capturer = DesktopCapturer::new()?;
        let (w, h) = capturer.size();
        let bitrate = encoder_bitrate(fps, bitrate, w, h);
        logln!("[agent] 采集 {w}x{h}，启动编码器…\n");
        // 优先硬件编码（NVENC MFT）；初始化失败直接软件
        let mut encoder = match MfEncoder::new(w, h, fps, bitrate) {
            Ok(e) => {
                logln!("[agent] 使用硬件编码 MFT\n");
                EncoderAny::Hw(e)
            }
            Err(e) => {
                logln!("[agent] 硬件编码器不可用({e:#})，用软件编码\n");
                EncoderAny::Sw(SyncMfEncoder::new(w, h, fps, bitrate).context("软件编码器初始化失败")?)
            }
        };

        transport::send_ctrl(
            &mut ctrl_tx,
            &ControlMsg::VideoConfig {
                width: w,
                height: h,
                fps,
                bitrate_kbps: bitrate,
                codec: BT709_CODEC.into(),
            },
        )
        .await?;

        // 输入接收 + 文件请求应答（网络 → 注入/文件）
        tokio::task::spawn(super::agent_control_handler(ctrl_tx, ctrl_rx, inject, None));

        let mut timer = frame_clock(fps);
        let mut sent_frames = 0u64;
        let mut last_nv12: Option<Vec<u8>> = None; // 桌面静止时重喂上一帧
        loop {
            if stop.load(Ordering::Relaxed) {
                tracing::info!("[agent] 停止");
                return Ok(());
            }
            timer.tick().await;

            // 桌面无更新时重喂上一帧：保持编码管道流动、对端画面持续刷新
            if let Some(frame) = capturer.grab_now().context("grab_now 采集失败")? {
                anyhow::ensure!((frame.width, frame.height) == (w, h), "桌面分辨率已变化，请重新连接");
                let nv = pack_nv12(&frame.bgra, w, h, ColorMatrix::Bt709);
                last_nv12 = Some(nv);
            }
            let Some(nv) = &last_nv12 else { continue };
            let nv12: &[u8] = nv;
            // 时间戳统一用「本次喂入时刻」：重喂帧也携带当前时间，
            // 否则静止期间 ts 冻结、收帧延迟测量虚增
            let ts_us = capture::now_us();
            let packets = match encoder.encode(&nv12, ts_us) {
                Ok(p) => p,
                Err(e) if matches!(encoder, EncoderAny::Hw(_)) => {
                    // 硬件路径首帧失败：切换软件编码器并继续
                    logln!("[agent] 硬件编码出错，回退软件编码: {e:#}\n");
                    encoder = EncoderAny::Sw(
                        SyncMfEncoder::new(w, h, fps, bitrate)
                            .context("软件编码器初始化失败")?,
                    );
                    encoder.encode(&nv12, ts_us)?
                }
                Err(e) => return Err(e.context("encode 编码失败")),
            };
            for p in packets {
                transport::send_video_frame(
                    &mut video,
                    &VideoFrameHead {
                        capture_ts_us: ts_us,
                        frame_idx: sent_frames,
                        keyframe: p.keyframe,
                    },
                    &p.data,
                )
                .await?;
                sent_frames += 1;
            }
            // 发送端速率统计（每 60 帧）
            static SEND_STAT: std::sync::Mutex<Option<(u64, Instant)>> =
                std::sync::Mutex::new(None);
            if sent_frames % 60 == 0 && sent_frames > 0 {
                let mut st = SEND_STAT.lock().unwrap();
                match *st {
                    Some((last_f, t0)) => {
                        let dt = t0.elapsed().as_secs_f64();
                        logln!(
                            "[agent] 发送速率 {:.1}fps（间隔 {:.2}s）\n",
                            (sent_frames - last_f) as f64 / dt,
                            dt
                        );
                        *st = Some((sent_frames, Instant::now()));
                    }
                    None => {
                        *st = Some((sent_frames, Instant::now()));
                    }
                }
            }
        }
    }

    async fn video_loop(
        conn: quinn::Connection,
        frame_tx: mpsc::SyncSender<Nv12Frame>,
        stop: ArcStop,
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        fps: u32,
        frame_notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        let _ = &frame_tx;
        let mut video = conn.accept_uni().await.context("接受视频流失败")?;
        let mut decoder = MfDecoder::with_fps(width, height, fps).context("解码器初始化失败")?;
        let mut frames_out = 0u64;
        let mut net_lat_sum = 0f64;
        let mut dec_ms_sum = 0f64;
        let mut stat_frames = 0u64;
        let mut stat_ts = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (head, data) = transport::recv_video_frame(&mut video).await?;
            let net_lat = now_us().saturating_sub(head.capture_ts_us) as f64 / 1000.0;
            let t0 = Instant::now();
            let dec_res = decoder.decode(&data, head.capture_ts_us * 10);
            let dec_ms = t0.elapsed().as_secs_f64() * 1000.0;
            net_lat_sum += net_lat;
            dec_ms_sum += dec_ms;
            stat_frames += 1;
            match dec_res {
                Ok(frames) => {
                    for mut f in frames {
                        f.matrix = matrix;
                        frames_out += 1;
                        // 有界通道 + 丢帧：渲染端（或最小化的窗口）跟不上时丢最旧帧保延迟
                        if frame_tx.try_send(f).is_ok() { frame_notify(); }
                    }
                }
                Err(e) => tracing::warn!("解码出错，跳过包: {e}"),
            }
            if stat_frames % 60 == 0 && stat_ts.elapsed() >= Duration::from_secs(2) {
                let window_s = stat_ts.elapsed().as_secs_f64();
                logln!(
                    "[server] 收帧延迟 avg {:.1}ms | 解码耗时 avg {:.1}ms/帧 | 吞吐 {:.1}fps | 已解 {frames_out}\n",
                    net_lat_sum / stat_frames as f64,
                    dec_ms_sum / stat_frames as f64,
                    stat_frames as f64 / window_s,
                );
                net_lat_sum = 0.0;
                dec_ms_sum = 0.0;
                stat_frames = 0;
                stat_ts = Instant::now();
            }
        }
    }

    async fn server_loop(
        frame_tx: mpsc::SyncSender<Nv12Frame>,
        mut input_rx: tokio::sync::mpsc::Receiver<InputEvent>,
        stop: ArcStop,
        frame_notify: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        let ep = transport::server_endpoint(super::BIND_ADDR.parse()?)?;
        let conn = ep
            .accept()
            .await
            .context("accept 失败")?
            .await
            .context("连接握手失败")?;

        let (mut ctrl_tx, mut ctrl_rx) = conn.accept_bi().await?;
        let (cfg_w, cfg_h, matrix, fps) = match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
            ControlMsg::VideoConfig {
                width, height, fps, codec, ..
            } => {
                logln!("[server] 视频配置 {width}x{height}@{fps}\n");
                (width, height, stream_matrix(&codec), fps)
            }
            _ => anyhow::bail!("未收到视频配置"),
        };

                let stop_video = stop.clone();
                let video_task = tokio::task::spawn_local(async move {
                    if let Err(e) = video_loop(conn, frame_tx, stop_video, cfg_w, cfg_h, matrix, fps, frame_notify).await {
                        logln!("[server] 视频任务出错: {e:#}\n");
                    }
                });

        // 输入转发（窗口事件 → 控制流）
        loop {
            if stop.load(Ordering::Relaxed) {
                tracing::info!("[server] 停止");
                return Ok(());
            }
            let mut sent_any = false;
            while let Ok(ev) = input_rx.try_recv() {
                transport::send_ctrl(&mut ctrl_tx, &ControlMsg::Input(ev)).await?;
                sent_any = true;
            }
            if video_task.is_finished() {
                return Ok(());
            }
            if !sent_any {
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
        }
    }

    type ArcStop = std::sync::Arc<AtomicBool>;
}

pub type Nv12Frame = decode::Nv12Frame;

#[derive(Default)]
struct ConnectionInfo {
    target: Option<(u32, u32)>,
    resolution: Option<(u32, u32)>,
    path: String,
    rtt: Option<Duration>,
    received_mbps: Option<f64>,
}

const RECONNECT_DELAYS: [u64; 3] = [1, 2, 4];
const STABLE_SESSION: Duration = Duration::from_secs(10);

#[derive(Default)]
struct ReconnectPlan {
    attempts: usize,
    first_frame: Option<Instant>,
    retry_at: Option<Instant>,
}

impl ReconnectPlan {
    fn on_failure(&mut self, now: Instant, retryable: bool, local_preview: bool) -> bool {
        let previous_frame = self.first_frame.take();
        if !retryable || local_preview || (previous_frame.is_none() && self.attempts == 0) {
            return false;
        }
        if previous_frame.is_some_and(|time| now.duration_since(time) >= STABLE_SESSION) {
            self.attempts = 0;
        }
        let Some(delay) = RECONNECT_DELAYS.get(self.attempts) else { return false };
        self.retry_at = Some(now + Duration::from_secs(*delay));
        self.attempts += 1;
        true
    }

    fn status(&self) -> Option<String> {
        if self.attempts == 0 || self.first_frame.is_some() { return None; }
        Some(format!("连接中断，正在重连（{}/{}）", self.attempts, RECONNECT_DELAYS.len()))
    }
}

#[test]
fn reconnect_only_after_a_real_frame_and_respects_backoff() {
    let now = Instant::now();
    let mut plan = ReconnectPlan::default();
    assert!(!plan.on_failure(now, true, false));
    plan.first_frame = Some(now);
    assert!(!plan.on_failure(now, true, true));
    plan.first_frame = Some(now);
    assert!(!plan.on_failure(now, false, false));
    plan.first_frame = Some(now);
    for (attempt, delay) in RECONNECT_DELAYS.into_iter().enumerate() {
        assert!(plan.on_failure(now, true, false));
        assert_eq!(plan.attempts, attempt + 1);
        assert_eq!(plan.retry_at.take(), Some(now + Duration::from_secs(delay)));
    }
    assert!(!plan.on_failure(now, true, false));
    plan.first_frame = Some(now);
    assert!(plan.on_failure(now + STABLE_SESSION, true, false));
    assert_eq!(plan.attempts, 1);
}

#[derive(Clone)]
struct RemoteTarget {
    address: String,
    device_id: String,
    password: String,
    local_preview: bool,
    config: Arc<std::sync::Mutex<crate::Config>>,
}

struct RemoteFailure {
    message: String,
    retryable: bool,
}

#[derive(Debug)]
struct SessionRejected(String);

impl std::fmt::Display for SessionRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for SessionRejected {}

// ==================== wgpu 渲染 ====================

const SHADER: &str = r#"
struct VSOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VSOut {
    var p = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    var o: VSOut;
    let xy = p[vi];
    o.pos = vec4(xy, 0.0, 1.0);
    o.uv = vec2((xy.x + 1.0) * 0.5, 1.0 - (xy.y + 1.0) * 0.5);
    return o;
}

@group(0) @binding(0) var texY: texture_2d<f32>;
@group(0) @binding(1) var texUV: texture_2d<f32>;
@group(0) @binding(2) var lumaSampler: sampler;
@group(0) @binding(3) var chromaSampler: sampler;

override surfaceSrgb: bool = false;
override bt709: bool = false;

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    let low = rgb / 12.92;
    let high = pow((rgb + vec3(0.055)) / 1.055, vec3(2.4));
    return select(high, low, rgb <= vec3(0.04045));
}

// Integrate two adjacent texels with one linear sample. The first component
// is the sample location in texel space, the second is its covered width.
fn pair_tap(start: f32, lo: f32, hi: f32) -> vec2<f32> {
    let middle = clamp(start + 1.0, lo, hi);
    let a = middle - max(start, lo);
    let b = min(start + 2.0, hi) - middle;
    let weight = a + b;
    return vec2(start + 0.5 + b / weight, weight);
}

fn desktop_sample(tex: texture_2d<f32>, native_sampler: sampler, uv: vec2<f32>,
                  dx: vec2<f32>, dy: vec2<f32>) -> vec4<f32> {
    let size = vec2<f32>(textureDimensions(tex, 0));
    let step_uv = abs(dx) + abs(dy);
    let footprint = step_uv * size;
    // At native size or magnified, retain the original sampler. An exact
    // 2:1 reduction on both axes is already a 2x2 box in hardware.
    if all(footprint <= vec2(1.0001)) || all(abs(footprint - vec2(2.0)) < vec2(0.0001)) {
        return textureSampleGrad(tex, native_sampler, uv, dx, dy);
    }
    var sum = vec4(0.0);
    if any(footprint > vec2(16.0)) {
        // Bound the work for very small windows, sampling across the whole pixel.
        for (var y = 0; y < 4; y++) {
            for (var x = 0; x < 4; x++) {
                let offset = (vec2<f32>(f32(x), f32(y)) + vec2(0.5)) * 0.25 - vec2(0.5);
                sum += textureSampleLevel(tex, chromaSampler, uv + offset * step_uv, 0.0);
            }
        }
        return sum / 16.0;
    }
    let lo = max(vec2(0.0), uv * size - footprint * 0.5);
    let hi = min(size, uv * size + footprint * 0.5);
    for (var y = floor(lo.y); y < hi.y; y += 2.0) {
        let ty = pair_tap(y, lo.y, hi.y);
        for (var x = floor(lo.x); x < hi.x; x += 2.0) {
            let tx = pair_tap(x, lo.x, hi.x);
            sum += textureSampleLevel(tex, chromaSampler, vec2(tx.x, ty.x) / size, 0.0) * tx.y * ty.y;
        }
    }
    return sum / ((hi.x - lo.x) * (hi.y - lo.y));
}

@fragment
fn fs(in: VSOut) -> @location(0) vec4<f32> {
    // Invert decode::bgra_to_nv12, which packs desktop sRGB with fixed coefficients.
    let dx = dpdx(in.uv);
    let dy = dpdy(in.uv);
    let y = (desktop_sample(texY, lumaSampler, in.uv, dx, dy).r - 16.0 / 255.0) * 256.0;
    let uv = (desktop_sample(texUV, chromaSampler, in.uv, dx, dy).rg - vec2(128.0 / 255.0)) * 256.0;
    let blueDelta = uv.x / 44.0;
    let greenDelta = (uv.y + 85.0 * blueDelta) / 52.0;
    let red = (y - 157.0 * greenDelta - 26.0 * blueDelta) / 230.0;
    var decoded = vec3(red, red + greenDelta, red + blueDelta);
    if bt709 {
        let luma = y * (255.0 / (256.0 * 219.0));
        let cbcr = uv * (255.0 / (256.0 * 224.0));
        decoded = vec3(luma + 1.5748 * cbcr.y, luma - dot(cbcr, vec2(0.187324, 0.468124)), luma + 1.8556 * cbcr.x);
    }
    let rgb = clamp(decoded, vec3(0.0), vec3(1.0));
    if surfaceSrgb {
        return vec4(srgb_to_linear(rgb), 1.0);
    }
    return vec4(rgb, 1.0);
}
"#;

pub struct Renderer {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub pipeline: wgpu::RenderPipeline,
    bt709_pipeline: wgpu::RenderPipeline,
    matrix: ColorMatrix,
    bind_layout: wgpu::BindGroupLayout,
    luma_sampler: wgpu::Sampler,
    chroma_sampler: wgpu::Sampler,
    tex_y: Option<wgpu::Texture>,
    tex_uv: Option<wgpu::Texture>,
    bind: Option<wgpu::BindGroup>,
}

impl Renderer {
    /// 必须在主线程调用（surface 绑定窗口）
    pub fn new(window: &Window) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::default());
            let surface = unsafe {
                instance
                    .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::from_window(window)?)?
            };
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                })
                .await
                .context("无可用 GPU 适配器")?;
            let (device, queue) = adapter
                .request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("session"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default(),
                        memory_hints: Default::default(),
                    },
                    None,
                )
                .await?;
            let caps = surface.get_capabilities(&adapter);
            let format = caps.formats[0];
            let size = window.inner_size();
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: size.width.max(1),
                height: size.height.max(1),
                present_mode: wgpu::PresentMode::AutoNoVsync,
                alpha_mode: caps.alpha_modes[0],
                view_formats: vec![],
                desired_maximum_frame_latency: 1,
            };
            surface.configure(&device, &config);

            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("yuv"),
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
            let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("yuv-bind"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("yuv-pipe"),
                bind_group_layouts: &[&bind_layout],
                push_constant_ranges: &[],
            });
            let create_pipeline = |bt709: bool| {
                let fragment_constants = std::collections::HashMap::from([
                    ("surfaceSrgb".into(), u8::from(format.is_srgb()) as f64),
                    ("bt709".into(), u8::from(bt709) as f64),
                ]);
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("yuv-pipe"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: "vs",
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: "fs",
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions {
                            constants: &fragment_constants,
                            ..Default::default()
                        },
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                })
            };
            let pipeline = create_pipeline(false);
            let bt709_pipeline = create_pipeline(true);
            let luma_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Nearest,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            let chroma_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            Ok(Self {
                device,
                queue,
                surface,
                config,
                pipeline,
                bt709_pipeline,
                matrix: ColorMatrix::Legacy,
                bind_layout,
                luma_sampler,
                chroma_sampler,
                tex_y: None,
                tex_uv: None,
                bind: None,
            })
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
    }

    pub fn update_frame(&mut self, f: &Nv12Frame) {
        self.matrix = f.matrix;
        let (w, h) = (f.width as usize, f.height as usize);
        let (tw, th) = self
            .tex_y
            .as_ref()
            .map(|t| (t.width() as usize, t.height() as usize))
            .unwrap_or((0, 0));
        if (tw, th) != (w, h) {
            let ty = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("y"),
                size: wgpu::Extent3d {
                    width: f.width,
                    height: f.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let tuv = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("uv"),
                size: wgpu::Extent3d {
                    width: f.width / 2,
                    height: f.height / 2,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yuv-bind"),
                layout: &self.bind_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &ty.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &tuv.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.luma_sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.chroma_sampler),
                    },
                ],
            });
            self.tex_y = Some(ty);
            self.tex_uv = Some(tuv);
            self.bind = Some(bind);
        }

        let Some(tex_y) = self.tex_y.as_ref() else { return };
        let Some(tex_uv) = self.tex_uv.as_ref() else { return };
        let y_plane = &f.data[..w * h];
        let uv_plane = &f.data[w * h..w * h + w * h / 2];
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: tex_y,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            y_plane,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(f.width),
                rows_per_image: Some(f.height),
            },
            wgpu::Extent3d {
                width: f.width,
                height: f.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: tex_uv,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            uv_plane,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(f.width),
                rows_per_image: Some(f.height / 2),
            },
            wgpu::Extent3d {
                width: f.width / 2,
                height: f.height / 2,
                depth_or_array_layers: 1,
            },
        );
    }

    pub fn viewport(&self) -> Option<DesktopViewport> {
        let source = self.tex_y.as_ref()?;
        DesktopViewport::fit((self.config.width, self.config.height), (source.width(), source.height()))
    }

    pub fn draw(&self) -> Result<bool> {
        let Some(bind) = self.bind.as_ref() else {
            return Ok(false); // 还没有首帧
        };
        let tex = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(error) => return Err(error).context("获取表面帧失败"),
        };
        let view = tex.texture.create_view(&Default::default());
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("session") });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("session-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            let view = self.viewport().context("画面尺寸无效")?;
            pass.set_viewport(view.x as f32, view.y as f32, view.width as f32, view.height as f32, 0.0, 1.0);
            pass.set_pipeline(match self.matrix {
                ColorMatrix::Bt709 => &self.bt709_pipeline,
                ColorMatrix::Legacy => &self.pipeline,
            });
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
        tex.present();
        Ok(true)
    }
}

// ==================== 进程内会话 ====================

/// 进程内会话：隐藏窗口待命，连接后显示并启动管线
pub struct Session {
    /// 持有顺序：window 最后 drop（surface 引用其句柄）
    renderer: Renderer,
    window: Window,
    frame_rx: mpsc::Receiver<Nv12Frame>,
    input_tx: Option<tokio::sync::mpsc::Sender<InputEvent>>,
    held_keys: Vec<u32>,
    pointer: DesktopPointer,
    modifiers: ModifiersState,
    fullscreen_chord: bool,
    center_chord: bool,
    pending_input: VecDeque<InputEvent>,
    keyboard_ready: bool,
    file_cmd_tx: Option<tokio::sync::mpsc::Sender<FileCmd>>,
    /// 文件事件槽（UI 经 /api?cmd=file_events 轮询拉取）
    file_evt_slot: Option<std::sync::Arc<std::sync::Mutex<Vec<FileEvent>>>>,
    remote_error_rx: Option<mpsc::Receiver<RemoteFailure>>,
    remote: Option<RemoteTarget>,
    reconnect: ReconnectPlan,
    cancel_remote: Option<tokio::sync::oneshot::Sender<()>>,
    notify: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    stop: Option<std::sync::Arc<AtomicBool>>,
    title_prefix: &'static str,
    latencies: VecDeque<f64>,
    rendered_frames: u64,
    connection_info: Arc<std::sync::Mutex<ConnectionInfo>>,
    stats_ts: Instant,
}

const REMOTE_TITLE: &str = "p2p 远程 — 会话";
const PREVIEW_TITLE: &str = "p2p 远程 — 本机预览（仅查看）";

impl Session {
    /// 主线程调用：创建隐藏的会话窗口并初始化渲染
    pub fn new_hidden<T>(el: &tao::event_loop::EventLoop<T>) -> Result<Self> {
        let window = tao::window::WindowBuilder::new()
            .with_title(REMOTE_TITLE)
            .with_inner_size(tao::dpi::LogicalSize::new(1280.0, 720.0))
            .with_visible(false)
            .build(el)?;
        let renderer = Renderer::new(&window)?;
        let (_frame_tx, frame_rx) = mpsc::sync_channel(2);
        Ok(Self {
            renderer,
            window,
            frame_rx,
            input_tx: None,
            held_keys: Vec::new(),
            pointer: DesktopPointer::default(),
            modifiers: ModifiersState::empty(),
            fullscreen_chord: false,
            center_chord: false,
            pending_input: VecDeque::new(),
            keyboard_ready: false,
            file_cmd_tx: None,
            file_evt_slot: None,
            remote_error_rx: None,
            remote: None,
            reconnect: ReconnectPlan::default(),
            cancel_remote: None,
            notify: None,
            stop: None,
            title_prefix: REMOTE_TITLE,
            latencies: VecDeque::new(),
            rendered_frames: 0,
            connection_info: Arc::default(),
            stats_ts: Instant::now(),
        })
    }

    pub fn window_id(&self) -> tao::window::WindowId {
        self.window.id()
    }

    pub fn window(&self) -> &Window { &self.window }

    pub fn toggle_fullscreen(&self) {
        let next = self.window.fullscreen().is_none()
            .then(|| Fullscreen::Borderless(self.window.current_monitor()));
        self.window.set_fullscreen(next);
    }

    pub fn can_send_files(&self) -> bool {
        self.file_cmd_tx.is_some() && self.title_prefix == REMOTE_TITLE
            && self.reconnect.first_frame.is_some()
    }

    pub fn connection_details(&self) -> String {
        if let Some(status) = self.reconnect.status() { return status; }
        let info = self.connection_info.lock().unwrap();
        let Some((fps, kbps)) = info.target else { return "正在连接远程桌面…".into() };
        let resolution = info.resolution.map_or("—".into(), |(w,h)| format!("{w} × {h}"));
        let rtt = info.rtt.map_or("—".into(), |value| format!("{:.1} ms", value.as_secs_f64()*1000.0));
        let receive = info.received_mbps.map_or("—".into(), |value| format!("{value:.2} Mbps"));
        format!("连接路径　{}\n网络往返时延　{rtt}\n\n远端分辨率　{resolution}\n目标帧率　{fps} FPS\n编码目标码率　{:.2} Mbps\n视频接收码率　{receive}", info.path, kbps as f64/1000.0)
    }

    pub fn is_running(&self) -> bool {
        self.stop.is_some() || self.remote.is_some()
    }

    /// 连接：显示窗口 + 启动管线
    pub fn start(&mut self, fps: u32, bitrate: u32) -> Result<()> {
        if self.is_running() {
            anyhow::bail!("会话已在进行中");
        }
        let (frame_tx, frame_rx) = mpsc::sync_channel(2);
        let (input_tx, input_rx) = tokio::sync::mpsc::channel(64);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let notify = self.notify.clone().unwrap_or_else(|| Arc::new(|| {}));
        pipeline::spawn(
            fps,
            bitrate,
            false,
            frame_tx,
            input_rx,
            stop.clone(),
            notify,
        );
        self.frame_rx = frame_rx;
        self.input_tx = Some(input_tx);
        self.connection_info = Arc::new(std::sync::Mutex::new(ConnectionInfo {
            target: Some((fps, bitrate)), path: "本机回环".into(), ..Default::default()
        }));
        self.stop = Some(stop);
        self.show(true, false);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.end_attempt();
        self.remote = None;
        self.reconnect = ReconnectPlan::default();
        self.file_evt_slot = None;
        self.window.set_visible(false);
        self.window.set_fullscreen(None);
        self.window.set_content_protection(false);
    }

    fn end_attempt(&mut self) {
        if let Some(cancel) = self.cancel_remote.take() { let _ = cancel.send(()); }
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.input_tx = None;
        self.held_keys.clear();
        self.pointer = DesktopPointer::default();
        self.modifiers = ModifiersState::empty();
        self.fullscreen_chord = false;
        self.center_chord = false;
        self.pending_input.clear();
        self.keyboard_ready = false;
        self.file_cmd_tx = None;
        self.remote_error_rx = None;
        let (_, empty_frames) = mpsc::sync_channel(2);
        self.frame_rx = empty_frames;
    }

    /// 连接远程被控设备（Phase 1 跨机模式）：解码远程视频流 + 输入转发 + 文件通道
    pub fn start_remote(
        &mut self,
        addr: String,
        peer_id: String,
        password: String,
        local_preview: bool,
        config: Arc<std::sync::Mutex<crate::Config>>,
    ) -> Result<()> {
        if self.is_running() {
            anyhow::bail!("会话已在进行中");
        }
        let fullscreen = config.lock().unwrap().start_fullscreen;
        let target = RemoteTarget { address: addr, device_id: peer_id, password, local_preview, config };
        self.file_evt_slot = Some(Arc::new(std::sync::Mutex::new(Vec::new())));
        self.begin_remote_attempt(&target, false)?;
        self.remote = Some(target);
        self.show(local_preview, fullscreen);
        Ok(())
    }

    fn begin_remote_attempt(&mut self, target: &RemoteTarget, reconnecting: bool) -> Result<()> {
        let (frame_tx, frame_rx) = mpsc::sync_channel(2);
        // 本机预览和被控端共用一个系统光标，回送输入会把光标移到屏幕坐标。
        let (input_tx, input_rx) = if target.local_preview {
            (None, None)
        } else {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            (Some(tx), Some(rx))
        };
        let (file_cmd_tx, file_cmd_rx) = tokio::sync::mpsc::channel(16);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let file_evt_slot = self.file_evt_slot.as_ref().context("会话事件未初始化")?.clone();
        let (remote_error_tx, remote_error_rx) = mpsc::channel();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let notify = self.notify.clone().unwrap_or_else(|| Arc::new(|| {}));
        self.connection_info = Arc::default();
        let preset = target.config.lock().unwrap().preset.clone();
        spawn_control(
            target.address.clone(),
            target.device_id.clone(),
            target.password.clone(),
            frame_tx,
            input_rx,
            file_cmd_rx,
            file_evt_slot,
            remote_error_tx,
            stop.clone(),
            notify,
            preset,
            self.connection_info.clone(),
            target.config.clone(),
            cancelled,
            reconnecting,
        )?;
        self.cancel_remote = Some(cancel);
        self.frame_rx = frame_rx;
        self.input_tx = input_tx;
        self.file_cmd_tx = Some(file_cmd_tx);
        self.remote_error_rx = Some(remote_error_rx);
        self.stop = Some(stop);
        Ok(())
    }

    fn show(&mut self, local_preview: bool, fullscreen: bool) {
        self.title_prefix = if local_preview { PREVIEW_TITLE } else { REMOTE_TITLE };
        self.rendered_frames = 0;
        self.latencies.clear();
        self.renderer.bind = None;
        self.renderer.tex_y = None;
        self.renderer.tex_uv = None;
        self.stats_ts = Instant::now();
        self.window.set_title(&format!("{} | 0.0 FPS", self.title_prefix));
        // 本机预览与采集共用桌面，窗口显示前将自己从采集画面排除。
        self.window.set_content_protection(local_preview);
        self.window.set_fullscreen(fullscreen.then(|| Fullscreen::Borderless(self.window.current_monitor())));
        self.window.set_visible(true);
        self.window.set_focus();
        self.window.request_redraw();
    }

    /// 发送文件命令（UI IPC 调用）
    pub fn file_sender(&self) -> Option<tokio::sync::mpsc::Sender<FileCmd>> {
        self.can_send_files().then(|| self.file_cmd_tx.clone()).flatten()
    }

    pub fn poll_remote(&mut self, devices: &DeviceMap) -> Option<String> {
        if let Some(rx) = &self.remote_error_rx {
            let failure = match rx.try_recv() {
                Ok(failure) => failure,
                Err(mpsc::TryRecvError::Disconnected) => RemoteFailure { message: "远程会话已结束".into(), retryable: false },
                Err(mpsc::TryRecvError::Empty) => return None,
            };
            let local_preview = self.remote.as_ref().is_none_or(|target| target.local_preview);
            let had_retries = self.reconnect.attempts > 0;
            if !self.reconnect.on_failure(Instant::now(), failure.retryable, local_preview) {
                self.stop();
                return Some(if had_retries { format!("自动重连结束：{}", failure.message) } else { failure.message });
            }
            self.end_attempt();
            self.connection_info = Arc::default();
            self.rendered_frames = 0;
            self.latencies.clear();
            if let Some(status) = self.reconnect.status() {
                self.window.set_title(&format!("{REMOTE_TITLE} | {status}"));
            }
            return None;
        }
        if self.reconnect.retry_at.is_some_and(|due| Instant::now() >= due) {
            self.reconnect.retry_at = None;
            let Some(mut target) = self.remote.clone() else { return None };
            if !target.address.starts_with("P2P-") {
                if let Some((address, _)) = devices.lock().unwrap().get(&target.device_id) {
                    target.address = address.clone();
                }
            }
            if let Err(error) = self.begin_remote_attempt(&target, true) {
                self.stop();
                return Some(format!("无法启动重连：{error:#}"));
            }
            self.remote = Some(target);
        }
        None
    }

    /// 取走并清空累积的文件事件
    pub fn drain_file_events(&self) -> Vec<FileEvent> {
        self.file_evt_slot
            .as_ref()
            .map(|s| std::mem::take(&mut *s.lock().unwrap()))
            .unwrap_or_default()
    }

    /// 设置帧到达通知（帧驱动渲染）
    pub fn set_frame_notify(&mut self, notify: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.notify = Some(notify);
    }

    /// 每次重绘：拉最新帧 + 绘制 + 延迟统计
    pub fn tick(&mut self, redraw: bool) {
        if !self.is_running() {
            return;
        }
        let mut latest: Option<Nv12Frame> = None;
        while let Ok(f) = self.frame_rx.try_recv() {
            latest = Some(f);
        }
        if latest.is_none() && !redraw { return; }
        if let Some(f) = &latest {
            if self.reconnect.first_frame.is_none() {
                let now = Instant::now();
                self.reconnect.first_frame = Some(now);
                self.stats_ts = now;
            }
            self.renderer.update_frame(f);
            self.keyboard_ready = self.title_prefix == REMOTE_TITLE && self.input_tx.is_some();
        }
        match self.renderer.draw() {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::warn!("绘制失败: {e}");
                return;
            }
        }
        if let Some(f) = latest {
            self.rendered_frames += 1;
            let lat_us = now_us().saturating_sub(f.ts_100ns / 10);
            self.latencies.push_back(lat_us as f64 / 1000.0);
            while self.latencies.len() > 120 {
                self.latencies.pop_front();
            }
        }
    }

    pub fn update_stats(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.stats_ts);
        if !self.is_running() || elapsed < Duration::from_secs(1) {
            return;
        }
        if self.reconnect.status().is_some() { return; }
        self.stats_ts = now;
        let rendered_frames = std::mem::take(&mut self.rendered_frames);
        let fps = rendered_frames as f64 / elapsed.as_secs_f64();
        let mut title = format!("{} | 实际 {fps:.1} FPS", self.title_prefix);
        if let Some((target, kbps)) = self.connection_info.lock().unwrap().target {
            title.push_str(&format!(" / 目标 {target} FPS"));
            if kbps > 0 { title.push_str(&format!(" · 目标码率 {:.1} Mbps", kbps as f64 / 1000.0)); }
        }
        if rendered_frames > 0 {
            let q = &self.latencies;
            let avg = q.iter().sum::<f64>() / q.len() as f64;
            let min = q.iter().copied().fold(f64::MAX, f64::min);
            let max = q.iter().copied().fold(0.0, f64::max);
            title.push_str(&format!(
                " | E2E 延迟 avg {avg:.1}ms / min {min:.1} / max {max:.1}"
            ));
        }
        self.window.set_title(&title);
    }

    // Preserve transitions in order when the bounded transport queue is busy.
    // Adjacent pointer moves can be replaced with the latest position.
    fn queue_input(&mut self, event: InputEvent) {
        if self.input_tx.is_none() { return; }
        if matches!(event, InputEvent::MouseMove { .. })
            && matches!(self.pending_input.back(), Some(InputEvent::MouseMove { .. })) {
            self.pending_input.pop_back();
        }
        self.pending_input.push_back(event);
        self.flush_input();
    }

    pub fn flush_input(&mut self) {
        use tokio::sync::mpsc::error::TrySendError;
        let Some(tx) = &self.input_tx else { return };
        while let Some(event) = self.pending_input.pop_front() {
            match tx.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    self.pending_input.push_front(event);
                    break;
                }
                Err(TrySendError::Closed(_)) => {
                    self.pending_input.clear();
                    break;
                }
            }
        }
    }

    /// 会话窗口的输入捕获与尺寸处理
    /// Returns true when the local control center shortcut was triggered.
    pub fn handle_window_event(&mut self, event: &WindowEvent) -> bool {
        if self.keyboard_ready {
            for input in self.pointer.translate(event, self.renderer.viewport()).into_iter().flatten() {
                self.queue_input(input);
            }
        }
        match event {
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = *modifiers,
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if self.is_running() && event.physical_key == KeyCode::Home &&
                    (self.center_chord || (self.modifiers.control_key() && self.modifiers.alt_key())) =>
            {
                if event.state == ElementState::Pressed && !event.repeat && !self.center_chord {
                    self.center_chord = true;
                    while let Some(keycode) = self.held_keys.pop() {
                        self.queue_input(InputEvent::KeyUp { keycode });
                    }
                    return true;
                }
                if event.state == ElementState::Released { self.center_chord = false; }
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if self.is_running() && event.physical_key == KeyCode::Enter &&
                    (self.fullscreen_chord || (self.modifiers.control_key() && self.modifiers.alt_key())) =>
            {
                if event.state == ElementState::Pressed {
                    if !event.repeat && !self.fullscreen_chord {
                        self.fullscreen_chord = true;
                        self.toggle_fullscreen();
                    }
                } else {
                    self.fullscreen_chord = false;
                    // An ordinary Enter might already be held when Ctrl+Alt are pressed.
                    if let Some(scan) = event.physical_key.to_scancode() {
                        if let Some(up) = keyboard_transition(&mut self.held_keys, scan, event.state, false) {
                            self.queue_input(up);
                        }
                    }
                }
            }
            WindowEvent::Resized(size) => self.renderer.resize(size.width, size.height),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } if self.keyboard_ready => {
                if let Some(scan) = event.physical_key.to_scancode() {
                    if let Some(input) = keyboard_transition(&mut self.held_keys, scan, event.state, event.repeat) {
                        self.queue_input(input);
                    }
                }
            }
            WindowEvent::Focused(false) => {
                self.modifiers = ModifiersState::empty();
                self.fullscreen_chord = false;
                self.center_chord = false;
                while let Some(keycode) = self.held_keys.pop() {
                    self.queue_input(InputEvent::KeyUp { keycode });
                }
            }
            _ => {}
        }
        false
    }
}

fn keyboard_transition(held: &mut Vec<u32>, scan: u32, state: ElementState, repeat: bool) -> Option<InputEvent> {
    let previous = held.iter().position(|key| key >> 16 == scan);
    match (state, previous) {
        (ElementState::Pressed, Some(i)) => Some(InputEvent::KeyDown { keycode: held[i] }),
        (ElementState::Pressed, None) if !repeat => {
            let keycode = agent::input::wire_keycode(scan)?;
            held.push(keycode);
            Some(InputEvent::KeyDown { keycode })
        }
        (ElementState::Released, Some(i)) => Some(InputEvent::KeyUp { keycode: held.remove(i) }),
        _ => None,
    }
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;

    #[test]
    fn keyboard_chord_and_repeat_round_trip() {
        use tao::keyboard::KeyCode;
        use ElementState::{Pressed, Released};
        let mut held = Vec::new();
        for (key, state, repeat) in [
            (KeyCode::ControlLeft, Pressed, false), (KeyCode::KeyC, Pressed, false),
            (KeyCode::KeyC, Pressed, true), (KeyCode::KeyC, Released, false),
            (KeyCode::ControlLeft, Released, false),
        ] {
            let scan = key.to_scancode().unwrap();
            let event = keyboard_transition(&mut held, scan, state, repeat).unwrap();
            let bytes = postcard::to_allocvec(&ControlMsg::Input(event)).unwrap();
            match postcard::from_bytes::<ControlMsg>(&bytes).unwrap() {
                ControlMsg::Input(InputEvent::KeyDown { keycode }) if state == Pressed => assert_eq!(keycode >> 16, scan),
                ControlMsg::Input(InputEvent::KeyUp { keycode }) if state == Released => assert_eq!(keycode >> 16, scan),
                _ => panic!("unexpected keyboard transition"),
            }
        }
        assert!(held.is_empty());
        assert!(keyboard_transition(&mut held, 0x1d, Released, false).is_none());
        assert!(keyboard_transition(&mut held, 0x1d, Pressed, true).is_none());
    }
}

// ==================== 文件传输（控制流承载） ====================

/// UI → 会话的文件操作命令
#[derive(Debug, Clone)]
pub enum FileCmd {
    List { path: String },
    Pull { remote_path: String },
    Push { local_path: String, remote_name: String },
}

/// 会话 → UI 的文件事件
#[derive(Debug, Clone)]
pub enum FileEvent {
    ListDone { ok: bool, reason: String, entries: Vec<proto::FileEntry> },
    Progress { name: String, bytes: u64, total: u64 },
    Done { ok: bool, reason: String, path: String },
}

pub fn sanitize_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect()
}

fn list_remote_dir(path: &str) -> (bool, String, Vec<proto::FileEntry>) {
    let mut entries = Vec::new();
    match std::fs::read_dir(path) {
        Ok(rd) => {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                entries.push(proto::FileEntry { name, is_dir, size });
            }
            (true, String::new(), entries)
        }
        Err(e) => (false, e.to_string(), entries),
    }
}

/// 被控端控制流处理：远程输入注入 + 文件请求应答（列表/拉取/接收上传）
pub(crate) async fn agent_control_handler(
    mut ctrl_tx: impl tokio::io::AsyncWrite + Unpin,
    mut ctrl_rx: impl tokio::io::AsyncRead + Unpin,
    inject: bool,
    mut first_message: Option<ControlMsg>,
) {
    let mut recv_file: Option<IncomingFile> = None;
    let mut session_input = agent::input::SessionInput::default();
    loop {
        let message = match first_message.take() {
            Some(message) => Ok(message),
            None => transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await,
        };
        match message {
            Ok(ControlMsg::Input(ev)) => {
                if inject {
                    if let Err(e) = session_input.apply(&ev) {
                        tracing::warn!("注入失败: {e}");
                    }
                }
            }
            Ok(ControlMsg::FileListReq { path }) => {
                let (ok, reason, entries) = list_remote_dir(&path);
                let _ = transport::send_ctrl(
                    &mut ctrl_tx,
                    &ControlMsg::FileListResp { ok, reason, entries },
                )
                .await;
            }
            Ok(ControlMsg::FilePullReq { path }) => {
                // 发送文件：FilePushReq 头 + 64KB 分块 + FileDone
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".into());
                match std::fs::File::open(&path) {
                    Ok(mut f) => {
                        let total = f.metadata().map(|m| m.len()).unwrap_or(0);
                        let send_res = transport::send_ctrl(
                            &mut ctrl_tx,
                            &ControlMsg::FilePushReq { name: name.clone(), size: total },
                        ).await;
                        if send_res.is_err() {
                            break;
                        }
                        let mut sent = 0u64;
                        let mut chunk = vec![0u8; 64 * 1024];
                        use std::io::Read as _;
                        loop {
                            let n = match f.read(&mut chunk) {
                                Ok(n) => n,
                                Err(_) => break,
                            };
                            if n == 0 {
                                break;
                            }
                            let send_res = transport::send_ctrl(
                                &mut ctrl_tx,
                                &ControlMsg::FileChunk { data: chunk[..n].to_vec() },
                            ).await;
                            if send_res.is_err() {
                                break;
                            }
                            sent += n as u64;
                        }
                        let _ = transport::send_ctrl(
                            &mut ctrl_tx,
                            &ControlMsg::FileDone { ok: sent == total, reason: format!("{sent}/{total}") },
                        )
                        .await;
                    }
                    Err(e) => {
                        let _ = transport::send_ctrl(
                            &mut ctrl_tx,
                            &ControlMsg::FileDone { ok: false, reason: format!("打开失败: {e}") },
                        )
                        .await;
                    }
                }
            }
            Ok(ControlMsg::FilePushReq { name, size }) => {
                // 接收上传 → %TEMP%\p2p-remote\<name>
                let dir = std::env::temp_dir().join("p2p-remote");
                recv_file = Some(IncomingFile::new(&dir, &name, size));
            }
            Ok(ControlMsg::FileChunk { data }) => {
                if let Some(file) = &mut recv_file { file.write(&data); }
            }
            Ok(ControlMsg::FileDone { ok, reason }) => {
                if let Some(file) = recv_file.take() {
                    let result = file.finish(ok, reason);
                    let reply = ControlMsg::FileDone {
                        ok: result.is_ok(),
                        reason: result.err().map(|e| format!("{e:#}")).unwrap_or_default(),
                    };
                    if transport::send_ctrl(&mut ctrl_tx, &reply).await.is_err() { break; }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

/// 发现的局域网设备表：device_id → (地址 ip:port, 设备名)
pub type DeviceMap =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, (String, String)>>>;

/// 文件事件入槽
fn push_evt(slot: &std::sync::Mutex<Vec<FileEvent>>, evt: FileEvent) {
    slot.lock().unwrap().push(evt);
}

pub const SERVICE_TYPE: &str = "_p2p-remote._tcp.local.";
pub const LISTEN_PORT: u16 = 47474;
/// UDP 广播发现端口（组播被禁用环境下的替代发现通道）
pub const DISCOVERY_PORT: u16 = 47475;
const DISCOVERY_REQ: &[u8] = b"P2P-DISCOVER\n";

/// 被控端 mDNS 广播（daemon 需保活：返回值交给调用方持有）
pub fn mdns_advertise(device_id: &str, hostname: &str, port: u16) -> Result<mdns_sd::ServiceDaemon> {
    let mdns = mdns_sd::ServiceDaemon::new().context("mDNS daemon 启动失败")?;
    let props: std::collections::HashMap<String, String> = [
        ("name".to_string(), hostname.to_string()),
        ("os".to_string(), "Windows".to_string()),
    ]
    .into();
    let si = mdns_sd::ServiceInfo::new(
        SERVICE_TYPE,
        device_id,
        &format!("{hostname}.local."),
        "",
        port,
        Some(props),
    )?;
    mdns.register(si)?;
    Ok(mdns)
}

/// 控制端 mDNS 浏览（后台线程持续收集，写到共享设备表）
pub fn mdns_browse_forever(map: DeviceMap) -> Result<()> {
    let mdns = mdns_sd::ServiceDaemon::new().context("mDNS daemon 启动失败")?;
    let receiver = mdns.browse(SERVICE_TYPE)?;
    while let Ok(event) = receiver.recv() {
        #[allow(clippy::single_match)]
        match &event {
            mdns_sd::ServiceEvent::SearchStarted(t) => {
                logln!("[mdns] 浏览已启动: {t}\n");
            }
            mdns_sd::ServiceEvent::ServiceFound(t, fullname) => {
                logln!("[mdns] 发现服务宣告: {fullname} ({t})\n");
            }
            _ => {}
        }
        if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
            let id = mdns_sd::instance_name_unescaped(&info.fullname);
            let name = info
                .txt_properties
                .get_property_val_str("name")
                .map(|s| s.to_string())
                .unwrap_or_else(|| id.clone());
            let port = info.port;
            if let Some(ip) = info.addresses.iter().next() {
                let addr = format!("{ip}:{port}");
                logln!("[mdns] 发现设备: {id} ({name}) @ {addr}\n");
                map.lock().unwrap().insert(id, (addr, name));
            }
        }
    }
    Ok(())
}

/// 被控端发现应答：UDP 47475 收到广播 hello → 单播回本机信息
/// （组播 mDNS 被禁用/被代理接管环境下的替代发现通道）
pub async fn discovery_responder(
    device_id: String,
    hostname: String,
    stop: std::sync::Arc<AtomicBool>,
) -> Result<()> {
    use tokio::net::UdpSocket;
    let sock = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)).await?;
    sock.set_broadcast(true)?;
    logln!("[agent] 发现应答就绪 UDP:{DISCOVERY_PORT}\n");
    let mut buf = [0u8; 256];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let (n, peer) = tokio::select! {
            r = sock.recv_from(&mut buf) => r?,
            _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
        };
        if &buf[..n] == DISCOVERY_REQ {
            // QUIC 地址 = 本机面向 peer 的接口地址（connect 后取 local_addr）
            let reply_ip = std::net::UdpSocket::bind(("0.0.0.0", 0))
                .and_then(|s| {
                    s.connect(peer)?;
                    s.local_addr()
                })
                .map(|a| a.ip().to_string())
                .unwrap_or_else(|_| "127.0.0.1".into());
            let reply = format!(
                "P2P-HERE|{device_id}|{hostname}|{reply_ip}:{LISTEN_PORT}\n"
            );
            let _ = sock.send_to(reply.as_bytes(), peer).await;
            logln!("[agent] 应答发现请求 ← {peer}\n");
        }
    }
}

/// 控制端广播发现：向 255.255.255.255:47475 发 hello，收集被控端响应（后台持续）
pub fn discovery_broadcast_forever(map: DeviceMap) -> Result<()> {
    use std::net::UdpSocket;
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(Duration::from_millis(1200)))?;
    logln!("[mdns] 广播发现线程就绪（UDP 广播 → :{DISCOVERY_PORT}）\n");
    loop {
        let _ = sock.send_to(DISCOVERY_REQ, ("255.255.255.255", DISCOVERY_PORT));
        // 收集本轮响应（1.2s 窗口）
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            let mut buf = [0u8; 512];
            match sock.recv_from(&mut buf) {
                Ok((n, peer)) => {
                    let s = String::from_utf8_lossy(&buf[..n]);
                    if let Some(line) = s.lines().next() {
                        if let Some(rest) = line.strip_prefix("P2P-HERE|") {
                            let parts: Vec<&str> = rest.split('|').collect();
                            if parts.len() == 3 {
                                let (id, name, quic_addr) =
                                    (parts[0], parts[1], parts[2]);
                                logln!("[发现] 设备 {id} ({name}) QUIC@{quic_addr} ← {peer}\n");
                                map.lock().unwrap().insert(id.to_string(), (quic_addr.to_string(), name.to_string()));
                            }
                        }
                    }
                }
                Err(_) => break, // 超时 → 结束本轮窗口
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
}

/// 被控端常驻服务：QUIC 监听 + 认证 + 采集编码发送（launcher 启动时拉起）
pub async fn agent_service(
    cfg: std::sync::Arc<std::sync::Mutex<crate::config::Config>>,
    stop: std::sync::Arc<AtomicBool>,
) -> Result<()> {
    let ep = transport::server_endpoint(std::net::SocketAddr::from(([0, 0, 0, 0], LISTEN_PORT)))?;
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "本机".into());
    let device_id = cfg.lock().unwrap().device_id.clone();
    let _daemon = mdns_advertise(&device_id, &hostname, LISTEN_PORT)
        .inspect_err(|e| tracing::warn!("mDNS 注册失败，继续使用 UDP 广播发现: {e:#}")).ok();
    logln!("[agent] 被控服务就绪 0.0.0.0:{LISTEN_PORT}\n");
    // 广播发现应答（组播被禁用环境的替代通道）
    let resp_stop = stop.clone();
    let resp_id = device_id.clone();
    let resp_host = hostname.clone();
    tokio::task::spawn(discovery_responder(resp_id, resp_host, resp_stop));

    while !stop.load(Ordering::Relaxed) {
        let conn = tokio::select! {
            incoming = ep.accept() => match incoming {
                Some(c) => c,
                None => return Ok(()), // endpoint 已关闭
            },
            _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
        };
        let conn = match conn.await {
            Ok(c) => c,
            Err(_) => continue,
        };
        if let Err(e) = serve_peer(crate::wan::Link::Lan(conn), &cfg, None).await {
            tracing::debug!("局域网会话结束: {e:#}");
        }
    }
    Ok(())
}

pub(crate) async fn serve_peer(
    conn: crate::wan::Link,
    cfg: &std::sync::Mutex<crate::Config>,
    invite: Option<&crate::wan::Invitation>,
) -> Result<()> {
    use encode::{MfEncoder, SyncMfEncoder};
    use pipeline::EncoderAny;

    let (mut ctrl_tx, ctrl_rx, auth, matrix) = tokio::time::timeout(Duration::from_secs(8), async {
        let (tx, rx) = conn.accept_bi().await?;
        let mut rx = tokio::io::BufReader::new(rx);
        let body = transport::read_control_body(&mut rx).await?;
        let (auth, matrix) = read_auth_capabilities(&body)?;
        Ok::<_, anyhow::Error>((tx, rx, auth, matrix))
    }).await??;
    let ControlMsg::AuthRequest { id, password } = auth else { anyhow::bail!("缺少认证请求"); };
    let (ok, fps, bitrate) = {
        let c = cfg.lock().unwrap();
        let valid = match invite {
            Some(i) => id == i.code && password == i.password,
            None => id.eq_ignore_ascii_case(&c.device_id) && password == c.assist_password,
        };
        (c.allow_assist && valid, c.preset.fps, c.preset.bitrate_kbps)
    };
    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::AuthResult {
        ok,
        reason: if ok { "ok" } else { "验证码错误或未开启允许远程协助" }.into(),
    }).await?;
    if !ok {
        tokio::io::AsyncWriteExt::shutdown(&mut ctrl_tx).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        return Ok(());
    }
    let mut ctrl_rx = ctrl_rx;
    let ((fps, bitrate), first_message) = if matrix == ColorMatrix::Bt709 {
        requested_quality(&mut ctrl_rx, (fps, bitrate)).await?
    } else {
        ((fps, bitrate), None)
    };
    let mut video = conn.open_uni().await?;
    let mut capturer = DesktopCapturer::new().context("屏幕采集失败")?;
    let (w, h) = capturer.size();
    let bitrate = encoder_bitrate(fps, bitrate, w, h);
    let mut encoder = match MfEncoder::new(w, h, fps, bitrate) {
        Ok(e) => EncoderAny::Hw(e),
        Err(e) => {
            logln!("[agent] 硬件编码不可用({e:#})，用软件编码\n");
            EncoderAny::Sw(SyncMfEncoder::new(w, h, fps, bitrate).context("软件编码器初始化失败")?)
        }
    };
    transport::send_ctrl(
        &mut ctrl_tx,
        &(ControlMsg::VideoConfig {
            width: w,
            height: h,
            fps,
            bitrate_kbps: bitrate,
            codec: match matrix { ColorMatrix::Bt709 => BT709_CODEC, ColorMatrix::Legacy => "H264" }.into(),
        }, crate::clipboard_sync::CAPABILITY),
    )
    .await?;
    let stream_video = async {
        // 采集编码发送循环（重喂帧保流动）；会话级错误只结束本会话，服务继续
        let mut timer = frame_clock(fps);
        let mut last_nv12: Option<Vec<u8>> = None;
        let mut sent_frames = 0u64;
        'conn: loop {
            timer.tick().await;
            match capturer.grab_now() {
                Ok(Some(frame)) => {
                    anyhow::ensure!((frame.width, frame.height) == (w, h), "桌面分辨率已变化，请重新连接");
                    let nv = pack_nv12(&frame.bgra, w, h, matrix);
                    last_nv12 = Some(nv);
                }
                Ok(None) => {}
                Err(e) => {
                    logln!("[agent] 采集失败，结束会话: {e:#}\n");
                    break 'conn;
                }
            }
            let Some(nv) = &last_nv12 else { continue };
            let nv12: &[u8] = nv;
            let ts_us = capture::now_us();
            let packets = match encoder.encode(nv12, ts_us) {
                Ok(p) => p,
                Err(e) if matches!(encoder, EncoderAny::Hw(_)) => {
                    logln!("[agent] 硬件编码出错，回退软件编码: {e:#}\n");
                    encoder = EncoderAny::Sw(
                        SyncMfEncoder::new(w, h, fps, bitrate).context("软件编码器初始化失败")?,
                    );
                    match encoder.encode(nv12, ts_us) {
                        Ok(p) => p,
                        Err(e) => {
                            logln!("[agent] 编码失败，结束会话: {e:#}\n");
                            break 'conn;
                        }
                    }
                }
                Err(e) => {
                    logln!("[agent] 编码失败，结束会话: {e:#}\n");
                    break 'conn;
                }
            };
            for p in packets {
                let send_res = transport::send_video_frame(
                    &mut video,
                    &VideoFrameHead {
                        capture_ts_us: ts_us,
                        frame_idx: sent_frames,
                        keyframe: p.keyframe,
                    },
                    &p.data,
                )
                .await;
                if send_res.is_err() {
                    logln!("[agent] 连接丢失，结束会话\n");
                    break 'conn;
                }
                if sent_frames == 0 {
                    cfg.lock().unwrap().client_lock.lock_for_assistance(conn.is_loopback());
                }
                sent_frames += 1;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let clipboard = async {
        if let Ok((tx, rx)) = conn.accept_bi().await {
            let _ = crate::clipboard_sync::run(tx, rx, false, || cfg.lock().unwrap().clipboard_sync).await;
        }
        // A peer without clipboard support, or a closed clipboard stream, can still use video.
        std::future::pending::<()>().await
    };
    tokio::select! {
        res = stream_video => res,
        _ = agent_control_handler(ctrl_tx, ctrl_rx, true, first_message) => Ok(()),
        _ = clipboard => Ok(()),
    }
}

/// 控制端连接远程被控设备（解码 + 输入转发线程组）
fn spawn_control(
    addr: String,
    peer_id: String,
    password: String,
    frame_tx: mpsc::SyncSender<Nv12Frame>,
    mut input_rx: Option<tokio::sync::mpsc::Receiver<InputEvent>>,
    mut file_cmd_rx: tokio::sync::mpsc::Receiver<FileCmd>,
    file_evt_slot: std::sync::Arc<std::sync::Mutex<Vec<FileEvent>>>,
    remote_error_tx: mpsc::Sender<RemoteFailure>,
    stop: std::sync::Arc<AtomicBool>,
    frame_notify: std::sync::Arc<dyn Fn() + Send + Sync>,
    preset: proto::QualityPreset,
    connection_info: Arc<std::sync::Mutex<ConnectionInfo>>,
    config: Arc<std::sync::Mutex<crate::Config>>,
    cancelled: tokio::sync::oneshot::Receiver<()>,
    reconnecting: bool,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use decode::MfDecoder;

    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let message = format!("启动会话运行时失败: {e}");
                    logln!("[control] {message}\n");
                    let _ = remote_error_tx.send(RemoteFailure { message, retryable: false });
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let link = std::cell::RefCell::new(None);
            let active_link = &link;
            let session_work = async move {
                let (conn, mut ctrl_tx, mut ctrl_rx, w, h, matrix, fps, kbps, has_clipboard) = tokio::time::timeout(
                    Duration::from_secs(if addr.starts_with("P2P-") && !reconnecting { 45 } else { 12 }),
                    async {
                        let relays = config.lock().unwrap().relay_urls.clone();
                        let conn = std::rc::Rc::new(crate::wan::Link::connect(&addr, &relays).await?);
                        *active_link.borrow_mut() = Some(conn.clone());
                        logln!("[control] QUIC 已连接\n");
                        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
                        send_session_request(
                            &mut ctrl_tx,
                            ControlMsg::AuthRequest { id: peer_id, password }, &preset,
                        )
                        .await?;
                        match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx)
                            .await
                            .context("接收认证结果失败")?
                        {
                            ControlMsg::AuthResult { ok: true, .. } => {}
                            ControlMsg::AuthResult { reason, .. } => {
                                return Err(SessionRejected(format!("认证失败：{reason}")).into());
                            }
                            _ => return Err(SessionRejected("认证流程错误".into()).into()),
                        }
                        logln!("[control] 认证通过\n");
                        let body = transport::read_control_body(&mut ctrl_rx).await.context("接收视频配置失败")?;
                        let (message, suffix) = postcard::take_from_bytes::<ControlMsg>(&body)?;
                        let (w, h, matrix, fps, kbps) = match message {
                            ControlMsg::VideoConfig { width, height, codec, fps, bitrate_kbps } => (width, height, stream_matrix(&codec), fps, bitrate_kbps),
                            _ => return Err(SessionRejected("未收到有效的视频配置".into()).into()),
                        };
                        logln!("[control] 视频配置 {w}x{h}\n");
                        Ok::<_, anyhow::Error>((conn, ctrl_tx, ctrl_rx, w, h, matrix, fps, kbps, suffix == crate::clipboard_sync::CAPABILITY))
                    },
                )
                .await
                .context("等待连接、认证或视频配置超时")??;
                let (path, rtt) = conn.path_info();
                *connection_info.lock().unwrap() = ConnectionInfo {
                    target: Some((fps, kbps)), resolution: Some((w,h)), path, rtt, received_mbps: None,
                };
                let received_bytes = std::rc::Rc::new(std::cell::Cell::new(0u64));
                let meter_bytes = received_bytes.clone();
                let meter_conn = conn.clone();
                tokio::task::spawn_local(async move {
                    let mut last = Instant::now();
                    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(1), Duration::from_secs(1));
                    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        timer.tick().await;
                        let now = Instant::now();
                        let mbps = meter_bytes.replace(0) as f64 * 8.0 / (now.duration_since(last).as_secs_f64() * 1_000_000.0);
                        let (path,rtt) = meter_conn.path_info();
                        let mut info = connection_info.lock().unwrap();
                        info.path = path;
                        info.rtt = rtt;
                        info.received_mbps = Some(mbps);
                        last = now;
                    }
                });
                if has_clipboard && input_rx.is_some() {
                    let clipboard_conn = conn.clone();
                    let session_stop = stop.clone();
                    tokio::task::spawn_local(async move {
                        if let Ok((tx, rx)) = clipboard_conn.open_bi().await {
                            let _ = crate::clipboard_sync::run(tx, rx, true, || {
                                !session_stop.load(Ordering::Relaxed) && config.lock().unwrap().clipboard_sync
                            }).await;
                        }
                    });
                }
                // 解码循环
                let stop_video = stop.clone();
                let mut video_task = tokio::task::spawn_local(async move {
                    let mut video = tokio::time::timeout(Duration::from_secs(10), conn.accept_uni())
                        .await
                        .context("等待视频流超时")?
                        .context("接受视频流失败")?;
                    let mut decoder = MfDecoder::with_fps(w, h, fps)
                        .map_err(|error| SessionRejected(format!("解码器初始化失败：{error:#}")))?;
                    let mut first_frame = true;
                    let mut last_decoded = Instant::now();
                    while !stop_video.load(Ordering::Relaxed) {
                        let (head, data) = tokio::time::timeout(Duration::from_secs(12), transport::recv_video_frame(&mut video))
                            .await.context("视频连续 12 秒没有数据")??;
                        received_bytes.set(received_bytes.get().saturating_add(data.len() as u64));
                        match decoder.decode(&data, head.capture_ts_us * 10) {
                            Ok(frames) => {
                                for mut f in frames {
                                    last_decoded = Instant::now();
                                    f.matrix = matrix;
                                    if first_frame {
                                        first_frame = false;
                                        logln!("[control] 首帧解码成功\n");
                                    }
                                    if frame_tx.try_send(f).is_ok() { frame_notify(); }
                                }
                            }
                            Err(e) => tracing::warn!("解码出错: {e}"),
                        }
                        anyhow::ensure!(last_decoded.elapsed() < Duration::from_secs(12), "视频连续 12 秒无法解码");
                    }
                    Ok::<_, anyhow::Error>(())
                });

                // 会话 actor：输入转发 + 文件命令 + 被控端响应
                // 保持逐帧读取连续，避免输入事件中断只读到一半的控制消息。
                let (reply_tx, mut replies) = tokio::sync::mpsc::channel(1);
                tokio::task::spawn_local(async move {
                    loop {
                        let reply = transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await;
                        let closed = reply.is_err();
                        if reply_tx.send(reply).await.is_err() || closed { break; }
                    }
                });
                // 下载接收状态（本地保存目录 %USERPROFILE%\Downloads\p2p-remote\）
                let mut download: Option<IncomingFile> = None;
                let mut active_file: Option<FileCmd> = None;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    tokio::select! {
                        // 被控端响应（FileListResp / FilePushReq(拉取头) / FileChunk / FileDone）
                        msg = replies.recv() => {
                            match msg.context("控制流已关闭")?? {
                                ControlMsg::FileListResp { ok, reason, entries } => {
                                    active_file = None;
                                    push_evt(&file_evt_slot, FileEvent::ListDone { ok, reason, entries });
                                }
                                ControlMsg::FilePushReq { name, size } if matches!(active_file, Some(FileCmd::Pull { .. })) => {
                                    let dir = dirs::download_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default()).join("p2p-remote");
                                    download = Some(IncomingFile::new(&dir, &name, size));
                                }
                                ControlMsg::FileChunk { data } => {
                                    if let Some(file) = &mut download {
                                        if file.write(&data) {
                                            push_evt(&file_evt_slot, FileEvent::Progress { name: file.name.clone(), bytes: file.received, total: file.size });
                                        }
                                    }
                                }
                                ControlMsg::FileDone { ok, reason } => {
                                    let event = match active_file.take() {
                                        Some(FileCmd::Push { remote_name, .. }) => FileEvent::Done { ok, reason, path: remote_name },
                                        Some(FileCmd::Pull { remote_path }) => {
                                            let result = match download.take() {
                                                Some(file) => file.finish(ok, reason),
                                                None => Err(anyhow::anyhow!("未收到文件：{reason}")),
                                            };
                                            match result {
                                                Ok(path) => FileEvent::Done { ok: true, reason: String::new(), path: path.to_string_lossy().into_owned() },
                                                Err(e) => FileEvent::Done { ok: false, reason: format!("{e:#}"), path: remote_path },
                                            }
                                        }
                                        _ => continue,
                                    };
                                    push_evt(&file_evt_slot, event);
                                }
                                _ => {}
                            }
                        }
                        // 文件命令（UI → 远程）
                        cmd = file_cmd_rx.recv(), if active_file.is_none() => {
                            active_file = cmd.clone();
                            match cmd {
                                Some(FileCmd::List { path }) => {
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileListReq { path }).await?;
                                }
                                Some(FileCmd::Pull { remote_path }) => {
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FilePullReq { path: remote_path }).await?;
                                }
                                Some(FileCmd::Push { local_path, remote_name }) => {
                                    // 上传：FilePushReq 头 + 分块 + FileDone
                                    let opened = std::fs::File::open(&local_path).and_then(|file| Ok((file.metadata()?.len(), file)));
                                    let (total, mut f) = match opened {
                                        Ok(value) => value,
                                        Err(e) => {
                                            active_file = None;
                                            push_evt(&file_evt_slot, FileEvent::Done { ok: false, reason: e.to_string(), path: local_path });
                                            continue;
                                        }
                                    };
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FilePushReq { name: remote_name.clone(), size: total }).await?;
                                    let mut sent = 0u64;
                                    let mut chunk = vec![0u8; 64 * 1024];
                                    use std::io::Read as _;
                                    let result = loop {
                                        let n = match f.read(&mut chunk) {
                                            Ok(0) if sent == total => break Ok(()),
                                            Ok(0) => break Err("读取时文件大小改变".to_owned()),
                                            Ok(n) if n as u64 <= total - sent => n,
                                            Ok(_) => break Err("读取时文件大小改变".to_owned()),
                                            Err(e) => break Err(e.to_string()),
                                        };
                                        transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileChunk { data: chunk[..n].to_vec() }).await?;
                                        sent += n as u64;
                                        push_evt(&file_evt_slot, FileEvent::Progress { name: remote_name.clone(), bytes: sent, total });
                                    };
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileDone {
                                        ok: result.is_ok(), reason: result.err().unwrap_or_default()
                                    }).await?;
                                }
                                None => return Ok(()), // Session 已释放
                            }
                        }
                        // 输入事件（会话窗口 → 远程）
                        ev = async {
                            match &mut input_rx {
                                Some(rx) => rx.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match ev {
                                Some(ev) => transport::send_ctrl(&mut ctrl_tx, &ControlMsg::Input(ev)).await?,
                                None => return Ok(()), // 会话窗口已关闭
                            }
                        }
                        result = &mut video_task => {
                            return result.context("视频任务异常退出")?;
                        }
                    }
                }
            };
            let local_result = local.block_on(&rt, async {
                let result = tokio::select! {
                    biased;
                    _ = cancelled => Ok(()),
                    result = session_work => result,
                };
                let closing_link = link.borrow_mut().take();
                if let Some(conn) = closing_link {
                    conn.close();
                    // The QUIC driver on this runtime needs time to put the
                    // close packet on the wire before the runtime is dropped.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                result
            });
            if let Err(e) = local_result {
                let message = format!("{e:#}");
                logln!("[control] 会话结束: {message}\n");
                let retryable = e.downcast_ref::<SessionRejected>().is_none();
                let _ = remote_error_tx.send(RemoteFailure { message, retryable });
            }
        })
}
