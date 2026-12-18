//! Live WebRTC end-to-end verification probe using `str0m` against a running `nexa-agent --web`.
//!
//! Usage:
//!   cargo run --release -p nexa-web --example webrtc_live_probe -- <ip:port> <password-file> [h265|h264]

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use data_encoding::BASE64;
use futures_util::{SinkExt, StreamExt};
use nexa_auth::browser::{DtlsFingerprint, reference};
use nexa_wire::control::AuthStep;
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde_json::{Value, json};
use str0m::{
    Candidate, Event, Input, Output, RtcConfig,
    change::SdpAnswer,
    media::{Direction, MediaKind},
    net::{Protocol, Receive},
};
use tokio::{
    net::{TcpStream, UdpSocket},
    time::sleep_until,
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[derive(Debug)]
struct AcceptAny;
impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    str0m::crypto::from_feature_flags().install_process_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let addr: SocketAddr = args
        .first()
        .ok_or("usage: webrtc_live_probe <ip:port> <password-file> [h265|h264]")?
        .parse()?;
    let pass_file = args.get(1).ok_or("missing password-file")?;
    let password = std::fs::read_to_string(pass_file)?.trim().to_owned();
    let want_h265 = args.get(2).map(|s| s.as_str()).unwrap_or("h265") == "h265";

    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAny))
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
    let tcp = TcpStream::connect(addr).await?;
    let tls = connector
        .connect(ServerName::IpAddress(addr.ip().into()), tcp)
        .await?;

    let mut req = format!("wss://{addr}/ws").into_client_request()?;
    req.headers_mut()
        .insert("Origin", format!("https://{addr}").parse()?);
    let (mut ws, _) = tokio_tungstenite::client_async(req, tls).await?;

    let udp = UdpSocket::bind(SocketAddr::new(addr.ip(), 0)).await?;
    let local_udp = udp.local_addr()?;

    let mut cfg = RtcConfig::new().clear_codecs();
    if want_h265 {
        cfg = cfg.enable_h265(true);
    }
    cfg = cfg.enable_h264(true).enable_opus(true, false);
    let mut rtc = cfg.build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_udp, "udp")?);

    let mut ch = rtc.sdp_api();
    let _vid_mid = ch.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let _aud_mid = ch.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let _dc_id = ch.add_channel("input".into());
    let refine_dc_id = ch.add_channel("refine".into());
    let (offer, pending) = ch.apply().ok_or("no SDP changes")?;

    let browser_fp = DtlsFingerprint(
        rtc.direct_api()
            .local_dtls_fingerprint()
            .bytes
            .as_slice()
            .try_into()?,
    );

    ws.send(Message::text(
        json!({
            "type": "offer",
            "sdp": offer.to_sdp_string(),
            "browser": "str0m-probe",
            "auth": "password",
            "view": "screen",
        })
        .to_string(),
    ))
    .await?;

    let answer_msg: Value = match ws.next().await {
        Some(Ok(Message::Text(t))) => serde_json::from_str(&t)?,
        other => return Err(format!("expected answer, got {other:?}").into()),
    };
    assert_eq!(answer_msg["type"], "answer", "unexpected: {answer_msg}");
    let answer_sdp = answer_msg["sdp"].as_str().ok_or("missing answer sdp")?;
    let salt = BASE64.decode(answer_msg["salt"].as_str().unwrap_or("").as_bytes())?;
    let host_spake = BASE64.decode(answer_msg["msg"].as_str().unwrap_or("").as_bytes())?;
    let host_fp = DtlsFingerprint::from_sdp(answer_sdp).ok_or("no host fp in answer")?;

    let negotiated_h265 = answer_sdp.contains("H265/90000");
    let negotiated_h264 = answer_sdp.contains("H264/90000");
    let negotiated_opus = answer_sdp.to_ascii_lowercase().contains("opus/48000");
    println!(
        "NEGOTIATED: h265={negotiated_h265} h264={negotiated_h264} opus={negotiated_opus}"
    );

    rtc.sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(answer_sdp)?)?;

    let offer_step = AuthStep {
        spake_msg: host_spake,
        confirm: Vec::new(),
        salt,
    };
    let (step, viewer) =
        reference::answer_password(&password, &browser_fp, &host_fp, &offer_step)?;
    ws.send(Message::text(
        json!({
            "type": "auth",
            "msg": BASE64.encode(&step.spake_msg),
            "confirm": BASE64.encode(&step.confirm),
        })
        .to_string(),
    ))
    .await?;

    loop {
        let Some(Ok(Message::Text(t))) = ws.next().await else {
            return Err("ws closed before accepted".into());
        };
        let v: Value = serde_json::from_str(&t)?;
        match v["type"].as_str() {
            Some("waiting") => continue,
            Some("accepted") => {
                let host_confirm = BASE64.decode(v["confirm"].as_str().unwrap_or("").as_bytes())?;
                let ok = reference::host_ok(
                    &viewer,
                    &AuthStep {
                        spake_msg: Vec::new(),
                        confirm: host_confirm,
                        salt: Vec::new(),
                    },
                );
                assert!(ok, "host confirmation tag mismatch");
                println!(
                    "ACCEPTED: input={} clipboard={} terminal={} video={} os={} displays={}",
                    v["input"], v["clipboard"], v["terminal"], v["video"], v["os"], v["displays"]
                );
                break;
            }
            _ => return Err(format!("auth failed: {v}").into()),
        }
    }

    let deadline_total = Instant::now() + Duration::from_secs(6);
    let mut buf = vec![0u8; 4096];
    let mut connected = false;
    let mut video_frames = 0u32;
    let mut video_bytes = 0usize;
    let mut audio_packets = 0u32;
    let mut dc_msgs: Vec<String> = Vec::new();
    let mut refine_epochs = 0u32;
    let mut refine_tiles = 0u32;
    let mut refine_bytes = 0usize;
    let mut first_video_codec = String::new();

    while Instant::now() < deadline_total {
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = udp.send_to(&t.contents, t.destination).await;
                }
                Output::Event(ev) => match ev {
                    Event::Connected => {
                        connected = true;
                        println!("WEBRTC_CONNECTED: true");
                    }
                    Event::MediaData(d) => {
                        if first_video_codec.is_empty() && d.params.spec().codec.is_video() {
                            first_video_codec = format!("{:?}", d.params.spec().codec);
                        }
                        if d.params.spec().codec.is_video() {
                            video_frames += 1;
                            video_bytes += d.data.len();
                        } else if d.params.spec().codec.is_audio() {
                            audio_packets += 1;
                        }
                    }
                    Event::ChannelData(d) => {
                        if d.id == refine_dc_id {
                            if !d.binary {
                                refine_epochs += 1;
                            } else if d.data.len() > 24 && &d.data[0..4] == b"NXRF" {
                                refine_tiles += 1;
                                refine_bytes += d.data.len();
                            }
                        } else if !d.binary && dc_msgs.len() < 10 {
                            dc_msgs.push(String::from_utf8_lossy(&d.data).into_owned());
                        }
                    }
                    _ => {}
                },
            }
        };
        if video_frames >= 3 && connected && !dc_msgs.is_empty() && refine_tiles >= 4 {
            break;
        }
        let wake = timeout.min(deadline_total);
        tokio::select! {
            r = udp.recv_from(&mut buf) => {
                if let Ok((n, src)) = r {
                    if let Ok(contents) = buf[..n].try_into() {
                        rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: local_udp,
                                contents,
                            },
                        ))?;
                    }
                }
            }
            _ = sleep_until(wake.into()) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
        }
    }

    let _ = ws.send(Message::text(json!({"type": "bye"}).to_string())).await;
    println!(
        "SUMMARY: connected={connected} video_codec={first_video_codec} video_frames={video_frames} video_bytes={video_bytes} audio_packets={audio_packets} dc_msgs={} refine_epochs={refine_epochs} refine_tiles={refine_tiles} refine_bytes={refine_bytes}",
        dc_msgs.len()
    );
    for m in &dc_msgs {
        println!("DC_MSG: {}", &m[..m.len().min(140)]);
    }
    if !connected || video_frames == 0 {
        return Err("failed to receive live WebRTC video frames".into());
    }
    Ok(())
}
