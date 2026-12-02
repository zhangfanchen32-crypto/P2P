#![cfg_attr(windows, windows_subsystem = "windows")]

//! 控制端主窗口：tao + WebView2（与 UU远程 同架构：原生壳 + 网页 UI）
//!
//! UI 资源嵌入二进制，经自定义协议加载；UI ↔ 后端通信走 **fetch /api 请求-响应**
//! （WebView2 对 WebResourceRequested 拦截页面上的 postMessage 事件链路不可靠，
//! fetch 走同一条拦截资源通道，可靠）。前端源码见 ui/ 目录。

use anyhow::Result;
use client::session::Session;
use client::{load_config, save_config, Config};
use serde_json::json;

#[path = "launcher/session_center.rs"]
mod session_center;
use session_center::{Action as CenterAction, SessionCenter};
/// 简易 URL 百分号解码（query 值用）
fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let value = b.get(i + 1..i + 3)
                    .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                    .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
                if let Some(v) = value {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            v => {
                out.push(v);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

#[test]
fn query_decoding_preserves_incomplete_escapes_and_unicode() {
    assert_eq!(url_decode("100%"), "100%");
    assert_eq!(url_decode("%A"), "%A");
    assert_eq!(url_decode("%中文"), "%中文");
    assert_eq!(url_decode("%E4%B8%AD+%2B"), "中 +");
}
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};

const INDEX_HTML: &str = include_str!("../../../../ui/index.html");
const STYLE_CSS: &str = include_str!("../../../../ui/style.css");
const APP_JS: &str = include_str!("../../../../ui/app.js");

enum LaEvent {
    Connect {
        addr: String,
        target: String,
        password: String,
        local_preview: bool,
    },
    SessionTick,
    SessionAction(CenterAction),
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    // rustls 同时启用 ring/aws-lc-rs（特性合并）时必须手动指定
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = Arc::new(Mutex::new(load_config()?));
    let wan = client::wan::WanHost::default();

    let el: tao::event_loop::EventLoop<LaEvent> =
        EventLoopBuilder::<LaEvent>::with_user_event().build();
    let proxy = el.create_proxy();

    let exit_flag = Arc::new(AtomicBool::new(false));

    let window = tao::window::WindowBuilder::new()
        .with_title("p2p 远程")
        .with_inner_size(tao::dpi::LogicalSize::new(980.0, 680.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(860.0, 620.0))
        .build(&el)?;

    // 会话窗口（隐藏待命；wgpu 必须主线程初始化）
    let session = client::session::Session::new_hidden(&el)?;
    let session = Arc::new(Mutex::new(session));
    {
        let mut s = session.lock().unwrap();
        s.set_frame_notify({
            let p = proxy.clone();
            Arc::new(move || {
                let _ = p.send_event(LaEvent::SessionTick);
            })
        });
    }
    let session_window_id = session.lock().unwrap().window_id();
    let mut center = SessionCenter::new(session.lock().unwrap().window(), proxy.clone())?;
    let mut center_refresh = Instant::now();

    // 被控端常驻服务：QUIC 监听 + 广播发现应答（本机作为可被远程的设备）
    {
        let svc_cfg = config.clone();
        let wan_service = wan.clone();
        let svc_stop = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build();
            match rt {
                Ok(rt) => {
                    rt.block_on(async {
                        let lan = async {
                            if let Err(e) = client::session::agent_service(svc_cfg.clone(), svc_stop).await {
                                tracing::error!("[agent-service] 退出: {e:#}");
                            }
                        };
                        tokio::join!(lan, wan_service.run(svc_cfg.clone()));
                    });
                }
                Err(e) => tracing::error!("[agent-service] runtime: {e}"),
            }
        });
    }
    // 局域网发现（mDNS + UDP 广播双通道，持续收集到共享设备表）
    let devices: client::session::DeviceMap = Arc::new(Mutex::new(Default::default()));
    {
        let dev_map = devices.clone();
        std::thread::spawn(move || {
            if let Err(e) = client::session::mdns_browse_forever(dev_map.clone()) {
                tracing::error!("[mdns] 浏览退出: {e:#}");
            }
        });
    }
    {
        let dev_map = devices.clone();
        std::thread::spawn(move || {
            if let Err(e) = client::session::discovery_broadcast_forever(dev_map) {
                tracing::error!("[discovery] 退出: {e:#}");
            }
        });
    }

    let api_cfg = config.clone();
    let api_session = session.clone();
    let api_devices = devices.clone();
    let api_exit = exit_flag.clone();
    let api_proxy = proxy.clone();
    let session_error = Arc::new(Mutex::new(None));
    let api_session_error = session_error.clone();
    let webview = wry::WebViewBuilder::new()
        .with_url("p2p://local/index.html")
        .with_custom_protocol("p2p".into(), move |_wid, req| {
            serve_ui(
                &wan,
                &api_cfg,
                &api_session,
                &api_devices,
                &api_exit,
                &api_proxy,
                &api_session_error,
                &req,
            )
        })
        .build(&window)?;

    // 会话重绘节拍（60Hz 唤醒；无会话时仅轻量检查）
    el.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(16));

        if exit_flag.swap(false, Ordering::Relaxed) && !config.lock().unwrap().client_lock.is_locked() {
            *control_flow = ControlFlow::Exit;
        }

        match event {
            Event::UserEvent(LaEvent::Connect { addr, target, password, local_preview }) => {
                if config.lock().unwrap().client_lock.is_locked() { return; }
                let result = session.lock().unwrap().start_remote(addr, target, password, local_preview, config.clone());
                match result {
                    Ok(()) if local_preview => eprintln!("[session] 本机预览窗口已显示（仅查看）"),
                    Ok(()) => eprintln!("[session] 会话窗口已显示"),
                    Err(e) => {
                        let message = format!("连接失败: {e:#}");
                        eprintln!("[session] {message}");
                        *session_error.lock().unwrap() = Some(message);
                    }
                }
            }
            Event::UserEvent(LaEvent::SessionTick) => {
                session.lock().unwrap().tick(false);
            }
            Event::UserEvent(LaEvent::SessionAction(action)) => {
                let mut current = session.lock().unwrap();
                if !current.is_running() { return; }
                match action {
                    CenterAction::Fullscreen => current.toggle_fullscreen(),
                    CenterAction::SendFile => {
                        if current.can_send_files() && !config.lock().unwrap().client_lock.is_locked() {
                            if let Some(sender) = current.file_sender() { choose_file(sender); }
                        }
                    }
                    CenterAction::Disconnect => {
                        current.stop();
                        let _ = webview.evaluate_script("window.dispatchEvent(new CustomEvent('session-closed'))");
                    }
                }
                center_refresh = Instant::now();
            }
            Event::RedrawRequested(id) if id == session_window_id => {
                let mut s = session.lock().unwrap();
                s.tick(true);
            }
            Event::MainEventsCleared => {
                let mut s = session.lock().unwrap();
                s.flush_input();
                if let Some(message) = s.poll_remote(&devices) {
                    *session_error.lock().unwrap() = Some(message);
                } else {
                    s.update_stats();
                }
                if s.is_running() && Instant::now() >= center_refresh {
                    center_refresh = Instant::now() + Duration::from_millis(500);
                    let allowed = s.can_send_files() && !config.lock().unwrap().client_lock.is_locked();
                    let fullscreen = s.window().fullscreen().is_some();
                    let details = s.connection_details();
                    drop(s);
                    if let Err(error) = center.update(fullscreen, allowed, details) {
                        tracing::warn!("刷新会话控制中心失败: {error:#}");
                    }
                }
            }
            Event::WindowEvent { window_id, event, .. } => {
                if window_id == window.id() {
                    if let WindowEvent::CloseRequested = event {
                        if config.lock().unwrap().client_lock.is_locked() {
                            let _ = webview.evaluate_script("window.dispatchEvent(new Event('client-locked'))");
                        } else {
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                } else if window_id == session_window_id {
                    let mut s = session.lock().unwrap();
                    match &event {
                        WindowEvent::CloseRequested => {
                            s.stop();
                            let _ = webview.evaluate_script(
                                "window.dispatchEvent(new CustomEvent('session-closed'))",
                            );
                        }
                        _ => {
                            if s.handle_window_event(&event) {
                                let fullscreen = s.window().fullscreen().is_some();
                                let file_enabled = s.can_send_files() && !config.lock().unwrap().client_lock.is_locked();
                                let details = s.connection_details();
                                drop(s);
                                if let Err(error) = center.update(fullscreen, file_enabled, details) {
                                    tracing::warn!("刷新会话控制中心失败: {error:#}");
                                }
                                if let Some(action) = center.open() {
                                    let _ = proxy.send_event(LaEvent::SessionAction(action));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    })
}

fn choose_file(sender: tokio::sync::mpsc::Sender<client::session::FileCmd>) {
    std::thread::spawn(move || {
        let Some(path) = rfd::FileDialog::new().set_title("选择要发送到远程的文件").pick_file() else { return };
        let remote_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if sender.try_send(client::session::FileCmd::Push {
            local_path: path.to_string_lossy().into_owned(),
            remote_name,
        }).is_err() {
            eprintln!("[file] 会话命令通道未就绪");
        }
    });
}

fn serve_ui(
    wan: &client::wan::WanHost,
    config: &Arc<Mutex<Config>>,
    session: &Arc<Mutex<Session>>,
    devices: &client::session::DeviceMap,
    exit_flag: &Arc<AtomicBool>,
    proxy: &EventLoopProxy<LaEvent>,
    session_error: &Mutex<Option<String>>,
    request: &wry::http::Request<Vec<u8>>,
) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let path = request.uri().path();
    // API 请求：/api?cmd=...&参数...（UI fetch 主动调用，同步应答 JSON）
    if path == "/api" {
        let query = request.uri().query().unwrap_or("");
        let pairs: Vec<(String, String)> = query
            .split('&')
            .filter_map(|p| {
                let mut it = p.splitn(2, '=');
                let k = it.next()?.to_string();
                let v = url_decode(it.next().unwrap_or(""));
                Some((k, v))
            })
            .collect();
        let get = |k: &str| -> Option<String> {
            pairs
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        let cmd = get("cmd").unwrap_or_default();
        if cmd != "file_events" {
            eprintln!("[serve] /api?cmd={cmd}");
        }
        let resp = if matches!(cmd.as_str(), "set_lock_password" | "unlock_client") {
            handle_lock_password(config, &cmd, request)
        } else {
            api_handle(wan, config, session, devices, exit_flag, proxy, session_error, &cmd, &get)
        };
        if matches!(cmd.as_str(), "connect" | "connect_manual") {
            if let Some(message) = resp["message"].as_str() {
                eprintln!("[serve] {cmd} 拒绝: {message}");
            } else {
                eprintln!("[serve] {cmd} 连接请求已提交");
            }
        }
        let body = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
        return wry::http::Response::builder()
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(std::borrow::Cow::Owned(body.into_bytes()))
            .unwrap();
    }

    eprintln!("[serve] {path}");
    let (body, mime): (std::borrow::Cow<'static, str>, &str) = match path {
        "/" | "/index.html" => {
            // app.js 源码以 JSON 字符串注入，页面内 eval 执行（外部 <script src> 在
            // WebView2 自定义协议拦截页面上不执行，已实测）
            let app_json = serde_json::to_string(APP_JS).unwrap_or_default();
            let html = INDEX_HTML.replace(
                "window.__APP_JS_SRC_PLACEHOLDER__",
                &format!("window.__APP_JS_SRC = {};", app_json),
            );
            (std::borrow::Cow::Owned(html), "text/html; charset=utf-8")
        }
        "/style.css" => (
            std::borrow::Cow::Borrowed(STYLE_CSS),
            "text/css; charset=utf-8",
        ),
        _ => (std::borrow::Cow::Borrowed("<h1>404</h1>"), "text/html; charset=utf-8"),
    };
    wry::http::Response::builder()
        .header("Content-Type", mime)
        .body(body.into_owned().into_bytes().into())
        .unwrap()
}

fn handle_lock_password(
    config: &Mutex<Config>, cmd: &str, request: &wry::http::Request<Vec<u8>>,
) -> serde_json::Value {
    let is_json = request.headers().get("Content-Type")
        .is_some_and(|value| value == "application/json");
    if request.method() != wry::http::Method::POST || !is_json || request.body().len() > 4096 {
        return json!({"ok":false, "message":"无效的安全密码请求"});
    }
    let result = (|| -> Result<()> {
        let values: serde_json::Value = serde_json::from_slice(request.body())?;
        let password = |key: &str| values[key].as_str().unwrap_or("");
        let mut cfg = config.lock().unwrap();
        if cmd == "unlock_client" {
            cfg.client_lock.unlock(password("password"))?;
        } else {
            // Keep the failed-attempt cooldown even if verification fails.
            let previous = cfg.client_lock.clone();
            cfg.client_lock.change_password(password("current"), password("password"), password("confirmation"))?;
            if let Err(error) = save_config(&cfg) {
                cfg.client_lock = previous;
                return Err(error);
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => json!({"ok":true}),
        Err(error) => json!({"ok":false,"message":error.to_string()}),
    }
}

/// /api 命令处理（与 UI 直接同步应答；file_evt 事件也经此拉取）
fn api_handle(
    wan: &client::wan::WanHost,
    config: &Arc<Mutex<Config>>,
    session: &Arc<Mutex<Session>>,
    devices: &client::session::DeviceMap,
    exit_flag: &Arc<AtomicBool>,
    proxy: &EventLoopProxy<LaEvent>,
    session_error: &Mutex<Option<String>>,
    cmd: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> serde_json::Value {
    let arg = |k: &str| get(k);
    if config.lock().unwrap().client_lock.is_locked() {
        return json!({"ok":false, "locked":true, "message":"请先解锁客户端"});
    }

    match cmd {
        "lock_client" => {
            let mut cfg = config.lock().unwrap();
            match cfg.client_lock.lock() {
                Ok(()) => json!({"ok":true, "locked":true}),
                Err(error) => json!({"ok":false, "message":error.to_string()}),
            }
        }
        "set_auto_client_lock" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            let mut updated = cfg.clone();
            let enabled = arg("value").as_deref() == Some("true");
            let result = updated.client_lock.set_auto_lock(enabled).and_then(|()| save_config(&updated));
            if let Err(error) = result {
                return json!({"ok":false, "message":error.to_string()});
            }
            *cfg = updated;
            json!({"ok":true})
        }
        "set_wan" => {
            let enabled = arg("value").as_deref() == Some("true");
            let cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            if enabled && !cfg.allow_assist {
                return json!({"ok":false, "message":"请先开启允许远程协助"});
            }
            wan.set_enabled(enabled);
            json!({"ok":true, "wan":wan.status()})
        }
        "set_relay_urls" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() {
                return json!({"ok":false, "locked":true, "message":"请先解锁客户端"});
            }
            let Some(value) = arg("value") else {
                return json!({"ok":false, "message":"缺少中继地址"});
            };
            let relay_urls = match client::wan::parse_relay_urls(&value) {
                Ok(relays) => relays,
                Err(error) => return json!({"ok":false, "message":error.to_string()}),
            };
            if relay_urls != cfg.relay_urls {
                if wan.is_enabled() {
                    return json!({"ok":false, "message":"请先关闭跨网邀请，再更改中继地址"});
                }
                let mut updated = cfg.clone();
                updated.relay_urls = relay_urls;
                if let Err(error) = save_config(&updated) {
                    return json!({"ok":false, "message":format!("保存失败: {error}")});
                }
                *cfg = updated;
            }
            json!({"ok": true, "relay_urls": cfg.relay_urls})
        }
        "init" => {
            let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "本机".into());
            let cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() {
                return json!({"ok":false, "locked":true});
            }
            let mut device_list = vec![json!({
                "id": cfg.device_id,
                "name": hostname,
                "os": "Windows",
                "online": true,
            })];
            for (did, (_, name)) in devices.lock().unwrap().iter() {
                if !did.eq_ignore_ascii_case(&cfg.device_id) {
                    device_list.push(json!({
                        "id": did, "name": name, "os": "Windows", "online": true,
                    }));
                }
            }
            json!({
                "ok": true,
                "self_device": {"id": cfg.device_id, "name": hostname, "os": "Windows"},
                "devices": device_list,
                "config": {
                    "assist_password": cfg.assist_password,
                    "allow_assist": cfg.allow_assist,
                    "preset": cfg.preset,
                    "start_fullscreen": cfg.start_fullscreen,
                    "clipboard_sync": cfg.clipboard_sync,
                    "lock_has_password": cfg.client_lock.has_password(),
                    "auto_client_lock": cfg.client_lock.auto_lock(),
                    "relay_urls": cfg.relay_urls
                },
            })
        }
        "connect" | "connect_manual" => {
            let target = if cmd == "connect" {
                arg("device_id")
            } else {
                arg("peer_id")
            };
            let Some(target) = target else {
                return json!({"ok": false, "message": "参数缺失"});
            };
            let mut password = arg("password").unwrap_or_default();
            let is_self;
            {
                let cfg = config.lock().unwrap();
                if !cfg.allow_assist && target.eq_ignore_ascii_case(&cfg.device_id) {
                    return json!({"ok": false, "message": "远程协助开关已关闭"});
                }
                is_self = target.eq_ignore_ascii_case(&cfg.device_id);
                if is_self && cmd == "connect" {
                    password = cfg.assist_password.clone();
                }
            }
            let addr = if is_self {
                Some(format!("127.0.0.1:{}", client::session::LISTEN_PORT))
            } else if target.starts_with("P2P-") {
                if let Err(e) = client::wan::parse_code(&target) {
                    return json!({"ok":false, "message":e.to_string()});
                }
                Some(target.clone())
            } else {
                devices.lock().unwrap().get(&target).map(|(a, _)| a.clone())
            };
            let Some(addr) = addr else {
                return json!({"ok": false,
                    "message": "未在局域网发现该设备（对方需运行 p2p 远程并开启允许远程协助）"});
            };
            if session.lock().unwrap().is_running() {
                return json!({"ok": false, "message": "会话已在进行中"});
            }
            // WebView2 资源回调先返回；原生窗口显隐由 Tao 事件循环处理。
            match proxy.send_event(LaEvent::Connect {
                addr,
                target,
                password,
                local_preview: is_self,
            }) {
                Ok(()) => json!({"ok": true}),
                Err(_) => json!({"ok": false, "message": "会话窗口已退出"}),
            }
        }
        "set_preset" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            if let Some(p) = arg("preset") {
                let parsed: Result<proto::QualityPreset, _> = serde_json::from_str(&p);
                match parsed {
                    Ok(preset) => {
                        let mut updated = cfg.clone();
                        updated.preset = preset;
                        if let Err(e) = save_config(&updated) {
                            return json!({"ok": false, "message": format!("保存失败: {e}")});
                        }
                        *cfg = updated;
                    }
                    Err(e) => return json!({"ok": false, "message": format!("参数错误: {e}")}),
                }
            }
            json!({"ok": true})
        }
        "set_start_fullscreen" | "set_clipboard_sync" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            let mut updated = cfg.clone();
            let value = arg("value").as_deref() == Some("true");
            if cmd == "set_clipboard_sync" {
                updated.clipboard_sync = value;
            } else {
                updated.start_fullscreen = value;
            }
            if let Err(e) = save_config(&updated) {
                return json!({"ok":false,"message":format!("保存失败: {e}")});
            }
            *cfg = updated;
            json!({"ok":true})
        }
        "set_allow_assist" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            cfg.allow_assist = arg("value").map(|v| v == "true").unwrap_or(true);
            if !cfg.allow_assist { wan.set_enabled(false); }
            let _ = save_config(&cfg);
            json!({"ok": true})
        }
        "regen_password" => {
            let mut cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            cfg.assist_password = client::config::gen_password();
            let pw = cfg.assist_password.clone();
            let _ = save_config(&cfg);
            json!({"ok": true, "password": pw})
        }
        "copy" => {
            let text = arg("text").unwrap_or_default();
            match agent::clipboard::set_text(&text) {
                Ok(_) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "message": format!("{e}")}),
            }
        }
        "file_transfer" => {
            let Some(sender) = session.lock().unwrap().file_sender() else {
                return json!({"ok": false, "message": "请先连接远程设备"});
            };
            choose_file(sender);
            json!({"ok": true, "started": true})
        }
        "file_events" => {
            let events = session.lock().unwrap().drain_file_events();
            let session_error = session_error.lock().unwrap().take();
            let list: Vec<serde_json::Value> = events
                .iter()
                .map(|e| match e {
                    client::session::FileEvent::ListDone { ok, reason, entries } => {
                        let list: Vec<serde_json::Value> = entries
                            .iter()
                            .map(|e| json!({"name": e.name, "is_dir": e.is_dir, "size": e.size}))
                            .collect();
                        json!({"kind": "list", "ok": ok, "reason": reason, "entries": list})
                    }
                    client::session::FileEvent::Progress { name, bytes, total } => {
                        json!({"kind": "progress", "name": name, "bytes": bytes, "total": total})
                    }
                    client::session::FileEvent::Done { ok, reason, path } => {
                        json!({"kind": "done", "ok": ok, "reason": reason, "path": path})
                    }
                })
                .collect();
            let cfg = config.lock().unwrap();
            if cfg.client_lock.is_locked() { return json!({"ok":false, "locked":true, "message":"请先解锁客户端"}); }
            json!({"ok": true, "events": list, "session_error": session_error, "wan":wan.status()})
        }
        "close" => {
            exit_flag.store(true, Ordering::Relaxed);
            json!({"ok": true, "exit": true})
        }
        "minimize" => {
            // minimize 由窗口消息处理：此处仅返回成功（窗口由 serve_ui 外部处理）
            json!({"ok": true, "note": "见 serve_ui 窗口处理"})
        }
        _ => json!({"ok": false, "message": format!("未知命令: {cmd}")}),
    }
}
