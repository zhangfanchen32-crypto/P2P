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
use decode::{bgra_to_nv12, MfDecoder};
use encode::MfEncoder;
use proto::{ControlMsg, InputEvent, VideoFrameHead};
use tao::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use tao::window::Window;

pub const BIND_ADDR: &str = "127.0.0.1:47474";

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
                codec: "H264".into(),
            },
        )
        .await?;

        // 输入接收 + 文件请求应答（网络 → 注入/文件）
        tokio::task::spawn(super::agent_control_handler(ctrl_tx, ctrl_rx, inject));

        let interval = Duration::from_millis((1000 / fps.max(1)) as u64);
        let mut next_tick = Instant::now() + interval;
        let mut sent_frames = 0u64;
        let mut last_nv12: Option<Vec<u8>> = None; // 桌面静止时重喂上一帧
        loop {
            if stop.load(Ordering::Relaxed) {
                tracing::info!("[agent] 停止");
                return Ok(());
            }
            let now = Instant::now();
            if next_tick > now {
                tokio::time::sleep(next_tick - now).await;
            }
            next_tick += interval;

            // 桌面无更新时重喂上一帧：保持编码管道流动、对端画面持续刷新
            if let Some(frame) = capturer.grab_now().context("grab_now 采集失败")? {
                let nv = bgra_to_nv12(&frame.bgra, frame.width, frame.height);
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
    ) -> Result<()> {
        let _ = &frame_tx;
        let mut video = conn.accept_uni().await.context("接受视频流失败")?;
        let mut decoder = MfDecoder::new(width, height).context("解码器初始化失败")?;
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
                    for f in frames {
                        frames_out += 1;
                        // 有界通道 + 丢帧：渲染端（或最小化的窗口）跟不上时丢最旧帧保延迟
                        let _ = frame_tx.try_send(f);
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
        let (cfg_w, cfg_h) = match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
            ControlMsg::VideoConfig {
                width, height, fps, ..
            } => {
                logln!("[server] 视频配置 {width}x{height}@{fps}\n");
                (width, height)
            }
            _ => (0, 0),
        };

                let stop_video = stop.clone();
                let video_task = tokio::task::spawn_local(async move {
                    if let Err(e) = video_loop(conn, frame_tx, stop_video, cfg_w, cfg_h).await {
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

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    let low = rgb / 12.92;
    let high = pow((rgb + vec3(0.055)) / 1.055, vec3(2.4));
    return select(high, low, rgb <= vec3(0.04045));
}

@fragment
fn fs(in: VSOut) -> @location(0) vec4<f32> {
    // Invert decode::bgra_to_nv12, which packs desktop sRGB with fixed coefficients.
    let y = (textureSample(texY, lumaSampler, in.uv).r - 16.0 / 255.0) * 256.0;
    let uv = (textureSample(texUV, chromaSampler, in.uv).rg - vec2(128.0 / 255.0)) * 256.0;
    let blueDelta = uv.x / 44.0;
    let greenDelta = (uv.y + 85.0 * blueDelta) / 52.0;
    let red = (y - 157.0 * greenDelta - 26.0 * blueDelta) / 230.0;
    let rgb = clamp(vec3(red, red + greenDelta, red + blueDelta), vec3(0.0), vec3(1.0));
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
                present_mode: wgpu::PresentMode::Immediate,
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
            let fragment_constants = std::collections::HashMap::from([
                ("surfaceSrgb".into(), u8::from(format.is_srgb()) as f64),
            ]);
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
            });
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

    pub fn draw(&self) -> Result<()> {
        let Some(bind) = self.bind.as_ref() else {
            return Ok(()); // 还没有首帧
        };
        let tex = self
            .surface
            .get_current_texture()
            .context("获取表面帧失败")?;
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
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
        tex.present();
        Ok(())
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
    file_cmd_tx: Option<tokio::sync::mpsc::Sender<FileCmd>>,
    /// 文件事件槽（UI 经 /api?cmd=file_events 轮询拉取）
    file_evt_slot: Option<std::sync::Arc<std::sync::Mutex<Vec<FileEvent>>>>,
    remote_error_rx: Option<mpsc::Receiver<String>>,
    notify: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    stop: Option<std::sync::Arc<AtomicBool>>,
    title_prefix: &'static str,
    latencies: VecDeque<f64>,
    rendered_frames: u64,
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
            file_cmd_tx: None,
            file_evt_slot: None,
            remote_error_rx: None,
            notify: None,
            stop: None,
            title_prefix: REMOTE_TITLE,
            latencies: VecDeque::new(),
            rendered_frames: 0,
            stats_ts: Instant::now(),
        })
    }

    pub fn window_id(&self) -> tao::window::WindowId {
        self.window.id()
    }

    pub fn is_running(&self) -> bool {
        self.stop.is_some()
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
        self.stop = Some(stop);
        self.show(true);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.input_tx = None;
        self.file_cmd_tx = None;
        self.file_evt_slot = None;
        self.remote_error_rx = None;
        self.window.set_visible(false);
        self.window.set_content_protection(false);
    }

    /// 连接远程被控设备（Phase 1 跨机模式）：解码远程视频流 + 输入转发 + 文件通道
    pub fn start_remote(
        &mut self,
        addr: String,
        peer_id: String,
        password: String,
        local_preview: bool,
    ) -> Result<()> {
        if self.is_running() {
            anyhow::bail!("会话已在进行中");
        }
        let (frame_tx, frame_rx) = mpsc::sync_channel(2);
        // 本机预览和被控端共用一个系统光标，回送输入会把光标移到屏幕坐标。
        let (input_tx, input_rx) = if local_preview {
            (None, None)
        } else {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            (Some(tx), Some(rx))
        };
        let (file_cmd_tx, file_cmd_rx) = tokio::sync::mpsc::channel(16);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let file_evt_slot = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (remote_error_tx, remote_error_rx) = mpsc::channel();
        let notify = self.notify.clone().unwrap_or_else(|| Arc::new(|| {}));
        spawn_control(
            addr,
            peer_id,
            password,
            frame_tx,
            input_rx,
            file_cmd_rx,
            file_evt_slot.clone(),
            remote_error_tx,
            stop.clone(),
            notify,
        )?;
        self.frame_rx = frame_rx;
        self.input_tx = input_tx;
        self.file_cmd_tx = Some(file_cmd_tx);
        self.file_evt_slot = Some(file_evt_slot);
        self.remote_error_rx = Some(remote_error_rx);
        self.stop = Some(stop);
        self.show(local_preview);
        Ok(())
    }

    fn show(&mut self, local_preview: bool) {
        self.title_prefix = if local_preview { PREVIEW_TITLE } else { REMOTE_TITLE };
        self.rendered_frames = 0;
        self.latencies.clear();
        self.stats_ts = Instant::now();
        self.window.set_title(&format!("{} | 0.0 FPS", self.title_prefix));
        // 本机预览与采集共用桌面，窗口显示前将自己从采集画面排除。
        self.window.set_content_protection(local_preview);
        self.window.set_visible(true);
        self.window.set_focus();
        self.window.request_redraw();
    }

    /// 发送文件命令（UI IPC 调用）
    pub fn send_file_cmd(&self, cmd: FileCmd) -> bool {
        self.file_cmd_tx
            .as_ref()
            .map(|tx| tx.try_send(cmd).is_ok())
            .unwrap_or(false)
    }

    pub fn take_remote_error(&mut self) -> Option<String> {
        let message = match self.remote_error_rx.as_ref()?.try_recv() {
            Ok(message) => message,
            Err(mpsc::TryRecvError::Disconnected) => "远程会话已结束".into(),
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        self.stop();
        Some(message)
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
    pub fn tick(&mut self) {
        if !self.is_running() {
            return;
        }
        let mut latest: Option<Nv12Frame> = None;
        while let Ok(f) = self.frame_rx.try_recv() {
            latest = Some(f);
        }
        if let Some(f) = &latest {
            self.renderer.update_frame(f);
        }
        if let Err(e) = self.renderer.draw() {
            tracing::warn!("绘制失败: {e}");
            return;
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
        self.stats_ts = now;
        let rendered_frames = std::mem::take(&mut self.rendered_frames);
        let fps = rendered_frames as f64 / elapsed.as_secs_f64();
        let mut title = format!("{} | {fps:.1} FPS", self.title_prefix);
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

    /// 会话窗口的输入捕获与尺寸处理
    pub fn handle_window_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::Resized(size) => self.renderer.resize(size.width, size.height),
            WindowEvent::CursorMoved { position, .. } => {
                let isz = self.window.inner_size();
                let x = ((position.x / isz.width.max(1) as f64) * 65535.0) as u16;
                let y = ((position.y / isz.height.max(1) as f64) * 65535.0) as u16;
                if let Some(tx) = &self.input_tx {
                    let _ = tx.try_send(InputEvent::MouseMove { x, y });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = *state == ElementState::Pressed;
                let btn = match button {
                    MouseButton::Left => 0u8,
                    MouseButton::Right => 1,
                    _ => 2,
                };
                let ev = if pressed {
                    InputEvent::MouseButtonDown { button: btn }
                } else {
                    InputEvent::MouseButtonUp { button: btn }
                };
                if let Some(tx) = &self.input_tx {
                    let _ = tx.try_send(ev);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let y = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * 120.0,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32,
                    _ => 0.0,
                };
                if let Some(tx) = &self.input_tx {
                    let _ = tx.try_send(InputEvent::MouseWheel { delta: y });
                }
            }
            _ => {}
        }
    }
}

// ==================== 文件传输（控制流承载） ====================

/// UI → 会话的文件操作命令
#[derive(Debug)]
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
    mut ctrl_tx: quinn::SendStream,
    mut ctrl_rx: quinn::RecvStream,
    inject: bool,
) {
    let mut recv_file: Option<(std::fs::File, u64, u64)> = None;
    loop {
        match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await {
            Ok(ControlMsg::Input(ev)) => {
                if inject {
                    if let Err(e) = agent::input::inject(&ev) {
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
                let _ = std::fs::create_dir_all(&dir);
                match std::fs::File::create(dir.join(sanitize_name(&name))) {
                    Ok(f) => recv_file = Some((f, 0, size)),
                    Err(e) => {
                        let _ = transport::send_ctrl(
                            &mut ctrl_tx,
                            &ControlMsg::FileDone { ok: false, reason: format!("创建文件失败: {e}") },
                        )
                        .await;
                    }
                }
            }
            Ok(ControlMsg::FileChunk { data }) => {
                if let Some((f, rec, _)) = &mut recv_file {
                    use std::io::Write as _;
                    let _ = f.write_all(&data);
                    *rec += data.len() as u64;
                }
            }
            Ok(ControlMsg::FileDone { .. }) => {
                if let Some((f, rec, total)) = recv_file.take() {
                    drop(f);
                    logln!("[agent] 文件接收完成: {rec}/{total}\n");
                    let _ = transport::send_ctrl(
                        &mut ctrl_tx,
                        &ControlMsg::FileDone { ok: rec >= total, reason: format!("{rec}/{total}") },
                    )
                    .await;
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
    use encode::{MfEncoder, SyncMfEncoder};
    use pipeline::EncoderAny;

    let ep = transport::server_endpoint(std::net::SocketAddr::from(([0, 0, 0, 0], LISTEN_PORT)))?;
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "本机".into());
    let device_id = cfg.lock().unwrap().device_id.clone();
    let _daemon = mdns_advertise(&device_id, &hostname, LISTEN_PORT)?;
    logln!("[agent] 被控服务就绪 0.0.0.0:{LISTEN_PORT}，mDNS 已广播（id={device_id}）\n");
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
        // 认证
        let (mut ctrl_tx, mut ctrl_rx) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let (auth_ok, fps, bitrate) = match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await {
            Ok(ControlMsg::AuthRequest { id, password: pw }) => {
                let (ok, fps, bitrate) = {
                    let c = cfg.lock().unwrap();
                    (
                        c.allow_assist && pw == c.assist_password && id.eq_ignore_ascii_case(&device_id),
                        c.preset.fps,
                        c.preset.bitrate_kbps,
                    )
                };
                transport::send_ctrl(
                    &mut ctrl_tx,
                    &ControlMsg::AuthResult {
                        ok,
                        reason: if ok {
                            "ok".into()
                        } else {
                            "验证码错误或未开启允许远程协助".into()
                        },
                    },
                )
                .await?;
                (ok, fps, bitrate)
            }
            _ => continue,
        };
        if !auth_ok {
            continue;
        }
        logln!("[agent] 远程会话建立（认证通过）\n");
        // 视频流
        let mut video = match conn.open_uni().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let mut capturer = match DesktopCapturer::new() {
            Ok(c) => c,
            Err(e) => {
                logln!("[agent] 采集失败: {e:#}\n");
                continue;
            }
        };
        let (w, h) = capturer.size();
        let mut encoder = match MfEncoder::new(w, h, fps, bitrate) {
            Ok(e) => EncoderAny::Hw(e),
            Err(e) => {
                logln!("[agent] 硬件编码不可用({e:#})，用软件编码\n");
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
                codec: "H264".into(),
            },
        )
        .await?;
        // 远程输入注入 + 文件请求应答
        tokio::task::spawn(agent_control_handler(ctrl_tx, ctrl_rx, true));
        // 采集编码发送循环（重喂帧保流动）；会话级错误只结束本会话，服务继续
        let interval = Duration::from_millis((1000 / fps.max(1)) as u64);
        let mut next_tick = Instant::now() + interval;
        let mut last_nv12: Option<Vec<u8>> = None;
        let mut sent_frames = 0u64;
        'conn: loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let now = Instant::now();
            if next_tick > now {
                tokio::time::sleep(next_tick - now).await;
            }
            next_tick += interval;
            match capturer.grab_now() {
                Ok(Some(frame)) => {
                    let nv = bgra_to_nv12(&frame.bgra, frame.width, frame.height);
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
                sent_frames += 1;
            }
        }
    }
    Ok(())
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
    remote_error_tx: mpsc::Sender<String>,
    stop: std::sync::Arc<AtomicBool>,
    frame_notify: std::sync::Arc<dyn Fn() + Send + Sync>,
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
                    let _ = remote_error_tx.send(message);
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let local_result = local.block_on(&rt, async move {
                let (conn, mut ctrl_tx, mut ctrl_rx, w, h) = tokio::time::timeout(
                    Duration::from_secs(10),
                    async {
                        let conn = transport::connect(addr.parse()?).await?;
                        logln!("[control] QUIC 已连接\n");
                        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
                        transport::send_ctrl(
                            &mut ctrl_tx,
                            &ControlMsg::AuthRequest { id: peer_id, password },
                        )
                        .await?;
                        match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx)
                            .await
                            .context("接收认证结果失败")?
                        {
                            ControlMsg::AuthResult { ok: true, .. } => {}
                            ControlMsg::AuthResult { reason, .. } => {
                                anyhow::bail!("认证失败: {reason}");
                            }
                            _ => anyhow::bail!("认证流程错误"),
                        }
                        logln!("[control] 认证通过\n");
                        let (w, h) = match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx)
                            .await
                            .context("接收视频配置失败")?
                        {
                            ControlMsg::VideoConfig { width, height, .. } => (width, height),
                            _ => anyhow::bail!("未收到视频配置"),
                        };
                        logln!("[control] 视频配置 {w}x{h}\n");
                        Ok::<_, anyhow::Error>((conn, ctrl_tx, ctrl_rx, w, h))
                    },
                )
                .await
                .context("等待连接、认证或视频配置超时")??;
                // 解码循环
                let stop_video = stop.clone();
                let mut video_task = tokio::task::spawn_local(async move {
                    let mut video = tokio::time::timeout(Duration::from_secs(10), conn.accept_uni())
                        .await
                        .context("等待视频流超时")?
                        .context("接受视频流失败")?;
                    let mut decoder = MfDecoder::new(w, h).context("解码器初始化失败")?;
                    let mut first_frame = true;
                    while !stop_video.load(Ordering::Relaxed) {
                        let (head, data) = transport::recv_video_frame(&mut video).await?;
                        match decoder.decode(&data, head.capture_ts_us * 10) {
                            Ok(frames) => {
                                for f in frames {
                                    if first_frame {
                                        first_frame = false;
                                        logln!("[control] 首帧解码成功\n");
                                    }
                                    let _ = frame_tx.try_send(f);
                                    frame_notify();
                                }
                            }
                            Err(e) => tracing::warn!("解码出错: {e}"),
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                });

                // 会话 actor：输入转发 + 文件命令 + 被控端响应
                // 下载接收状态（本地保存目录 %USERPROFILE%\Downloads\p2p-remote\）
                let mut dl: Option<(std::fs::File, String, u64, u64)> = None;
                // 进行中的文件操作（决定 agent → 控制端响应的含义）
                let mut op_pull: bool = false;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    tokio::select! {
                        // 被控端响应（FileListResp / FilePushReq(拉取头) / FileChunk / FileDone）
                        msg = transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx) => {
                            match msg? {
                                ControlMsg::FileListResp { ok, reason, entries } => {
                                    push_evt(&file_evt_slot, FileEvent::ListDone { ok, reason, entries });
                                }
                                ControlMsg::FilePushReq { name, size } => {
                                    // 拉取头部：打开本地保存文件
                                    let dir = dirs::download_dir()
                                        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default())
                                        .join("p2p-remote");
                                    let _ = std::fs::create_dir_all(&dir);
                                    let path = dir.join(sanitize_name(&name));
                                    match std::fs::File::create(&path) {
                                        Ok(f) => dl = Some((f, name, 0, size)),
                                        Err(e) => {
                                            op_pull = false;
                                            push_evt(&file_evt_slot, FileEvent::Done { ok: false, reason: format!("创建文件失败: {e}"), path: path.to_string_lossy().to_string() });
                                        }
                                    }
                                }
                                ControlMsg::FileChunk { data } => {
                                    if let Some((f, name, rec, total)) = &mut dl {
                                        use std::io::Write as _;
                                        let _ = f.write_all(&data);
                                        *rec += data.len() as u64;
                                        push_evt(&file_evt_slot, FileEvent::Progress { name: name.clone(), bytes: *rec, total: *total });
                                    }
                                }
                                ControlMsg::FileDone { ok, reason } => {
                                    if let Some((f, name, rec, total)) = dl.take() {
                                        drop(f);
                                        push_evt(&file_evt_slot, FileEvent::Done { ok, reason, path: name });
                                    }
                                    op_pull = false;
                                    let _ = ok;
                                    let _ = reason;
                                }
                                _ => {}
                            }
                        }
                        // 文件命令（UI → 远程）
                        cmd = file_cmd_rx.recv() => {
                            match cmd {
                                Some(FileCmd::List { path }) => {
                                    op_pull = false;
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileListReq { path }).await?;
                                }
                                Some(FileCmd::Pull { remote_path }) => {
                                    op_pull = true;
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FilePullReq { path: remote_path }).await?;
                                }
                                Some(FileCmd::Push { local_path, remote_name }) => {
                                    // 上传：FilePushReq 头 + 分块 + FileDone
                                    let mut f = std::fs::File::open(&local_path).context("打开本地文件失败")?;
                                    let total = f.metadata().map(|m| m.len()).unwrap_or(0);
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FilePushReq { name: remote_name.clone(), size: total }).await?;
                                    let mut sent = 0u64;
                                    let mut chunk = vec![0u8; 64 * 1024];
                                    use std::io::Read as _;
                                    loop {
                                        let n = f.read(&mut chunk)?;
                                        if n == 0 { break; }
                                        transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileChunk { data: chunk[..n].to_vec() }).await?;
                                        sent += n as u64;
                                        push_evt(&file_evt_slot, FileEvent::Progress { name: remote_name.clone(), bytes: sent, total });
                                    }
                                    transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileDone { ok: sent == total, reason: format!("{sent}/{total}") }).await?;
                                    push_evt(&file_evt_slot, FileEvent::Done { ok: sent == total, reason: format!("{sent}/{total}"), path: remote_name });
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
            });
            if let Err(e) = local_result {
                let message = format!("{e:#}");
                logln!("[control] 会话结束: {message}\n");
                let _ = remote_error_tx.send(message);
            }
        })
}
