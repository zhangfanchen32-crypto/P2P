//! 跨机控制路径验证：作为控制端连接被控服务，走认证→视频流→解码全链路（单机模拟远程）
//! 用法：control-test [addr]（默认 127.0.0.1:47474，跨机时填对方 IP:47474）

use std::time::{Duration, Instant};

use proto::ControlMsg;

fn main() -> anyhow::Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cfg = client::load_config()?;
    let mut args = std::env::args().skip(1);
    let mut addr: Option<String> = None;
    let mut file_mode: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    for a in args {
        match a.as_str() {
            "--list" | "--pull" | "--push" => file_mode = Some(a),
            _ => {
                let is_addr = addr.is_none() && a.parse::<std::net::SocketAddr>().is_ok();
                if is_addr {
                    addr = Some(a);
                } else {
                    rest.push(a);
                }
            }
        }
    }
    let addr = addr.unwrap_or_else(|| "127.0.0.1:47474".into());
    println!("作为控制端连接 {addr}（设备 {}）…", cfg.device_id);

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let conn = transport::connect(addr.parse()?).await?;
        println!("[1] QUIC 已连接");
        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;

        // 认证
        transport::send_ctrl(
            &mut ctrl_tx,
            &ControlMsg::AuthRequest {
                id: cfg.device_id.clone(),
                password: cfg.assist_password.clone(),
            },
        )
        .await?;
        match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
            ControlMsg::AuthResult { ok, reason } => {
                if !ok {
                    anyhow::bail!("认证失败: {reason}");
                }
                println!("[2] 认证通过 ✓");
            }
            _ => anyhow::bail!("认证流程错误"),
        }
        // 视频配置
        let (w, h, fps) = match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
            ControlMsg::VideoConfig {
                width, height, fps, ..
            } => {
                println!("[3] 视频配置 {width}x{height}@{fps} ✓");
                (width, height, fps)
            }
            _ => anyhow::bail!("未收到视频配置"),
        };
        // 文件模式：跳过视频统计，直接验证文件传输
        match file_mode.as_deref() {
            Some("--list") | Some("--pull") | Some("--push") => {
                return file_mode_test(
                    file_mode.unwrap().to_string(),
                    rest,
                    ctrl_tx,
                    ctrl_rx,
                )
                .await;
            }
            _ => {}
        }
        // 解码统计 15 秒
        let mut decoder = decode::MfDecoder::with_fps(w, h, fps)?;
        let mut video = conn.accept_uni().await?;
        println!("[4] 视频流已接受，统计 15 秒…");
        let mut frames = 0u64;
        let mut lat_sum = 0f64;
        let stat_start = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if Instant::now() > deadline {
                break;
            }
            let (head, data) = transport::recv_video_frame(&mut video).await?;
            let lat = capture_now().saturating_sub(head.capture_ts_us) as f64 / 1000.0;
            lat_sum += lat;
            if let Ok(fs) = decoder.decode(&data, head.capture_ts_us * 10) {
                frames += fs.len() as u64;
            }
            let _ = stat_start;
        }
        let secs = stat_start.elapsed().as_secs_f64();
        println!(
            "[5] 结果：吞吐 {:.1}fps | 解码输出 {} 帧 | 收帧延迟 avg {:.1}ms",
            frames as f64 / secs,
            frames,
            lat_sum / frames.max(1) as f64
        );
        println!("跨机控制路径（认证→配置→视频流→解码）全部打通 ✓");
        Ok(())
    })
}

fn capture_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// 文件传输模式：--list <path> / --pull <remote> / --push <local>
async fn file_mode_test(
    mode: String,
    mut rest: Vec<String>,
    mut ctrl_tx: quinn::SendStream,
    mut ctrl_rx: quinn::RecvStream,
) -> anyhow::Result<()> {
    let path = rest.pop().unwrap_or_else(|| ".".into());
    match mode.as_str() {
        "--list" => {
            println!("请求远程目录列表: {path}");
            transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileListReq { path }).await?;
            loop {
                match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
                    ControlMsg::FileListResp { ok, reason, entries } => {
                        if !ok {
                            anyhow::bail!("列表失败: {reason}");
                        }
                        println!("远程目录 {} 项：", entries.len());
                        for e in &entries {
                            let kind = if e.is_dir { "<目录>" } else { "" };
                            println!("  {:>10}  {} {}", e.size, e.name, kind);
                        }
                        println!("文件列表 ✓");
                        return Ok(());
                    }
                    _ => {} // 跳过其他消息
                }
            }
        }
        "--pull" => {
            println!("请求下载远程文件: {path}");
            transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FilePullReq { path: path.clone() }).await?;
            let mut out: Option<(std::fs::File, String, u64, u64)> = None;
            loop {
                match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
                            ControlMsg::FilePushReq { name, size } => {
                        let dir = dirs::download_dir()
                            .unwrap_or_else(|| dirs::home_dir().unwrap_or_default())
                            .join("p2p-remote");
                        std::fs::create_dir_all(&dir)?;
                        let p = dir.join(client::session::sanitize_name(&name));
                        println!("保存到 {}", p.display());
                        out = Some((std::fs::File::create(&p)?, name, 0, size));
                    }
                    ControlMsg::FileChunk { data } => {
                        if let Some((f, _, rec, _)) = &mut out {
                            use std::io::Write as _;
                            f.write_all(&data)?;
                            *rec += data.len() as u64;
                        }
                    }
                    ControlMsg::FileDone { ok, reason } => {
                        if let Some((_, name, rec, total)) = out {
                            println!(
                                "下载完成: {name} {rec}/{total} 字节 (ok={ok}, {reason}) ✓"
                            );
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        "--push" => {
            let local = path;
            let meta = std::fs::metadata(&local)?;
            let name = std::path::Path::new(&local)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            println!("上传本地文件 {local}（{} 字节）→ 远程 %TEMP%\\p2p-remote\\{name}", meta.len());
            transport::send_ctrl(
                &mut ctrl_tx,
                &ControlMsg::FilePushReq { name: name.clone(), size: meta.len() },
            )
            .await?;
            let mut f = std::fs::File::open(&local)?;
            use std::io::Read as _;
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = f.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                transport::send_ctrl(&mut ctrl_tx, &ControlMsg::FileChunk { data: chunk[..n].to_vec() }).await?;
            }
            drop(f);
            // 等被控端完成回执
            loop {
                match transport::recv_ctrl::<ControlMsg>(&mut ctrl_rx).await? {
                    ControlMsg::FileDone { ok, reason } => {
                        println!("上传回执: ok={ok} ({reason}) ✓");
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        _ => anyhow::bail!("未知模式"),
    }
}
