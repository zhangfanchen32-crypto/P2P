//! Phase 0 延迟验证 rig（独立进程）：本机回环 采集 → MF 硬编 → QUIC → 解码 → wgpu 渲染
//!
//! 会话逻辑（pipeline + Renderer）复用 client::session；此二进制用于独立验证管线延迟。
//! 用法：`rig [--fps N] [--bitrate KBPS] [--inject]`
//! - 画质档位默认读配置文件（与 launcher 设置页同源），命令行可覆盖
//! - 视频走完整 QUIC 回环（协议与真机一致）
//! - 窗口标题实时显示端到端延迟（capture_ts → render_ts，含解码重排）
//! - 鼠标事件走控制流协议，`--inject` 时真实注入本机（回环下有光标回环，慎用）

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::Result;
use capture::now_us;
use client::session::{pipeline, Renderer, BIND_ADDR};
use proto::InputEvent;
use tao::dpi::LogicalSize;
use tao::event::{ElementState, Event, MouseButton, MouseScrollDelta, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;

struct Tick;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    // rustls 同时启用 ring/aws-lc-rs（特性合并）时必须手动指定
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = client::load_config()?;
    let mut fps = cfg.preset.fps;
    let mut bitrate = cfg.preset.bitrate_kbps;
    let mut inject = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--fps" => fps = args.next().and_then(|v| v.parse().ok()).unwrap_or(fps),
            "--bitrate" => bitrate = args.next().and_then(|v| v.parse().ok()).unwrap_or(bitrate),
            "--inject" => inject = true,
            _ => {}
        }
    }
    println!("Phase 0 rig: {fps}fps / {bitrate}kbps / 输入注入={inject}，QUIC 回环 {BIND_ADDR}");

    let (frame_tx, frame_rx) = mpsc::sync_channel(2);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(64);

    let el: tao::event_loop::EventLoop<Tick> = EventLoopBuilder::<Tick>::with_user_event().build();
    let proxy = el.create_proxy();
    // 帧驱动渲染：解码产出帧时立即唤醒事件循环
    let notify: std::sync::Arc<dyn Fn() + Send + Sync> = {
        let p = proxy.clone();
        Arc::new(move || {
            let _ = p.send_event(Tick);
        })
    };

    // 管线线程（独立进程运行到底，无 stop 需求）
    let _handles = pipeline::spawn(
        fps,
        bitrate,
        inject,
        frame_tx,
        input_rx,
        std::sync::Arc::new(AtomicBool::new(false)),
        notify,
    );

    // 兜底节拍（桌面静止重喂帧时也有重绘）
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis((1000 / fps.max(1)) as u64));
        if proxy.send_event(Tick).is_err() {
            break;
        }
    });

    let window = WindowBuilder::new()
        .with_title("p2p rig — 回环延迟测量")
        .with_inner_size(LogicalSize::new(1280.0, 720.0))
        .build(&el)?;

    // wgpu 必须主线程初始化
    let mut renderer = Renderer::new(&window)?;

    let mut latencies: VecDeque<f64> = VecDeque::new();
    let mut frames_rendered = 0u64;
    let mut stats_ts = Instant::now();

    el.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(_) => window.request_redraw(),
            Event::RedrawRequested(id) if id == window.id() => {
                let mut latest: Option<client::session::Nv12Frame> = None;
                while let Ok(f) = frame_rx.try_recv() {
                    latest = Some(f);
                }
                if let Some(f) = &latest {
                    renderer.update_frame(f);
                }
                if let Err(e) = renderer.draw() {
                    tracing::warn!("绘制失败: {e}");
                }
                frames_rendered += 1;

                if let Some(f) = latest {
                    let lat_us = now_us().saturating_sub(f.ts_100ns / 10);
                    latencies.push_back(lat_us as f64 / 1000.0);
                    while latencies.len() > 120 {
                        latencies.pop_front();
                    }
                }
                if stats_ts.elapsed() >= Duration::from_secs(1) {
                    stats_ts = Instant::now();
                    let (avg, mn, mx) = stats(&latencies);
                    window.set_title(&format!(
                        "p2p rig | 渲染 {frames_rendered} 帧 | E2E 延迟 avg {avg:.1}ms / min {mn:.1} / max {mx:.1}"
                    ));
                }
            }
            Event::WindowEvent { window_id, event, .. } if window_id == window.id() => {
                match event {
                    WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
                    WindowEvent::Resized(size) => renderer.resize(size.width, size.height),
                    WindowEvent::CursorMoved { position, .. } => {
                        let isz = window.inner_size();
                        let x = ((position.x / isz.width.max(1) as f64) * 65535.0) as u16;
                        let y = ((position.y / isz.height.max(1) as f64) * 65535.0) as u16;
                        let _ = input_tx.try_send(InputEvent::MouseMove { x, y });
                    }
                    WindowEvent::MouseInput { state, button, .. } => {
                        let pressed = state == ElementState::Pressed;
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
                        let _ = input_tx.try_send(ev);
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let y = match delta {
                            MouseScrollDelta::LineDelta(_, y) => y * 120.0,
                            MouseScrollDelta::PixelDelta(p) => p.y as f32,
                            _ => 0.0,
                        };
                        let _ = input_tx.try_send(InputEvent::MouseWheel { delta: y });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    })
}

fn stats(q: &VecDeque<f64>) -> (f64, f64, f64) {
    if q.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let avg = q.iter().sum::<f64>() / q.len() as f64;
    let mn = q.iter().cloned().fold(f64::MAX, f64::min);
    let mx = q.iter().cloned().fold(0.0, f64::max);
    (avg, mn, mx)
}
