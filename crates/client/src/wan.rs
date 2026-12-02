use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use iroh::{
    endpoint::{presets, Builder},
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use rand::{rngs::OsRng, Rng};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::Config;

const ALPN: &[u8] = b"p2p-remote/wan/1";
const CODE_PREFIX: &str = "P2P-";
type Writer = Box<dyn AsyncWrite + Unpin + Send>;
type Reader = Box<dyn AsyncRead + Unpin + Send>;

pub(crate) enum Link {
    Lan(quinn::Connection),
    Internet {
        conn: iroh::endpoint::Connection,
        _endpoint: Endpoint,
    },
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn parse_code(code: &str) -> Result<EndpointId> {
    code.strip_prefix(CODE_PREFIX)
        .context("跨网连接码应以 P2P- 开头")?
        .parse()
        .context("跨网连接码不完整，请重新复制")
}

pub fn parse_relay_urls(input: &str) -> Result<Vec<RelayUrl>> {
    anyhow::ensure!(input.len() <= 2048, "中继地址过长");
    let mut relays = Vec::new();
    for (row, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let url = line
            .parse::<RelayUrl>()
            .with_context(|| format!("第 {} 行不是有效的中继地址", row + 1))?;
        anyhow::ensure!(
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "第 {} 行必须使用 HTTPS，地址中不能包含账号、密码、查询参数或片段",
            row + 1,
        );
        if !relays.contains(&url) {
            relays.push(url);
        }
        anyhow::ensure!(relays.len() <= 4, "最多配置 4 个中继地址");
    }
    Ok(relays)
}

fn endpoint_builder(relays: &[RelayUrl]) -> Builder {
    if relays.is_empty() {
        return Endpoint::builder(presets::N0);
    }
    let mode = RelayMode::custom(relays.iter().cloned());
    let mode = match std::env::var("P2P_RELAY_TOKEN") {
        Ok(token) if !token.is_empty() => {
            RelayMode::Custom(mode.relay_map().with_auth_token(token))
        }
        _ => mode,
    };
    Endpoint::builder(presets::Minimal).relay_mode(mode)
}

fn relay_destination(peer: EndpointId, relays: &[RelayUrl]) -> EndpointAddr {
    EndpointAddr::from_parts(peer, relays.iter().cloned().map(TransportAddr::Relay))
}

impl Link {
    pub(crate) fn path_info(&self) -> (String, Option<Duration>) {
        match self {
            Self::Lan(conn) => {
                let path = if conn.remote_address().ip().is_loopback() {
                    "本机回环"
                } else {
                    "局域网直连"
                };
                (path.into(), Some(conn.rtt()))
            }
            Self::Internet { conn, .. } => {
                let paths = conn.paths();
                match paths.iter().find(|path| path.is_selected()) {
                    Some(path) if path.is_relay() => {
                        let server = match path.remote_addr() {
                            TransportAddr::Relay(url) => url.host_str().unwrap_or("—"),
                            _ => "—",
                        };
                        (format!("中继 · {server}"), Some(path.rtt()))
                    }
                    Some(path) if path.is_ip() => ("点对点直连".into(), Some(path.rtt())),
                    _ => ("正在确认路径".into(), None),
                }
            }
        }
    }
    pub(crate) fn is_loopback(&self) -> bool {
        matches!(self, Self::Lan(conn) if conn.remote_address().ip().is_loopback())
    }
    pub(crate) fn close(&self) {
        match self {
            Self::Lan(conn) => conn.close(0u32.into(), b"session ended"),
            Self::Internet { conn, .. } => conn.close(0u32.into(), b"session ended"),
        }
    }

    pub(crate) async fn connect(address: &str, relays: &[RelayUrl]) -> Result<Self> {
        if !address.starts_with(CODE_PREFIX) {
            return Ok(Self::Lan(transport::connect(address.parse()?).await?));
        }
        let peer = parse_code(address)?;
        let endpoint = endpoint_builder(relays).bind().await?;
        let conn = endpoint
            .connect(relay_destination(peer, relays), ALPN)
            .await
            .with_context(|| {
                if relays.is_empty() {
                    "无法连接对方，请确认跨网邀请仍然开启"
                } else {
                    "无法连接对方，请确认跨网邀请仍然开启，且两端配置相同的中继地址"
                }
            })?;
        Ok(Self::Internet {
            conn,
            _endpoint: endpoint,
        })
    }

    pub(crate) async fn open_bi(&self) -> Result<(Writer, Reader)> {
        Ok(match self {
            Self::Lan(c) => {
                let (w, r) = c.open_bi().await?;
                (Box::new(w), Box::new(r))
            }
            Self::Internet { conn, .. } => {
                let (w, r) = conn.open_bi().await?;
                (Box::new(w), Box::new(r))
            }
        })
    }
    pub(crate) async fn accept_bi(&self) -> Result<(Writer, Reader)> {
        Ok(match self {
            Self::Lan(c) => {
                let (w, r) = c.accept_bi().await?;
                (Box::new(w), Box::new(r))
            }
            Self::Internet { conn, .. } => {
                let (w, r) = conn.accept_bi().await?;
                (Box::new(w), Box::new(r))
            }
        })
    }
    pub(crate) async fn open_uni(&self) -> Result<Writer> {
        Ok(match self {
            Self::Lan(c) => Box::new(c.open_uni().await?),
            Self::Internet { conn, .. } => Box::new(conn.open_uni().await?),
        })
    }
    pub(crate) async fn accept_uni(&self) -> Result<Reader> {
        Ok(match self {
            Self::Lan(c) => Box::new(c.accept_uni().await?),
            Self::Internet { conn, .. } => Box::new(conn.accept_uni().await?),
        })
    }
    pub(crate) async fn closed(&self) {
        match self {
            Self::Lan(conn) => {
                conn.closed().await;
            }
            Self::Internet { conn, .. } => {
                conn.closed().await;
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Invitation {
    key: SecretKey,
    pub code: String,
    pub password: String,
}

#[derive(Clone)]
pub struct WanHost {
    invite: watch::Sender<Option<Invitation>>,
    // Only display readiness/errors for the invitation that produced them.
    status: Arc<Mutex<Option<(String, Result<(), String>)>>>,
}

impl Default for WanHost {
    fn default() -> Self {
        Self {
            invite: watch::channel(None).0,
            status: Default::default(),
        }
    }
}

impl WanHost {
    pub fn is_enabled(&self) -> bool {
        self.invite.borrow().is_some()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.invite.send_if_modified(|current| {
            if current.is_some() == enabled {
                return false;
            }
            *current = enabled.then(|| {
                let key = SecretKey::generate();
                let code = format!("{CODE_PREFIX}{}", key.public());
                let password = format!("{:012X}", OsRng.gen::<u64>() >> 16);
                Invitation {
                    key,
                    code,
                    password,
                }
            });
            true
        });
    }

    pub fn status(&self) -> Value {
        let current = self.invite.borrow();
        let Some(invite) = current.as_ref() else {
            return json!({"state":"off"});
        };
        match &*self.status.lock().unwrap() {
            Some((code, result)) if code == &invite.code => match result {
                Ok(()) => json!({"state":"ready", "code":code, "password":invite.password}),
                Err(error) => json!({"state":"error", "message":error}),
            },
            _ => json!({"state":"starting"}),
        }
    }

    pub async fn run(&self, cfg: Arc<Mutex<Config>>) {
        let mut updates = self.invite.subscribe();
        loop {
            let current = updates.borrow_and_update().clone();
            if let Some(invite) = current {
                match self.listen(&invite, &cfg, &mut updates).await {
                    Ok(()) => continue,
                    Err(e) => {
                        let message = format!("{e:#}");
                        *self.status.lock().unwrap() = Some((invite.code, Err(message)));
                    }
                }
            }
            if updates.changed().await.is_err() {
                return;
            }
        }
    }

    async fn listen(
        &self,
        invite: &Invitation,
        cfg: &Arc<Mutex<Config>>,
        updates: &mut watch::Receiver<Option<Invitation>>,
    ) -> Result<()> {
        let relays = cfg.lock().unwrap().relay_urls.clone();
        let ep = endpoint_builder(&relays)
            .secret_key(invite.key.clone())
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await?;
        let accept_sessions = async {
            tokio::time::timeout(Duration::from_secs(30), ep.online())
                .await
                .with_context(|| {
                    if relays.is_empty() {
                        "无法连接公共中继，请检查网络后重新开启邀请"
                    } else {
                        "无法连接自建中继，请检查中继地址、TLS 证书和网络后重新开启邀请"
                    }
                })?;
            *self.status.lock().unwrap() = Some((invite.code.clone(), Ok(())));
            while let Some(incoming) = ep.accept().await {
                if let Ok(Ok(conn)) =
                    tokio::time::timeout(Duration::from_secs(5), async { incoming.await }).await
                {
                    let link = Link::Internet {
                        conn,
                        _endpoint: ep.clone(),
                    };
                    if let Err(e) = crate::session::serve_peer(link, cfg, Some(invite)).await {
                        tracing::debug!("跨网会话结束: {e:#}");
                    }
                }
            }
            anyhow::bail!("跨网监听已停止")
        };
        let result = tokio::select! {
            biased;
            _ = updates.changed() => Ok(()),
            result = accept_sessions => result,
        };
        ep.close().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{ControlMsg, VideoFrameHead};

    #[test]
    fn relay_settings_accept_https_and_deduplicate_addresses() -> Result<()> {
        assert!(parse_relay_urls("\n ").unwrap().is_empty());
        let urls = parse_relay_urls(" https://relay.example.org \nhttps://relay.example.org/\nhttps://backup.example.org:5443")?;
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[1].port(), Some(5443));
        for bad in [
            "http://relay.example.org",
            "https://user:pass@host.example",
            "https://host.example/?x=1",
            "https://host.example/#id",
            "missing-domain",
        ] {
            assert!(parse_relay_urls(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a locally running iroh-relay configured by P2P_TEST_RELAY_URL"]
    async fn custom_relay_dials_endpoint_without_public_discovery() -> Result<()> {
        let relay = std::env::var("P2P_TEST_RELAY_URL")?.parse::<RelayUrl>()?;
        let unreachable = "http://127.0.0.1:1".parse::<RelayUrl>()?;
        let pool = vec![unreachable, relay.clone()];
        let host = endpoint_builder(&pool)
            .clear_ip_transports()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await?;
        tokio::time::timeout(Duration::from_secs(8), host.online()).await.context("测试中继未就绪")?;
        tokio::time::timeout(Duration::from_secs(15), async {
            let code = format!("{CODE_PREFIX}{}", host.id());
            let (checked, check_result) = tokio::sync::oneshot::channel();
            let server = async {
                let conn = host.accept().await.context("测试监听已关闭")?.await?;
                let (mut tx, mut rx) = conn.accept_bi().await?;
                let message: String = transport::recv_ctrl(&mut rx).await?;
                assert_eq!(message, "relay probe");
                transport::send_ctrl(&mut tx, &"received").await?;
                check_result.await?;
                Ok::<_, anyhow::Error>(())
            };
            let controller = async {
                let client = tokio::time::timeout(Duration::from_secs(10), Link::connect(&code, &pool))
                    .await.context("自建中继拨号超时")??;
                let (mut tx, mut rx) = client.open_bi().await?;
                transport::send_ctrl(&mut tx, &"relay probe").await?;
                let result: String = transport::recv_ctrl(&mut rx).await?;
                assert_eq!(result, "received");
                assert_eq!(
                    client.path_info().0,
                    format!("中继 · {}", relay.host_str().unwrap())
                );
                let _ = checked.send(());
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(server, controller)?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        host.close().await;
        Ok(())
    }

    #[test]
    fn reopening_rotates_identity_and_password() {
        let host = WanHost::default();
        host.set_enabled(true);
        let old = host.invite.borrow().clone().unwrap();
        assert_eq!(parse_code(&old.code).unwrap(), old.key.public());
        host.set_enabled(false);
        assert_eq!(host.status()["state"], "off");
        host.set_enabled(true);
        let new = host.invite.borrow().clone().unwrap();
        assert_ne!(old.code, new.code);
        assert_ne!(old.password, new.password);
        assert!(parse_code("P2P-truncated").is_err());
    }

    // The public relay test exchanges synthetic frames only.
    async fn round_trip(relay_only: bool) -> Result<()> {
        let builder = || {
            if relay_only {
                Endpoint::builder(presets::N0).clear_ip_transports()
            } else {
                Endpoint::builder(presets::Minimal).clear_relay_transports()
            }
        };
        let host = builder().alpns(vec![ALPN.to_vec()]).bind().await?;
        let client = builder().bind().await?;
        if relay_only {
            host.online().await;
        }
        let destination = if relay_only {
            parse_code(&format!("{CODE_PREFIX}{}", host.id()))?.into()
        } else {
            host.addr()
        };
        let server = async {
            let conn = host.accept().await.context("listener closed")?.await?;
            let link = Link::Internet {
                conn,
                _endpoint: host.clone(),
            };
            let (mut tx, mut rx) = link.accept_bi().await?;
            let auth: ControlMsg = transport::recv_ctrl(&mut rx).await?;
            anyhow::ensure!(
                matches!(auth, ControlMsg::AuthRequest { id, password } if id == "test" && password == "test")
            );
            transport::send_ctrl(
                &mut tx,
                &ControlMsg::AuthResult {
                    ok: true,
                    reason: String::new(),
                },
            )
            .await?;
            let mut video = link.open_uni().await?;
            let frame = VideoFrameHead {
                capture_ts_us: 1,
                frame_idx: 2,
                keyframe: true,
            };
            transport::send_video_frame(&mut video, &frame, b"synthetic").await?;
            link.closed().await;
            Ok::<_, anyhow::Error>(())
        };
        let controller = async {
            let conn = client.connect(destination, ALPN).await?;
            anyhow::ensure!(conn.remote_id() == host.id());
            let link = Link::Internet {
                conn,
                _endpoint: client.clone(),
            };
            let (mut tx, mut rx) = link.open_bi().await?;
            transport::send_ctrl(
                &mut tx,
                &ControlMsg::AuthRequest {
                    id: "test".into(),
                    password: "test".into(),
                },
            )
            .await?;
            let result: ControlMsg = transport::recv_ctrl(&mut rx).await?;
            anyhow::ensure!(matches!(result, ControlMsg::AuthResult { ok: true, .. }));
            let mut video = link.accept_uni().await?;
            let (head, data) = transport::recv_video_frame(&mut video).await?;
            anyhow::ensure!(head.frame_idx == 2 && data == b"synthetic");
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(server, controller)?;
        Ok(())
    }

    #[tokio::test]
    async fn direct_control_and_video() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(12), round_trip(false)).await?
    }

    #[tokio::test]
    #[ignore = "requires access to public discovery and relay services"]
    async fn host_rejects_wrong_password_and_revokes_live_link() -> Result<()> {
        let host = WanHost::default();
        let cfg = Arc::new(Mutex::new(Config {
            device_id: "test".into(),
            assist_password: "lan-only".into(),
            allow_assist: true,
            start_fullscreen: false,
            clipboard_sync: false,
            client_lock: Default::default(),
            relay_urls: Vec::new(),
            preset: Default::default(),
        }));
        host.set_enabled(true);
        let check = async {
            let code = loop {
                let status = host.status();
                if let Some(code) = status["code"].as_str() {
                    break code.to_owned();
                }
                anyhow::ensure!(status["state"] != "error", "{}", status["message"]);
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let link = Link::connect(&code, &[]).await?;
            let (mut tx, mut rx) = link.open_bi().await?;
            transport::send_ctrl(
                &mut tx,
                &ControlMsg::AuthRequest {
                    id: code.clone(),
                    password: "lan-only".into(),
                },
            )
            .await?;
            let result: ControlMsg = transport::recv_ctrl(&mut rx).await?;
            anyhow::ensure!(matches!(result, ControlMsg::AuthResult { ok: false, .. }));
            drop(link);
            let pending = Link::connect(&code, &[]).await?;
            host.set_enabled(false);
            tokio::time::timeout(Duration::from_secs(10), pending.closed())
                .await
                .context("邀请关闭后仍保持连接")?;
            anyhow::ensure!(host.status()["state"] == "off");
            Ok(())
        };
        tokio::select! {
            _ = host.run(cfg) => anyhow::bail!("listener stopped"),
            result = tokio::time::timeout(Duration::from_secs(60), check) => result?,
        }
    }

    #[tokio::test]
    #[ignore = "requires access to public discovery and relay services"]
    async fn public_relay_control_and_video() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(60), round_trip(true)).await?
    }
}
