//! QUIC 传输层：自签证书建链（LAN/回环阶段客户端跳过校验，后续换指纹固定）
//! + 控制消息 / 视频帧的分帧读写。
//!
//! 流约定：
//! - 双向流 0：控制流，ControlMsg 逐条长度前缀分帧
//! - 单向流：视频，`u32 长度 + postcard(VideoFrameHead) + H.264 数据` 逐帧分帧

use std::sync::Arc;

use anyhow::{Context, Result};
use proto::{ControlMsg, VideoFrameHead};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 生成一次性自签证书（正式版改为固定设备密钥 + 指纹固定）
pub fn self_signed() -> Result<(rustls::pki_types::CertificateDer<'static>, rustls::pki_types::PrivateKeyDer<'static>)> {
    let pair = rcgen::generate_simple_self_signed(vec!["p2p-remote".into()])?;
    let cert = pair.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(pair.key_pair.serialize_der().into());
    Ok((cert, key))
}

pub fn server_endpoint(addr: std::net::SocketAddr) -> Result<Endpoint> {
    let (cert, key) = self_signed()?;
    let mut crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    // 与客户端一致的 ALPN（缺省无 ALPN 会握手失败 no_application_protocol）
    crypto.alpn_protocols = vec![b"p2p-remote/0".to_vec()];
    let quic_crypto: quinn::crypto::rustls::QuicServerConfig = Arc::new(crypto).try_into()?;
    let cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    Ok(Endpoint::server(cfg, addr)?)
}

#[derive(Debug)]
pub struct SkipVerify;

impl rustls::client::danger::ServerCertVerifier for SkipVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

pub fn client_endpoint(addr: std::net::SocketAddr) -> Result<Endpoint> {
    let mut cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipVerify))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"p2p-remote/0".to_vec()];
    let quic_crypto: quinn::crypto::rustls::QuicClientConfig =
        Arc::new(cfg).try_into()?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(Arc::new(quinn::TransportConfig::default()));
    let mut endpoint = Endpoint::client(addr)?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

pub async fn connect(addr: std::net::SocketAddr) -> Result<Connection> {
    let ep = client_endpoint(std::net::SocketAddr::from(([0, 0, 0, 0], 0)))?;
    let conn = ep
        .connect(addr, "p2p-remote")?
        .await
        .context("QUIC 连接失败")?;
    Ok(conn)
}

// ---------- 分帧 ----------

/// 写一条控制消息：u32 LE 长度 + postcard
pub async fn send_ctrl<T: Serialize>(send: &mut (impl AsyncWrite + Unpin), msg: &T) -> Result<()> {
    let body = postcard::to_allocvec(msg)?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

/// 读一条控制消息
pub async fn recv_ctrl<T: DeserializeOwned>(recv: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let body = read_control_body(recv).await?;
    postcard::from_bytes(&body).context("控制消息反序列化失败")
}

/// Authentication frames may include an optional capability suffix after the original message.
pub async fn read_control_body(recv: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    anyhow::ensure!(len <= 4 * 1024 * 1024, "控制消息过大");
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    Ok(body)
}

/// 视频帧写：u32 长度 + postcard 帧头 + 数据（长度含帧头）
pub async fn send_video_frame(
    send: &mut (impl AsyncWrite + Unpin),
    head: &VideoFrameHead,
    data: &[u8],
) -> Result<()> {
    let head_bytes = postcard::to_allocvec(head)?;
    let total = head_bytes.len() + data.len();
    let mut buf = Vec::with_capacity(4 + total);
    buf.extend_from_slice(&(total as u32).to_le_bytes());
    buf.extend_from_slice(&head_bytes);
    buf.extend_from_slice(data);
    send.write_all(&buf).await?;
    Ok(())
}

/// 视频帧读
pub async fn recv_video_frame(recv: &mut (impl AsyncRead + Unpin)) -> Result<(VideoFrameHead, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let total = u32::from_le_bytes(len_buf) as usize;
    anyhow::ensure!(total <= 64 * 1024 * 1024, "视频帧过大");
    let mut body = vec![0u8; total];
    recv.read_exact(&mut body).await?;
    // postcard 帧头长度未知，先试探反序列化：直接解析整段失败则按前缀解析
    // 帧头是最后一个字段为 bool 的结构，postcard 定长可截：这里简化为先反序列化头再取剩余
    let (head, consumed) = match postcard::take_from_bytes::<VideoFrameHead>(&body) {
        Ok((h, rest)) => (h, body.len() - rest.len()),
        Err(e) => return Err(anyhow::anyhow!("视频帧头解析失败: {e}")),
    };
    Ok((head, body[consumed..].to_vec()))
}

/// 控制流开启（双向流 0）
pub async fn open_ctrl(conn: &Connection) -> Result<(SendStream, RecvStream)> {
    Ok(conn.open_bi().await?)
}
