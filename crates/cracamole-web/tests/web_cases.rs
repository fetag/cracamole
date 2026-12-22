use axum::{
    body::{to_bytes, Body},
    extract::ConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use cracamole_web::{media::MediaRegistry, router, WebConfig, WebRtcConfig};
use futures_util::{SinkExt, StreamExt};
use guac_protocol::{BinaryFrame, Instruction, Mime, Parser};
use guac_session::{BoxFuture, InputEvent, Params, ProtocolPlugin, SessionCtx, SessionError};
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264};
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use serde_json::{json, Value};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};

const PASSWORD: &str = "correct-admin-password";

async fn app(
    directory: &std::path::Path,
    backend: SocketAddr,
    shutdown: CancellationToken,
) -> Router {
    app_with_registry(
        directory,
        backend,
        shutdown,
        Arc::new(MediaRegistry::default()),
    )
    .await
}

/// Like [`app`], but with a caller-supplied media registry so a test can
/// observe the daemon→web media entries (Stage 0d lifecycle assertions).
async fn app_with_registry(
    directory: &std::path::Path,
    backend: SocketAddr,
    shutdown: CancellationToken,
    media_registry: Arc<MediaRegistry>,
) -> Router {
    router(WebConfig {
        username: "admin".into(),
        password: PASSWORD.into(),
        data_dir: directory.into(),
        secure_cookie: false,
        trusted_proxies: Vec::new(),
        backend: backend.into(),
        shutdown,
        media_registry,
        webrtc: WebRtcConfig {
            enabled: true,
            turn: None,
        },
    })
    .await
    .unwrap()
}

/// Like [`app`], but with a caller-supplied WebRTC switch (the
/// `CRACAMOLE_WEBRTC` environment equivalent) so the disabled path — the
/// browser-side gate, the ignored `?webrtc=1` and the rejected signaling —
/// can be pinned down.
async fn app_with_webrtc(
    directory: &std::path::Path,
    backend: SocketAddr,
    shutdown: CancellationToken,
    webrtc: WebRtcConfig,
) -> Router {
    router(WebConfig {
        username: "admin".into(),
        password: PASSWORD.into(),
        data_dir: directory.into(),
        secure_cookie: false,
        trusted_proxies: Vec::new(),
        backend: backend.into(),
        shutdown,
        media_registry: Arc::new(MediaRegistry::default()),
        webrtc,
    })
    .await
    .unwrap()
}
async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    cookie: Option<&str>,
    origin: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("origin", origin)
        .header("content-type", "application/json")
        .extension(ConnectInfo(
            "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
        ));
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn login(app: &Router) -> String {
    let (status, headers, _) = call(
        app,
        "POST",
        "/api/login",
        Some(json!({"username":"admin","password":PASSWORD})),
        None,
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    cookie.split(';').next().unwrap().into()
}
fn draft() -> Value {
    json!({"name":"Development","protocol":"ssh","params":{"hostname":"configured.example","port":"22","username":"tester","password":"backend-password","private-key":"test-private-key","passphrase":"test-passphrase"}})
}

#[tokio::test]
async fn static_assets_revalidate_but_dynamic_responses_are_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let request = |path: &str, tag: Option<&str>| {
        let mut builder = Request::builder().uri(path);
        if let Some(tag) = tag {
            builder = builder.header("if-none-match", tag);
        }
        builder.body(Body::empty()).unwrap()
    };
    let first = app
        .clone()
        .oneshot(request("/assets/js/main.js", None))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()["cache-control"], "private, no-cache");
    let tag = first.headers()["etag"].to_str().unwrap().to_owned();
    let conditional = app
        .clone()
        .oneshot(request("/assets/js/main.js", Some(&format!("W/{tag}"))))
        .await
        .unwrap();
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(conditional.headers()["etag"], tag.as_str());
    assert!(to_bytes(conditional.into_body(), 1024)
        .await
        .unwrap()
        .is_empty());
    let other = app
        .clone()
        .oneshot(request("/assets/js/state.js", Some(&tag)))
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::OK);
    let index = app.clone().oneshot(request("/", None)).await.unwrap();
    assert_eq!(index.headers()["cache-control"], "no-store");
    let html = String::from_utf8(
        to_bytes(index.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let module = html
        .split_once("src=\"/assets/")
        .unwrap()
        .1
        .split_once("/js/main.js\"")
        .unwrap()
        .0;
    assert_eq!(module.len(), 64);
    assert!(module.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let versioned = format!("/assets/{module}/js/main.js");
    let response = app
        .clone()
        .oneshot(request(&versioned, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(response.headers()["etag"], tag.as_str());
    let missing = format!("/assets/{}/js/main.js", "0".repeat(64));
    assert_eq!(
        app.clone()
            .oneshot(request(&missing, None))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let api = app.oneshot(request("/api/session", None)).await.unwrap();
    assert_eq!(api.headers()["cache-control"], "no-store");
}

#[tokio::test]
async fn web_auth_rejects_bad_credentials_and_cross_origin_and_revokes_logout() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/connections",
            None,
            None,
            "http://localhost"
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let credentials = json!({"username":"admin","password":PASSWORD});
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/login",
            Some(credentials),
            None,
            "https://attacker.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/login",
            Some(json!({"username":"admin","password":"wrong"})),
            None,
            "http://localhost"
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let cookie = login(&app).await;
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/session",
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/logout",
            None,
            Some(&cookie),
            "http://attacker.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/logout",
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/session",
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn web_connection_crud_persists_across_restart_without_returning_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&service).await;
    assert_eq!(
        call(
            &service,
            "POST",
            "/api/connections",
            Some(draft()),
            Some(&cookie),
            "http://foreign.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = connection["id"].as_str().unwrap();
    let path = format!("/api/connections/{id}");
    for secret in ["backend-password", "test-private-key", "test-passphrase"] {
        assert!(!connection.to_string().contains(secret));
    }
    assert_eq!(
        connection["configured_secrets"].as_array().unwrap().len(),
        3
    );
    assert!(connection["params"].get("password").is_none());
    // Same destination (only name/username change): omitted secrets are kept.
    let rename = json!({"name":"Renamed","protocol":"ssh","params":{"hostname":"Configured.Example ","port":"22","username":"other"}});
    let (status, _, kept) = call(
        &service,
        "PUT",
        &path,
        Some(rename),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kept["configured_secrets"].as_array().unwrap().len(), 3);
    let raw: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("connections.json")).unwrap())
            .unwrap();
    assert_eq!(raw[id]["params"]["password"], "backend-password");
    // Changed hostname or port: saved secrets must NOT follow to the new destination.
    let update = json!({"name":"Renamed","protocol":"ssh","params":{"hostname":"changed.example","port":"2222"}});
    assert_eq!(
        call(
            &service,
            "PUT",
            &path,
            Some(update),
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::OK
    );
    let raw: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("connections.json")).unwrap())
            .unwrap();
    for secret in ["password", "private-key", "passphrase"] {
        assert!(
            raw[id]["params"].get(secret).is_none(),
            "{secret} leaked to a changed destination"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join("connections.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    drop(service);
    let restarted = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&restarted).await;
    let (_, _, loaded) = call(
        &restarted,
        "GET",
        &path,
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(loaded["name"], "Renamed");
    assert_eq!(loaded["params"]["hostname"], "changed.example");
    let clear = json!({"name":"Renamed","protocol":"ssh","params":{"hostname":"changed.example","password":"","private-key":"","passphrase":""}});
    let (_, _, cleared) = call(
        &restarted,
        "PUT",
        &path,
        Some(clear),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(cleared["configured_secrets"], json!([]));
    assert_eq!(
        call(
            &restarted,
            "DELETE",
            &path,
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &restarted,
            "GET",
            &path,
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, _, list) = call(
        &restarted,
        "GET",
        "/api/connections",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(list, json!([]));
}

#[tokio::test]
async fn web_connection_validation_rejects_unsupported_protocols_and_oversized_values() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&app).await;
    let invalids = [
        json!({"name":"K8s","protocol":"kubernetes","params":{"hostname":"host"}}),
        json!({"name":"Blank","protocol":"ssh","params":{"hostname":""}}),
        json!({"name":"Port","protocol":"ssh","params":{"hostname":"host","port":"65536"}}),
        // 65537 = MAX_ELEMENT_LEN (65536) + 1: the store bounds parameter
        // values by the protocol parser's element cap.
        json!({"name":"Long","protocol":"ssh","params":{"hostname":"host","password":"x".repeat(65537)}}),
        json!({"name":"Unknown","protocol":"ssh","params":{"hostname":"host","unrecognized-setting":"x"}}),
    ];
    for value in invalids {
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/connections",
                Some(value),
                Some(&cookie),
                "http://localhost"
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn web_vnc_connections_keep_their_password_private_and_reject_foreign_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&service).await;
    let mac = json!({
        "name": "Mac mini",
        "protocol": "vnc",
        "params": {
            "hostname": "mac.local", "port": "5900", "username": "admin",
            "password": "s3cret", "color-depth": "16", "clipboard-encoding": "UTF-8"
        }
    });
    let (status, _, saved) = call(
        &service,
        "POST",
        "/api/connections",
        Some(mac),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert!(status.is_success(), "{saved}");
    assert_eq!(saved["protocol"], "vnc");
    assert_eq!(saved["configured_secrets"], json!(["password"]));
    assert!(saved["params"].get("password").is_none());
    assert!(!saved.to_string().contains("s3cret"));

    for foreign in [
        "server-cert-sha256",
        "ignore-cert",
        "host-key",
        "terminal-type",
    ] {
        let bad = json!({"name":"Mac","protocol":"vnc","params":{"hostname":"h", foreign: "x"}});
        assert_eq!(
            call(
                &service,
                "POST",
                "/api/connections",
                Some(bad),
                Some(&cookie),
                "http://localhost"
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "{foreign} must not be accepted for VNC"
        );
    }
}

#[tokio::test]
async fn web_login_rate_limit_and_corrupt_storage_fail_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    for _ in 0..10 {
        assert_eq!(
            call(
                &service,
                "POST",
                "/api/login",
                Some(json!({"username":"admin","password":"wrong"})),
                None,
                "http://localhost"
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        call(
            &service,
            "POST",
            "/api/login",
            Some(json!({"username":"admin","password":PASSWORD})),
            None,
            "http://localhost"
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    std::fs::write(
        dir.path().join("connections.json"),
        b"corrupt, do not overwrite",
    )
    .unwrap();
    let result = router(WebConfig {
        username: "admin".into(),
        password: PASSWORD.into(),
        data_dir: dir.path().into(),
        secure_cookie: false,
        trusted_proxies: Vec::new(),
        backend: "127.0.0.1:1".parse::<SocketAddr>().unwrap().into(),
        shutdown: CancellationToken::new(),
        media_registry: Arc::new(MediaRegistry::default()),
        webrtc: WebRtcConfig {
            enabled: true,
            turn: None,
        },
    })
    .await;
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(dir.path().join("connections.json")).unwrap(),
        b"corrupt, do not overwrite"
    );
}

struct Spy {
    captured: tokio::sync::mpsc::Sender<Params>,
}

#[tokio::test]
async fn web_trusted_proxy_preserves_independent_login_limits() {
    let dir = tempfile::tempdir().unwrap();
    let service = router(WebConfig {
        username: "admin".into(),
        password: PASSWORD.into(),
        data_dir: dir.path().into(),
        secure_cookie: false,
        trusted_proxies: vec!["127.0.0.1".parse().unwrap()],
        backend: "127.0.0.1:1".parse::<SocketAddr>().unwrap().into(),
        shutdown: CancellationToken::new(),
        media_registry: Arc::new(MediaRegistry::default()),
        webrtc: WebRtcConfig {
            enabled: true,
            turn: None,
        },
    })
    .await
    .unwrap();
    async fn attempt(service: &Router, ip: &str, password: &str) -> StatusCode {
        service
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/login")
                    .header("host", "localhost")
                    .header("origin", "http://localhost")
                    .header("content-type", "application/json")
                    .header("x-real-ip", ip)
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
                    ))
                    .body(Body::from(
                        json!({"username":"admin","password":password}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }
    for _ in 0..10 {
        assert_eq!(
            attempt(&service, "192.0.2.1", "wrong").await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        attempt(&service, "192.0.2.1", PASSWORD).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        attempt(&service, "192.0.2.2", PASSWORD).await,
        StatusCode::OK
    );
    assert_eq!(
        attempt(&service, "192.0.2.2,192.0.2.3", PASSWORD).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn web_identity_probe_requires_auth_origin_and_matching_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    for suffix in ["host-key", "certificate"] {
        assert_eq!(
            call(
                &service,
                "POST",
                &format!("/api/connections/missing/{suffix}"),
                None,
                None,
                "http://localhost"
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    let cookie = login(&service).await;
    let probe = json!({"protocol":"ssh", "hostname":"127.0.0.1", "port":"22"});
    assert_eq!(
        call(
            &service,
            "POST",
            "/api/identity-probe",
            Some(probe.clone()),
            None,
            "http://localhost"
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &service,
            "POST",
            "/api/identity-probe",
            Some(probe),
            Some(&cookie),
            "https://attacker.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    for invalid in [
        json!({"protocol":"telnet", "hostname":"localhost", "port":"23"}),
        json!({"protocol":"ssh", "hostname":"", "port":"22"}),
        json!({"protocol":"ssh", "hostname":"localhost", "port":"65536"}),
        json!({"protocol":"ssh", "hostname":"localhost", "port":"22", "password":"must-not-be-accepted"}),
    ] {
        let status = call(
            &service,
            "POST",
            "/api/identity-probe",
            Some(invalid),
            Some(&cookie),
            "http://localhost",
        )
        .await
        .0;
        assert!(status.is_client_error());
    }
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = connection["id"].as_str().unwrap();
    assert_eq!(
        call(
            &service,
            "POST",
            &format!("/api/connections/{id}/host-key"),
            None,
            Some(&cookie),
            "https://attacker.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &service,
            "POST",
            &format!("/api/connections/{id}/certificate"),
            None,
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn web_terminal_encoding_is_validated_and_preserved_without_affecting_rdp() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&service).await;
    for protocol in ["ssh", "telnet"] {
        for encoding in [
            "UTF-8",
            "Big5",
            "GBK",
            "GB18030",
            "Shift_JIS",
            "EUC-JP",
            "EUC-KR",
        ] {
            let body = json!({"name":"多國文字 😀", "protocol":protocol,
                "params":{"hostname":"example.invalid","character-encoding":encoding}});
            let (status, _, value) = call(
                &service,
                "POST",
                "/api/connections",
                Some(body),
                Some(&cookie),
                "http://localhost",
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(value["params"]["character-encoding"], encoding);
        }
    }
    let bad = json!({"name":"bad", "protocol":"ssh", "params":{"hostname":"h","character-encoding":"UTF-16LE"}});
    let (status, _, error) = call(
        &service,
        "POST",
        "/api/connections",
        Some(bad),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["field"], "character-encoding");
    let rdp = json!({"name":"RDP", "protocol":"rdp", "params":{"hostname":"h","character-encoding":"Big5"}});
    assert_eq!(
        call(
            &service,
            "POST",
            "/api/connections",
            Some(rdp),
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}
impl ProtocolPlugin for Spy {
    fn name(&self) -> &'static str {
        "ssh"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &[
            "hostname",
            "port",
            "username",
            "password",
            "private-key",
            "passphrase",
        ]
    }
    fn run(&self, mut ctx: SessionCtx, params: Params) -> BoxFuture<Result<(), SessionError>> {
        let captured = self.captured.clone();
        Box::pin(async move {
            captured.send(params).await.unwrap();
            ctx.tx
                .send(Instruction::new("size", ["0", "320", "160"]))
                .await?;
            if ctx.tx.caps().binary_frames {
                // Binary-channel client: the band goes out as one frame.
                let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
                data.extend(std::iter::repeat_n(0xABu8, 64));
                ctx.tx
                    .send_frame(BinaryFrame {
                        stream: 0,
                        x: 0,
                        y: 0,
                        mime: Mime::Png,
                        data,
                    })
                    .await?;
            }
            ctx.tx.sync().await?;
            while let Some(event) = ctx.events.recv().await {
                if let InputEvent::Key { keysym, .. } = event {
                    ctx.tx
                        .send(Instruction::new("log", [keysym.to_string()]))
                        .await?;
                }
            }
            Ok(())
        })
    }
}

/// A plugin that reports the client capabilities the daemon negotiated, as a
/// `log` instruction. Lets a web-tunnel test assert what the backend saw for
/// a given `?webrtc=1` / `?binary=1` query.
struct CapsSpy;
impl ProtocolPlugin for CapsSpy {
    fn name(&self) -> &'static str {
        "ssh"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &["hostname", "port"]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        Box::pin(async move {
            let caps = ctx.tx.caps();
            ctx.tx
                .send(Instruction::new(
                    "log",
                    [
                        format!("webrtc={}", caps.webrtc),
                        format!("binary={}", caps.binary_frames),
                        format!("vscale={}", caps.vscale),
                        format!("bwcap={}", caps.bwcap),
                        format!("media={}", ctx.tx.has_media()),
                    ],
                ))
                .await?;
            ctx.tx.sync().await?;
            while let Some(_event) = ctx.events.recv().await {}
            Ok(())
        })
    }
}

/// Like [`CapsSpy`], but registered under the VNC protocol name: the web
/// tunnel gates `?webrtc=1` for VNC connections at the protocol level, so a
/// test can assert the daemon saw the classic path even for an opt-in query.
struct VncCapsSpy;
impl ProtocolPlugin for VncCapsSpy {
    fn name(&self) -> &'static str {
        "vnc"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &["hostname", "port"]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        Box::pin(async move {
            let caps = ctx.tx.caps();
            ctx.tx
                .send(Instruction::new(
                    "log",
                    [
                        format!("webrtc={}", caps.webrtc),
                        format!("binary={}", caps.binary_frames),
                        format!("vscale={}", caps.vscale),
                        format!("bwcap={}", caps.bwcap),
                        format!("media={}", ctx.tx.has_media()),
                    ],
                ))
                .await?;
            ctx.tx.sync().await?;
            while let Some(_event) = ctx.events.recv().await {}
            Ok(())
        })
    }
}

/// A VNC plugin for the web-tunnel bandwidth-cap tests: reports the
/// negotiated capabilities, then streams `size` → one binary frame → `sync`
/// in that order (the binary frame only for a client that announced the
/// channel, so a text-only session gets the same control flow without it).
/// Every input/control event that arrives — a `bwcap` toggle, a key, a
/// mouse move — is echoed back as a `log` instruction, so the test observes
/// exactly what the daemon did with it. When the session is torn down (the
/// client's `disconnect` or a closed socket) the event loop ends and the
/// plugin signals `done`, proving the cancellation reached the backend.
struct VncFlowSpy {
    done: tokio::sync::mpsc::UnboundedSender<String>,
}
impl ProtocolPlugin for VncFlowSpy {
    fn name(&self) -> &'static str {
        "vnc"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &["hostname", "port"]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        let done = self.done.clone();
        Box::pin(async move {
            let caps = ctx.tx.caps();
            ctx.tx
                .send(Instruction::new(
                    "log",
                    [
                        format!("webrtc={}", caps.webrtc),
                        format!("binary={}", caps.binary_frames),
                        format!("vscale={}", caps.vscale),
                        format!("bwcap={}", caps.bwcap),
                        format!("media={}", ctx.tx.has_media()),
                    ],
                ))
                .await?;
            ctx.tx
                .send(Instruction::new("size", ["0", "320", "160"]))
                .await?;
            if caps.binary_frames {
                // A PNG signature plus filler: one binary frame, small
                // enough to clear any shaped window without waiting.
                let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
                data.extend(std::iter::repeat_n(0xABu8, 64));
                ctx.tx
                    .send_frame(BinaryFrame {
                        stream: 0,
                        x: 0,
                        y: 0,
                        mime: Mime::Png,
                        data,
                    })
                    .await?;
            }
            ctx.tx.sync().await?;
            while let Some(event) = ctx.events.recv().await {
                let label = match event {
                    InputEvent::Bandwidth { enabled } => format!("bandwidth={enabled}"),
                    InputEvent::Key { keysym, pressed } => format!("key={keysym}:{pressed}"),
                    InputEvent::Mouse { x, y, mask } => format!("mouse={x},{y},{mask}"),
                    _ => "other".to_string(),
                };
                ctx.tx.send(Instruction::new("log", [label])).await?;
            }
            let _ = done.send("closed".to_string());
            Ok(())
        })
    }
}

/// A plugin that paints one oversized band (larger than the bridge's
/// tungstenite write buffer) so the binary path is exercised past any
/// 128 KiB buffering threshold.
struct BigBand {
    band_bytes: usize,
}
impl ProtocolPlugin for BigBand {
    fn name(&self) -> &'static str {
        "ssh"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &["hostname", "port"]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        let band_bytes = self.band_bytes;
        Box::pin(async move {
            ctx.tx
                .send(Instruction::new("size", ["0", "320", "160"]))
                .await?;
            // A PNG signature plus `band_bytes` of filler: one binary frame.
            let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            data.resize(8 + band_bytes, 0xCD);
            ctx.tx
                .send_frame(BinaryFrame {
                    stream: 0,
                    x: 0,
                    y: 0,
                    mime: Mime::Png,
                    data,
                })
                .await?;
            ctx.tx.sync().await?;
            while ctx.events.recv().await.is_some() {}
            Ok(())
        })
    }
}

#[tokio::test]
async fn web_tunnel_auth_origin_server_owned_parameters_ping_and_logout() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (captured, mut capture) = tokio::sync::mpsc::channel(2);
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(Spy { captured })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?hostname=attacker.example&password=attacker-value",
        connection["id"].as_str().unwrap()
    );
    let request = |origin: &str, cookie: &str| {
        let mut r = url.as_str().into_client_request().unwrap();
        r.headers_mut().insert("origin", origin.parse().unwrap());
        r.headers_mut().insert("cookie", cookie.parse().unwrap());
        r.headers_mut()
            .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
        r
    };
    assert!(connect_async(request("http://attacker.invalid", &cookie))
        .await
        .is_err());
    assert!(connect_async(request(
        &format!("http://{web}"),
        "cracamole_session=invalid"
    ))
    .await
    .is_err());
    let (mut socket, response) = connect_async(request(&format!("http://{web}"), &cookie))
        .await
        .unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "guacamole");
    let actual = tokio::time::timeout(Duration::from_secs(2), capture.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.get("hostname"), Some("configured.example"));
    assert_eq!(actual.get("password"), Some("backend-password"));
    let mut parser = Parser::new();
    let mut seen_uuid = false;
    let mut seen_size = false;
    while !seen_size {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            parser.feed(text.as_bytes()).unwrap();
            while let Some(i) = parser.next_instruction() {
                if i.opcode.is_empty() {
                    seen_uuid = true
                }
                if i.opcode == "size" {
                    seen_size = true
                }
            }
        }
    }
    assert!(seen_uuid);
    socket
        .send(Message::Text("0.,4.ping,3.123;".into()))
        .await
        .unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            parser.feed(text.as_bytes()).unwrap();
            let mut pong = false;
            while let Some(i) = parser.next_instruction() {
                pong |= i.opcode.is_empty() && i.args == ["ping", "123"];
            }
            if pong {
                break;
            }
        }
    }
    call(
        &service,
        "POST",
        "/api/logout",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap();
    let Some(Ok(Message::Close(Some(frame)))) = closed else {
        panic!("logout must send an explicit normal WebSocket close: {closed:?}");
    };
    assert_eq!(u16::from(frame.code), 1000);
    shutdown.cancel();
}

#[tokio::test]
async fn web_tunnel_binary_frame_channel() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (captured, _capture) = tokio::sync::mpsc::channel(2);
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(Spy { captured })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    // `?binary=1` opts the session into the binary frame channel.
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?binary=1&width=320&height=160",
        connection["id"].as_str().unwrap()
    );
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut socket, _response) = connect_async(request).await.unwrap();

    // Text controls (uuid, size) still arrive as text; the band arrives as
    // one WebSocket binary message; no img/blob/end for a binary client.
    let mut parser = Parser::new();
    let mut seen_uuid = false;
    let mut seen_size = false;
    let mut frame: Option<Vec<u8>> = None;
    while !(seen_uuid && seen_size && frame.is_some()) {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match message {
            Message::Binary(payload) => frame = Some(payload.to_vec()),
            Message::Text(text) => {
                parser.feed(text.as_bytes()).unwrap();
                while let Some(i) = parser.next_instruction() {
                    if i.opcode.is_empty() {
                        seen_uuid = true
                    }
                    if i.opcode == "size" {
                        seen_size = true
                    }
                    assert_ne!(i.opcode, "img", "binary client must not get img");
                    assert_ne!(i.opcode, "blob", "binary client must not get blob");
                }
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    // The payload is the frame header plus the raw bytes Spy encoded —
    // no base64, no instruction framing.
    let decoded = BinaryFrame::decode(&frame.unwrap()).unwrap();
    assert_eq!(decoded.stream, 0);
    assert_eq!(decoded.x, 0);
    assert_eq!(decoded.y, 0);
    assert_eq!(decoded.mime, Mime::Png);
    assert_eq!(decoded.data.len(), 72);
    assert_eq!(
        &decoded.data[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
    assert!(decoded.data[8..].iter().all(|&b| b == 0xAB));

    // The browser→server direction still rejects binary messages (unchanged):
    // the tunnel tears down. Control text still in flight (e.g. the sync)
    // may arrive first; only close/EOF/error ends the tunnel.
    socket
        .send(Message::Binary(vec![0u8; 4].into()))
        .await
        .unwrap();
    let torn_down = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Close(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        true // stream ended without a close frame
    })
    .await
    .unwrap_or(false);
    assert!(
        torn_down,
        "tunnel must tear down on a browser binary message"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn web_tunnel_webrtc_capability_reaches_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(CapsSpy)),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    // `?webrtc=1` opts the session into the H.264 WebRTC media path.
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?webrtc=1&width=320&height=160",
        connection["id"].as_str().unwrap()
    );
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut socket, _response) = connect_async(request).await.unwrap();

    // The daemon-side plugin reports the capabilities it negotiated. The
    // tunnel turned `?webrtc=1` into the `webrtc` handshake instruction, so
    // the backend saw `webrtc=true`; `binary` stayed off (a separate query);
    // and `media=false` because this test's backend is a plain TCP daemon
    // with no in-process media channel (Stage 0c wires the channel only for
    // the in-process `BackendLink::Memory` front end, and even there it is
    // `None` until Stage 0d connects the `RtcSession`).
    let mut parser = Parser::new();
    let mut log: Option<Vec<String>> = None;
    while log.is_none() {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            parser.feed(text.as_bytes()).unwrap();
            while let Some(i) = parser.next_instruction() {
                if i.opcode == "log" {
                    log = Some(i.args);
                }
            }
        }
    }
    assert_eq!(
        log.unwrap(),
        [
            "webrtc=true",
            "binary=false",
            "vscale=false",
            "bwcap=false",
            "media=false"
        ]
    );
    shutdown.cancel();
}

/// Stage 0d: the signaling endpoint's security and lifecycle gates. The happy
/// path (a valid offer answered with an `m=video` SDP) is exercised at the
/// [`RtcSession`] level by the loopback test, where a real webrtc-rs offer is
/// answered; here the endpoint's HTTP-level gates are pinned down. The auth +
/// same-origin gate is identical to the tunnel's (AGENTS.md: neither may be
/// bypassed), plus connection lookup and the requirement that a `?webrtc=1`
/// tunnel be open before a session is negotiated — so signaling can never
/// create an [`cracamole_web::media::MediaEntry`] (and its UDP/ICE/DTLS
/// resources) that no tunnel-close would ever clean up.
#[tokio::test]
async fn web_webrtc_signaling_endpoint_gates() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let service = app(dir.path(), "127.0.0.1:9".parse().unwrap(), shutdown.clone()).await;
    let cookie = login(&service).await;
    // A real connection to signal against.
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = connection["id"].as_str().unwrap().to_string();
    // The body is extracted before the handler runs (axum), so every request
    // carries a well-formed `{"sdp": ...}`; the gates below all reject before
    // the SDP is ever parsed, so its content is irrelevant here.
    let body = json!({"sdp": "not-a-real-sdp"});

    // 401: no cookie — the auth gate rejects before anything else.
    let (status, _, _) = call(
        &service,
        "POST",
        &format!("/api/connections/{id}/webrtc"),
        Some(body.clone()),
        None,
        "http://localhost",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "signaling without a session must be 401"
    );

    // 403: a valid session cookie but a foreign Origin — the same-origin gate
    // rejects (the tunnel enforces the identical gate).
    let (status, _, _) = call(
        &service,
        "POST",
        &format!("/api/connections/{id}/webrtc"),
        Some(body.clone()),
        Some(&cookie),
        "http://evil.example",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "signaling from a foreign origin must be 403"
    );

    // 404: an authenticated, same-origin request for a connection that does
    // not exist.
    let (status, _, _) = call(
        &service,
        "POST",
        "/api/connections/does-not-exist/webrtc",
        Some(body.clone()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "signaling an unknown connection must be 404"
    );

    // 409: the connection exists but no `?webrtc=1` tunnel has opened, so no
    // media entry exists yet.
    let (status, _, _) = call(
        &service,
        "POST",
        &format!("/api/connections/{id}/webrtc"),
        Some(body.clone()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "signaling without an open webrtc tunnel must be 409"
    );

    shutdown.cancel();
}

/// Protocol-level gate (VNC direct WebSocket): a VNC tunnel opened with
/// `?webrtc=1` — from a stale or saved client — stays on the classic display
/// path. The daemon must see `webrtc=false` and no media channel, exactly
/// like a plain classic tunnel.
#[tokio::test]
async fn web_tunnel_vnc_webrtc_opt_in_is_gated_to_classic() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(VncCapsSpy)),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    // A stale client still opts the VNC tunnel into the media path.
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?webrtc=1&width=320&height=160",
        connection["id"].as_str().unwrap()
    );
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut socket, _response) = connect_async(request).await.unwrap();

    let mut parser = Parser::new();
    let mut log: Option<Vec<String>> = None;
    while log.is_none() {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            parser.feed(text.as_bytes()).unwrap();
            while let Some(i) = parser.next_instruction() {
                if i.opcode == "log" {
                    log = Some(i.args);
                }
            }
        }
    }
    // The protocol gate stripped `?webrtc=1`: the daemon negotiated the
    // classic path (webrtc=false, no media channel) — and `binary` (absent
    // from the query) stayed off independently.
    assert_eq!(
        log.unwrap(),
        [
            "webrtc=false",
            "binary=false",
            "vscale=false",
            "bwcap=false",
            "media=false"
        ]
    );
    shutdown.cancel();
}

/// The WebSocket stream a flow-tunnel test client holds (the `ws://`
/// connect yields a plain TCP stream under tokio-tungstenite's own
/// `MaybeTlsStream` wrapper, which is the tokio-native one — not the
/// std-`Read`/`Write` `tungstenite::stream::MaybeTlsStream`).
type FlowSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One unit observed on the browser side of a flow tunnel, in stream
/// order: a text instruction, a binary image frame or the closing frame.
/// (`FlowReader::next` panics on an unexpected end of stream, so there is
/// no separate EOF unit.)
#[derive(Debug)]
enum FlowUnit {
    Text(Instruction),
    Binary(BinaryFrame),
    Close(u16),
}

/// Parse the browser side of one flow tunnel: text instructions and binary
/// frames in stream order, each read bounded like the existing tunnel
/// tests. A text message may carry several completed instructions; a
/// binary message is exactly one frame.
struct FlowReader {
    socket: FlowSocket,
    parser: Parser,
}
impl FlowReader {
    fn new(socket: FlowSocket) -> Self {
        Self {
            socket,
            parser: Parser::new(),
        }
    }

    /// The units carried by the next WebSocket message.
    async fn next(&mut self) -> Vec<FlowUnit> {
        let message = tokio::time::timeout(Duration::from_secs(2), self.socket.next())
            .await
            .expect("flow reader: timed out waiting for the tunnel")
            .expect("flow reader: stream ended without a close frame")
            .expect("flow reader: socket error");
        match message {
            Message::Binary(payload) => {
                vec![FlowUnit::Binary(BinaryFrame::decode(&payload).unwrap())]
            }
            Message::Text(text) => {
                self.parser.feed(text.as_bytes()).unwrap();
                let mut units = Vec::new();
                while let Some(instruction) = self.parser.next_instruction() {
                    units.push(FlowUnit::Text(instruction));
                }
                units
            }
            Message::Close(frame) => {
                vec![FlowUnit::Close(
                    frame.map(|f| u16::from(f.code)).unwrap_or(1000),
                )]
            }
            // The server never pings/pongs or sends raw frames in these
            // flows; tungstenite answers pings itself. None carries a test
            // unit.
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Vec::new(),
        }
    }
}

/// Open one authenticated web tunnel WebSocket with the given query.
async fn open_flow_tunnel(cookie: &str, web: SocketAddr, id: &str, query: &str) -> FlowSocket {
    let url = format!("ws://{web}/api/connections/{id}/tunnel?{query}");
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (socket, _response) = connect_async(request).await.unwrap();
    socket
}

/// Encode one browser control instruction as a WebSocket text message.
fn flow_text(ins: Instruction) -> Message {
    Message::Text(String::from_utf8(ins.encode()).unwrap().into())
}

/// Read until the daemon's caps `log` arrives and assert its arguments.
async fn assert_flow_caps(reader: &mut FlowReader, expected: [&str; 5]) {
    loop {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) if i.opcode == "log" => {
                    assert_eq!(i.args, expected);
                    return;
                }
                FlowUnit::Text(_) => {}
                other => panic!("unexpected unit before the caps log: {other:?}"),
            }
        }
    }
}

/// Tear one flow tunnel down cleanly: the browser sends `disconnect`, the
/// bridge forwards it and closes with 1000; any trailing control text still
/// in flight is tolerated.
async fn close_flow(reader: &mut FlowReader) {
    reader
        .socket
        .send(flow_text(Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        )))
        .await
        .unwrap();
    loop {
        for unit in reader.next().await {
            if let FlowUnit::Close(code) = unit {
                assert_eq!(code, 1000, "a clean disconnect closes with 1000");
                return;
            }
        }
    }
}

/// Send one browser control instruction, then collect the daemon's `log`
/// echoes until the one labelled `want` arrives. The invalid-token cases
/// send a follow-up valid control so the wait stays bounded and positive:
/// a log that should NOT exist would appear before `want` and fail the
/// caller's equality check.
async fn expect_log(reader: &mut FlowReader, want: &str) -> Vec<String> {
    let mut logs = Vec::new();
    loop {
        for unit in reader.next().await {
            if let FlowUnit::Text(i) = unit {
                if i.opcode == "log" {
                    let label = i.args.first().cloned().unwrap_or_default();
                    logs.push(label.clone());
                    if label == want {
                        return logs;
                    }
                }
            }
        }
    }
}

/// The bandwidth-cap capability is negotiated only when the browser
/// selected BOTH the binary image channel AND VNC: `?bwcap=1` alone (text
/// channel) and `?binary=1` alone stay unadvertised, and an SSH connection
/// carrying both flags never sees the instruction either. The handshake
/// gate and the gateway's egress shaper enforce the exact same condition.
#[tokio::test]
async fn web_tunnel_vnc_bwcap_negotiation_requires_the_binary_channel() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(
            guacd::Registry::new()
                .with(VncFlowSpy { done: done_tx })
                .with(CapsSpy),
        ),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, vnc) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let (_, _, ssh) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let vnc_id = vnc["id"].as_str().unwrap();
    let ssh_id = ssh["id"].as_str().unwrap();

    // VNC + binary + bwcap: the capability is advertised.
    let mut reader = FlowReader::new(
        open_flow_tunnel(
            &cookie,
            web,
            vnc_id,
            "binary=1&bwcap=1&width=320&height=160",
        )
        .await,
    );
    assert_flow_caps(
        &mut reader,
        [
            "webrtc=false",
            "binary=true",
            "vscale=false",
            "bwcap=true",
            "media=false",
        ],
    )
    .await;
    close_flow(&mut reader).await;

    // VNC + bwcap but the text channel: NOT advertised — the reserved
    // unshaped text path cannot receive a valid toggle.
    let mut reader = FlowReader::new(
        open_flow_tunnel(&cookie, web, vnc_id, "bwcap=1&width=320&height=160").await,
    );
    assert_flow_caps(
        &mut reader,
        [
            "webrtc=false",
            "binary=false",
            "vscale=false",
            "bwcap=false",
            "media=false",
        ],
    )
    .await;
    close_flow(&mut reader).await;

    // VNC + binary but no bwcap: unadvertised.
    let mut reader = FlowReader::new(
        open_flow_tunnel(&cookie, web, vnc_id, "binary=1&width=320&height=160").await,
    );
    assert_flow_caps(
        &mut reader,
        [
            "webrtc=false",
            "binary=true",
            "vscale=false",
            "bwcap=false",
            "media=false",
        ],
    )
    .await;
    close_flow(&mut reader).await;

    // SSH carrying both flags: the VNC-only gate holds — no instruction,
    // so an SSH session can never shape or receive a toggle.
    let mut reader = FlowReader::new(
        open_flow_tunnel(
            &cookie,
            web,
            ssh_id,
            "binary=1&bwcap=1&width=320&height=160",
        )
        .await,
    );
    assert_flow_caps(
        &mut reader,
        [
            "webrtc=false",
            "binary=true",
            "vscale=false",
            "bwcap=false",
            "media=false",
        ],
    )
    .await;
    close_flow(&mut reader).await;

    shutdown.cancel();
}

/// The bandwidth-cap binary tunnel end to end: the image arrives as one
/// WebSocket binary frame in `size` → frame → `sync` order, the `bwcap`
/// toggles reach the daemon (and an invalid token is ignored by both
/// sides), input events are forwarded, and `disconnect` cancels the backend
/// session — the plugin's event loop ends — with a normal 1000 close.
#[tokio::test]
async fn web_tunnel_vnc_bwcap_binary_image_toggles_input_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(VncFlowSpy { done: done_tx })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let id = connection["id"].as_str().unwrap();
    let mut reader = FlowReader::new(
        open_flow_tunnel(&cookie, web, id, "binary=1&bwcap=1&width=320&height=160").await,
    );

    // The opening sequence: uuid, caps log, size, one binary frame, sync —
    // in exactly that order (the frame is the binary image channel).
    let mut order: Vec<String> = Vec::new();
    let mut frame: Option<BinaryFrame> = None;
    while !order.iter().any(|o| o == "sync") {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) => order.push(if i.opcode.is_empty() {
                    "uuid".to_string()
                } else {
                    i.opcode.clone()
                }),
                FlowUnit::Binary(f) => {
                    frame = Some(f);
                    order.push("frame".to_string());
                }
                other => panic!("tunnel ended before the opening sequence: {other:?}"),
            }
        }
    }
    assert_eq!(order, ["uuid", "log", "size", "frame", "sync"]);
    let frame = frame.unwrap();
    assert_eq!(frame.stream, 0);
    assert_eq!(frame.x, 0);
    assert_eq!(frame.y, 0);
    assert_eq!(frame.mime, Mime::Png);
    assert_eq!(
        &frame.data[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
    assert!(frame.data[8..].iter().all(|&b| b == 0xAB));

    // The toggles reach the daemon: `on` then `off`, each echoed back.
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["on"])))
        .await
        .unwrap();
    assert_eq!(
        expect_log(&mut reader, "bandwidth=true").await,
        ["bandwidth=true"]
    );
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["off"])))
        .await
        .unwrap();
    assert_eq!(
        expect_log(&mut reader, "bandwidth=false").await,
        ["bandwidth=false"]
    );

    // An invalid token is ignored by both sides: sending it then a valid
    // `on` yields exactly one bandwidth log — the invalid one produced
    // none (it would appear before `want` otherwise).
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["maybe"])))
        .await
        .unwrap();
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["on"])))
        .await
        .unwrap();
    assert_eq!(
        expect_log(&mut reader, "bandwidth=true").await,
        ["bandwidth=true"]
    );

    // Input events are forwarded: a key and a mouse move.
    reader
        .socket
        .send(flow_text(Instruction::new("key", ["97", "1"])))
        .await
        .unwrap();
    assert_eq!(
        expect_log(&mut reader, "key=97:true").await,
        ["key=97:true"]
    );
    reader
        .socket
        .send(flow_text(Instruction::new("mouse", ["10", "20", "1"])))
        .await
        .unwrap();
    assert_eq!(
        expect_log(&mut reader, "mouse=10,20,1").await,
        ["mouse=10,20,1"]
    );

    // Cancellation: `disconnect` reaches the backend (the plugin's event
    // loop ends and signals `done`) and the tunnel closes with 1000.
    reader
        .socket
        .send(flow_text(Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        )))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
        .await
        .expect("the backend session must be cancelled by disconnect")
        .expect("the plugin must signal its teardown");
    assert_eq!(closed, "closed");
    close_flow(&mut reader).await;

    shutdown.cancel();
}

/// Negotiation effectiveness boundary: a session that did NOT negotiate
/// `bwcap` (here a VNC binary tunnel without `?bwcap=1`, so the gateway built
/// no egress shaper) drops a `bwcap` control — it is neither forwarded to the
/// backend nor effective at the gateway. The test sends `bwcap on` (dropped)
/// then a `key` (forwarded); the daemon logs only the key, proving the
/// `bwcap` never reached it. A legacy client never sends `bwcap` at all and is
/// byte-for-byte unchanged (covered by the existing tunnel tests).
#[tokio::test]
async fn web_tunnel_vnc_bwcap_control_is_dropped_when_not_negotiated() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (done_tx, _done_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(VncFlowSpy { done: done_tx })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let id = connection["id"].as_str().unwrap();
    // `?binary=1` without `?bwcap=1`: a binary VNC tunnel, but NOT a
    // negotiated bwcap saver — the gateway builds no egress shaper.
    let mut reader =
        FlowReader::new(open_flow_tunnel(&cookie, web, id, "binary=1&width=320&height=160").await);
    // Consume the opening sequence (uuid, caps log, size, frame, sync).
    while {
        let mut saw_sync = false;
        for unit in reader.next().await {
            if let FlowUnit::Text(i) = unit {
                saw_sync |= i.opcode == "sync";
            }
        }
        !saw_sync
    } {}
    // A `bwcap on` on a non-negotiated session must be dropped, then a key
    // (forwarded) proves the tunnel is otherwise live.
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["on"])))
        .await
        .unwrap();
    reader
        .socket
        .send(flow_text(Instruction::new("key", ["97", "1"])))
        .await
        .unwrap();
    let logs = expect_log(&mut reader, "key=97:true").await;
    assert_eq!(
        logs,
        ["key=97:true"],
        "a non-negotiated bwcap control must be dropped, not forwarded to the backend"
    );
    close_flow(&mut reader).await;
    shutdown.cancel();
}

/// Protocol-level gate (VNC direct WebSocket): the signaling endpoint
/// rejects a VNC connection outright — no media entry, no RtcSession — even
/// though the site-wide switch is on and the connection exists.
#[tokio::test]
async fn web_webrtc_signaling_rejects_vnc_connections() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    // The default app fixture has the site-wide switch ON, so only the
    // protocol gate can produce the rejection.
    let service = app(dir.path(), "127.0.0.1:9".parse().unwrap(), shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = connection["id"].as_str().unwrap();
    let (status, _, body) = call(
        &service,
        "POST",
        &format!("/api/connections/{id}/webrtc"),
        Some(json!({"sdp": "not-a-real-sdp"})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "VNC signaling must be rejected at the protocol gate: {body}"
    );
    shutdown.cancel();
}

/// The server-side WebRTC switch (`CRACAMOLE_WEBRTC`) reaches the browser
/// through `GET /api/session`: the flag is `true` by default and `false`
/// only when the operator disabled it. The browser reads it once at boot and
/// resolves it per session (web/js/session/webrtc-gate.js).
#[tokio::test]
async fn web_session_endpoint_reports_the_webrtc_flag() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let enabled = app(dir.path(), "127.0.0.1:9".parse().unwrap(), shutdown.clone()).await;
    let cookie = login(&enabled).await;
    let (status, _, body) = call(
        &enabled,
        "GET",
        "/api/session",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"authenticated": true, "webrtc": true}));
    shutdown.cancel();

    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let disabled = app_with_webrtc(
        dir.path(),
        "127.0.0.1:9".parse().unwrap(),
        shutdown.clone(),
        WebRtcConfig {
            enabled: false,
            turn: None,
        },
    )
    .await;
    let cookie = login(&disabled).await;
    let (status, _, body) = call(
        &disabled,
        "GET",
        "/api/session",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"authenticated": true, "webrtc": false}));
    shutdown.cancel();
}

/// With the server-side switch off, a `?webrtc=1` tunnel is ignored: the
/// daemon never sees the `webrtc` handshake instruction and the session runs
/// on the classic display path — a stale client gets a working screen, never
/// a black one. (The media channel is absent for a second reason here: this
/// test's backend is a plain TCP daemon, as in the enabled-path twin.)
#[tokio::test]
async fn web_tunnel_ignores_webrtc_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(CapsSpy)),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app_with_webrtc(
        dir.path(),
        address,
        shutdown.clone(),
        WebRtcConfig {
            enabled: false,
            turn: None,
        },
    )
    .await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    // The client still asks for WebRTC — the server must ignore the request.
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?webrtc=1&width=320&height=160",
        connection["id"].as_str().unwrap()
    );
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut socket, _response) = connect_async(request).await.unwrap();

    let mut parser = Parser::new();
    let mut log: Option<Vec<String>> = None;
    while log.is_none() {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            parser.feed(text.as_bytes()).unwrap();
            while let Some(i) = parser.next_instruction() {
                if i.opcode == "log" {
                    log = Some(i.args);
                }
            }
        }
    }
    assert_eq!(
        log.unwrap(),
        [
            "webrtc=false",
            "binary=false",
            "vscale=false",
            "bwcap=false",
            "media=false",
        ],
        "the disabled switch must drop the webrtc handshake instruction"
    );
    shutdown.cancel();
}

/// With the server-side switch off, the signaling endpoint rejects even an
/// authenticated, same-origin offer (403) — before any media entry or peer
/// connection is created. A stale browser's own fallback reopens the session
/// on the classic path, so the rejection is clean, not a black screen.
#[tokio::test]
async fn web_webrtc_signaling_disabled_server_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let service = app_with_webrtc(
        dir.path(),
        "127.0.0.1:9".parse().unwrap(),
        shutdown.clone(),
        WebRtcConfig {
            enabled: false,
            turn: None,
        },
    )
    .await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = connection["id"].as_str().unwrap();
    let (status, _, _) = call(
        &service,
        "POST",
        &format!("/api/connections/{id}/webrtc"),
        Some(json!({"sdp": "not-a-real-sdp"})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "signaling against a disabled server must be 403"
    );
    shutdown.cancel();
}

/// Stage 0d lifecycle (unit level): the media entry's `shutdown` — what the
/// tunnel runs when it closes — closes the sender session (releasing
/// ICE/DTLS/UDP), clears the session slot and drops the daemon→web receiver.
/// The dispatch's observable criteria: the daemon's next `send_media` reports
/// `Closed` (H.264 encoding stops), and the session `Arc` is released (the
/// entry took and closed it), observed here with `Arc::strong_count`.
#[tokio::test]
async fn media_entry_shutdown_stops_media_and_closes_session() {
    let registry = MediaRegistry::default();
    let entry = registry.get_or_create("conn-1");

    // A real sender session, as the signaling endpoint would store. The test
    // holds the only Arc until the entry slot takes a clone.
    let session = Arc::new(cracamole_web::rtc::RtcSession::new(None).await.unwrap());
    assert_eq!(Arc::strong_count(&session), 1, "test holds the only Arc");
    entry
        .store_rtc(Arc::clone(&session))
        .expect("first store must succeed");
    assert_eq!(Arc::strong_count(&session), 2, "entry slot holds an Arc");
    assert!(entry.rtc().is_some());

    // The daemon→web receiver delivers while attached.
    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(8);
    entry.attach_rx(rx);
    assert!(tx.send(bytes::Bytes::from(vec![0u8; 4])).await.is_ok());

    // Tunnel close: shutdown.
    entry.shutdown().await;

    // close() ran and the entry released its Arc: only the test's remains.
    assert_eq!(
        Arc::strong_count(&session),
        1,
        "shutdown must release the session Arc (close ran)"
    );
    assert!(
        entry.rtc().is_none(),
        "shutdown must clear the session slot"
    );
    // The daemon's next send_media reports Closed: no receiver remains, so
    // H.264 encoding stops (AGENTS.md lifecycle requirement).
    assert!(
        tx.send(bytes::Bytes::from(vec![0u8; 4])).await.is_err(),
        "send_media must report Closed once the tunnel drops the receiver"
    );
}

/// Stage 0d lifecycle (tunnel level): opening a `?webrtc=1` tunnel registers a
/// media entry under the connection id; closing the tunnel removes it from the
/// registry (and runs the entry's shutdown), so the registry no longer holds
/// it and a later signal finds no entry.
#[tokio::test]
async fn webrtc_tunnel_close_removes_the_media_entry() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(CapsSpy)),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let registry = Arc::new(MediaRegistry::default());
    let service =
        app_with_registry(dir.path(), address, shutdown.clone(), Arc::clone(&registry)).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = connection["id"].as_str().unwrap().to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });

    // Open the tunnel with `?webrtc=1`: the upgrade registers the media entry
    // before the WebSocket handshake completes.
    let url = format!("ws://{web}/api/connections/{id}/tunnel?webrtc=1&width=320&height=240");
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let mut duplicate = url.as_str().into_client_request().unwrap();
    for name in ["origin", "cookie", "sec-websocket-protocol"] {
        duplicate
            .headers_mut()
            .insert(name, request.headers()[name].clone());
    }
    let (mut first, _) = connect_async(duplicate).await.unwrap();
    let (mut second, _) = connect_async(request).await.unwrap();
    let first_id = read_media_tunnel_id(&mut first).await;
    let second_id = read_media_tunnel_id(&mut second).await;
    assert_ne!(first_id, second_id);
    let token = cookie.split_once('=').unwrap().1;
    let key = |tunnel: &str| format!("{}:{id}{}:{tunnel}{token}", id.len(), tunnel.len());
    let first_key = key(&first_id);
    let second_key = key(&second_id);
    assert!(registry.get(&first_key).is_some());
    assert!(registry.get(&second_key).is_some());
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.get(&first_key).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(registry.get(&second_key).is_some());
    drop(second);
    shutdown.cancel();
}

async fn read_media_tunnel_id<S>(socket: &mut S) -> String
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut parser = guac_protocol::Parser::new();
    parser.feed(message.to_text().unwrap().as_bytes()).unwrap();
    let instruction = parser.next_instruction().unwrap();
    assert_eq!(instruction.opcode, "");
    instruction.args.into_iter().next().unwrap()
}

/// A do-nothing peer connection handler: the signaling test only needs the
/// peer connection to exist long enough to produce an offer (the endpoint
/// answers it; no media flows and no connection state matters here).
struct NoopHandler;

#[async_trait::async_trait]
impl PeerConnectionEventHandler for NoopHandler {
    async fn on_ice_gathering_state_change(&self, _state: RTCIceGatheringState) {}
    async fn on_connection_state_change(&self, _state: RTCPeerConnectionState) {}
    async fn on_track(&self, _track: Arc<dyn TrackRemote>) {}
}

/// The H.264 codec configuration [`cracamole_web::rtc::RtcSession`]
/// registers, mirrored by the signaling test's offerer so the answer's
/// m-line is the unambiguous H.264 one (same parameters as
/// `rtc_loopback.rs`).
fn signaling_offer_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 102,
    }
}

/// Stage 0d: the signaling endpoint's happy path over real HTTP — a genuine
/// webrtc-rs offer is answered with a non-empty SDP carrying a video
/// m-line — plus the 400 gate for a malformed SDP on the same open tunnel.
/// The full ICE/DTLS/media path from offer to decoded frames is the loopback
/// test in `rtc_loopback.rs` (which runs the same [`cracamole_web::rtc::RtcSession::answer`]
/// code and asserts the answer carries `m=video`); this test pins the
/// endpoint's own contract: 200 + `{"sdp": ...}` with `m=video`, and 400 +
/// the ApiError JSON shape for malformed SDP.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_webrtc_signaling_answers_a_real_offer() {
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = backend.local_addr().unwrap();
        tokio::spawn(guacd::serve(
            backend,
            Arc::new(guacd::Registry::new().with(CapsSpy)),
            guacd::ServerConfig::default(),
            shutdown.clone(),
        ));
        let service = app(dir.path(), address, shutdown.clone()).await;
        let cookie = login(&service).await;
        let (_, _, connection) = call(
            &service,
            "POST",
            "/api/connections",
            Some(draft()),
            Some(&cookie),
            "http://localhost",
        )
        .await;
        let id = connection["id"].as_str().unwrap().to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web = listener.local_addr().unwrap();
        let serving = service.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                serving.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
            .unwrap();
        });

        // Open the `?webrtc=1` tunnel so the media entry — and thus
        // signaling — exists.
        let url = format!("ws://{web}/api/connections/{id}/tunnel?webrtc=1&width=320&height=240");
        let mut request = url.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", format!("http://{web}").parse().unwrap());
        request
            .headers_mut()
            .insert("cookie", cookie.parse().unwrap());
        request
            .headers_mut()
            .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
        let (mut socket, _response) = connect_async(request).await.unwrap();
        let tunnel_id = read_media_tunnel_id(&mut socket).await;

        let path = format!("/api/connections/{id}/webrtc");
        let signal = |body: Value| {
            call(
                &service,
                "POST",
                &path,
                Some(body),
                Some(&cookie),
                "http://localhost",
            )
        };

        // 400: a malformed SDP on an authenticated, same-origin request
        // against the open tunnel. The handler parses before building any
        // peer connection, so nothing leaks; the body is the ApiError JSON
        // shape (`{"error": ...}`).
        let (status, _, body) =
            signal(json!({"sdp": "not-a-real-sdp", "tunnel_id": tunnel_id})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "SDP 無效");

        // A genuine offer from a real webrtc-rs peer connection carrying a
        // video transceiver.
        let mut media_engine = MediaEngine::default();
        media_engine
            .register_codec(signaling_offer_codec(), RtpCodecKind::Video)
            .unwrap();
        let pc = PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(Arc::new(NoopHandler))
            .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
            .build()
            .await
            .unwrap();
        let pc: Arc<dyn PeerConnection> = Arc::new(pc);
        pc.add_transceiver_from_kind(RtpCodecKind::Video, None)
            .await
            .unwrap();
        let offer = pc.create_offer(None).await.unwrap();

        // 200: the endpoint answers the offer — a non-empty SDP with a
        // video m-line, exactly the dispatch's criterion.
        let (status, _, body) = signal(json!({"sdp": offer.sdp, "tunnel_id": tunnel_id})).await;
        assert_eq!(status, StatusCode::OK);
        let answer = body["sdp"].as_str().unwrap();
        assert!(!answer.is_empty(), "answer SDP is empty");
        assert!(
            answer.contains("m=video"),
            "answer lacks a video m-line: {answer}"
        );

        let _ = pc.close().await;
        drop(socket);
        shutdown.cancel();
        Ok::<(), String>(())
    })
    .await;

    match outcome {
        Err(_elapsed) => panic!("signaling test exceeded the 30s budget"),
        Ok(result) => result.expect("signaling test failed"),
    }
}

#[tokio::test]
async fn logs_endpoint_requires_auth_and_returns_logs() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let service = app(dir.path(), "127.0.0.1:9".parse().unwrap(), shutdown.clone()).await;

    let (status, _, _) = call(&service, "GET", "/api/logs", None, None, "http://localhost").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&service).await;
    let (status, _, body) = call(
        &service,
        "GET",
        "/api/logs",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("logs").and_then(|v| v.as_array()).is_some());
    shutdown.cancel();
}

#[tokio::test]
async fn web_protocol_catalogue_requires_login_and_describes_every_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let (status, _, _) = call(
        &app,
        "GET",
        "/api/protocols",
        None,
        None,
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let cookie = login(&app).await;
    let (status, _, body) = call(
        &app,
        "GET",
        "/api/protocols",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = body.as_array().unwrap();
    let names: Vec<_> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["ssh", "telnet", "rdp", "vnc"]);
    assert_eq!(rows[0]["label"], "SSH");
    assert_eq!(rows[0]["default_port"], 22);
    assert_eq!(rows[0]["identity"], "host-key");
    assert_eq!(rows[2]["identity"], "certificate");
    assert!(rows[1]["identity"].is_null());
    for row in rows {
        let args: Vec<_> = row["args"].as_array().unwrap().iter().collect();
        assert!(args.contains(&&json!("hostname")), "{row}");
    }
    // Probing an identity the protocol does not publish is refused.
    let (status, _, created) = call(
        &app,
        "POST",
        "/api/connections",
        Some(json!({"name":"T","protocol":"telnet","params":{"hostname":"h"}})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap();
    for path in ["host-key", "certificate"] {
        let (status, _, _) = call(
            &app,
            "POST",
            &format!("/api/connections/{id}/{path}"),
            None,
            Some(&cookie),
            "http://localhost",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn portable_preview_is_authorized_secret_free_and_does_not_save() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&app).await;
    let (_, _, created) = call(
        &app,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let request = json!({"ids":[id]});
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/connections/export",
            Some(request.clone()),
            None,
            "http://localhost"
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/connections/export",
            Some(request.clone()),
            Some(&cookie),
            "https://attacker.invalid"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, exported) = call(
        &app,
        "POST",
        "/api/connections/export",
        Some(request),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let content = exported["content"].as_str().unwrap();
    assert!(
        !content.contains("backend-password")
            && !content.contains("private-key")
            && !content.contains("passphrase")
    );
    let (status, _, preview) = call(
        &app,
        "POST",
        "/api/connections/import-preview",
        Some(json!({"content":content})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["connections"][0]["name"], "Development");
    let (_, _, list) = call(
        &app,
        "GET",
        "/api/connections",
        None,
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let malicious = content.replace("\"hostname\"", "\"password\":\"secret\",\"hostname\"");
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/connections/import-preview",
            Some(json!({"content":malicious})),
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn portable_uri_export_and_preview_reject_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&app).await;
    let (_, _, created) = call(
        &app,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let (status, _, exported) = call(
        &app,
        "POST",
        "/api/connections/export",
        Some(json!({"ids":[id],"format":"uri"})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let content = exported["content"].as_str().unwrap();
    assert_eq!(content, "ssh://tester@configured.example:22");
    let (status, _, preview) = call(
        &app,
        "POST",
        "/api/connections/import-preview",
        Some(json!({"content":content})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        preview["connections"][0]["params"]["hostname"],
        "configured.example"
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/connections/import-preview",
            Some(json!({"content":"ssh://tester:secret@configured.example"})),
            Some(&cookie),
            "http://localhost"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn web_tunnel_large_binary_frame_is_not_write_buffer_blocked() {
    // A full-screen band easily exceeds the 128 KiB tungstenite write buffer.
    // The bridge must deliver it as one binary message, not fail with
    // WriteBufferFull or silently split/truncate it.
    const BAND_BYTES: usize = 512 * 1024; // 512 KiB, well past 128 KiB
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(BigBand {
            band_bytes: BAND_BYTES,
        })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let url = format!(
        "ws://{web}/api/connections/{}/tunnel?binary=1&width=320&height=160",
        connection["id"].as_str().unwrap()
    );
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{web}").parse().unwrap());
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut socket, _response) = connect_async(request).await.unwrap();

    // Collect the first binary message; it must be the full oversized band.
    let mut frame: Option<Vec<u8>> = None;
    while frame.is_none() {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("bridge must deliver the large frame within the timeout")
            .unwrap()
            .unwrap();
        if let Message::Binary(payload) = message {
            frame = Some(payload.to_vec());
        }
    }
    let decoded = BinaryFrame::decode(&frame.unwrap()).unwrap();
    assert_eq!(decoded.mime, Mime::Png);
    assert_eq!(decoded.data.len(), 8 + BAND_BYTES);
    assert_eq!(
        &decoded.data[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
    assert!(
        decoded.data[8..].iter().all(|&b| b == 0xCD),
        "band payload must arrive intact"
    );
}

struct GatedBody {
    polled: Arc<std::sync::atomic::AtomicBool>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    release: Option<tokio::sync::oneshot::Receiver<Vec<u8>>>,
}

impl futures_util::Stream for GatedBody {
    type Item = Result<Vec<u8>, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.polled.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(started) = self.started.take() {
            let _ = started.send(());
        }
        let Some(rx) = self.release.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        match std::future::Future::poll(std::pin::Pin::new(rx), cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Ok(chunk)) => {
                self.release = None;
                std::task::Poll::Ready(Some(Ok(chunk)))
            }
            std::task::Poll::Ready(Err(_)) => {
                self.release = None;
                std::task::Poll::Ready(None)
            }
        }
    }
}

fn tracked_body(payload: Vec<u8>) -> (Body, Arc<std::sync::atomic::AtomicBool>) {
    let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = tx.send(payload);
    let body = Body::from_stream(GatedBody {
        polled: polled.clone(),
        started: None,
        release: Some(rx),
    });
    (body, polled)
}

#[tokio::test]
async fn authenticated_json_endpoints_reject_before_reading_body() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&service).await;
    let (_, _, created) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let update_path = format!("/api/connections/{}", created["id"].as_str().unwrap());

    let endpoints = [
        ("POST", "/api/connections"),
        ("PUT", update_path.as_str()),
        ("POST", "/api/connections/rename-group"),
        ("POST", "/api/connections/export"),
        ("POST", "/api/connections/import-preview"),
        ("POST", "/api/connections/import"),
        ("POST", "/api/identity-probe"),
    ];

    for (method, path) in endpoints {
        // Unauthenticated malformed/oversized body must be rejected with 401 before polling body.
        let payload = if path.contains("import") {
            vec![b'x'; 7 * 1024 * 1024]
        } else {
            b"{malformed-json".to_vec()
        };
        let (body, polled) = tracked_body(payload.clone());
        let response = service
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "localhost")
                    .header("origin", "http://localhost")
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, json!({"error": "請先登入"}));
        assert!(
            !polled.load(std::sync::atomic::Ordering::SeqCst),
            "{method} {path} polled body before auth"
        );

        // Authenticated cross-origin request must be rejected with 403 before polling body.
        let (body, polled) = tracked_body(payload);
        let response = service
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "localhost")
                    .header("origin", "https://attacker.invalid")
                    .header("content-type", "application/json")
                    .header("cookie", &cookie)
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, json!({"error": "來源驗證失敗"}));
        assert!(
            !polled.load(std::sync::atomic::Ordering::SeqCst),
            "{method} {path} polled body before same-origin check"
        );
    }
}

#[tokio::test]
async fn import_endpoints_enforce_concurrency_limit_before_reading_body() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(
        dir.path(),
        "127.0.0.1:1".parse().unwrap(),
        CancellationToken::new(),
    )
    .await;
    let cookie = login(&service).await;

    let mut started_rxs = Vec::new();
    let mut release_txs = Vec::new();
    let mut handles = Vec::new();
    for i in 0..4 {
        let path = if i % 2 == 0 {
            "/api/connections/import-preview"
        } else {
            "/api/connections/import"
        };
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(GatedBody {
            polled,
            started: Some(started_tx),
            release: Some(release_rx),
        });
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "localhost")
            .header("origin", "http://localhost")
            .header("content-type", "application/json")
            .header("cookie", &cookie)
            .body(body)
            .unwrap();
        let svc = service.clone();
        handles.push(tokio::spawn(async move { svc.oneshot(req).await.unwrap() }));
        started_rxs.push(started_rx);
        release_txs.push(release_tx);
    }

    for rx in started_rxs {
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
    }

    // All import permits are in use; additional requests must fail with 429 before reading body.
    for path in ["/api/connections/import", "/api/connections/import-preview"] {
        let (body, polled) = tracked_body(b"{\"content\":\"ssh://overflow.example\"}".to_vec());
        let response = service
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "localhost")
                    .header("origin", "http://localhost")
                    .header("content-type", "application/json")
                    .header("cookie", &cookie)
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, json!({"error": "匯入作業忙碌，請稍後再試"}));
        assert!(
            !polled.load(std::sync::atomic::Ordering::SeqCst),
            "{path} polled body despite concurrency limit"
        );
    }

    // Release all in-flight bodies (including one invalid JSON payload to verify permit cleanup).
    for (i, tx) in release_txs.into_iter().enumerate() {
        let payload = if i == 3 {
            b"{invalid-json".to_vec()
        } else {
            json!({"content": format!("ssh://host{i}.example")})
                .to_string()
                .into_bytes()
        };
        tx.send(payload).unwrap();
    }

    for (i, handle) in handles.into_iter().enumerate() {
        let response = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
        let expected = match i {
            0 | 2 => StatusCode::OK,
            1 => StatusCode::CREATED,
            3 => StatusCode::BAD_REQUEST,
            _ => unreachable!(),
        };
        assert_eq!(response.status(), expected, "in-flight request {i}");
    }

    let (status, _, preview) = call(
        &service,
        "POST",
        "/api/connections/import-preview",
        Some(json!({"content": "ssh://after.example"})),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        preview["connections"][0]["params"]["hostname"],
        "after.example"
    );
}

/// A plugin for the legacy burst acceptance: it blasts `units` text
/// instructions — more than the old 256-slot egress queue — as fast as the
/// session writer allows, then syncs and serves until teardown. A
/// legitimate burst must flow through the demand-driven gateway FIFO in
/// order; a full FIFO parks the backend, it never disconnects the tunnel.
struct BurstSpy {
    units: usize,
}
impl ProtocolPlugin for BurstSpy {
    fn name(&self) -> &'static str {
        "ssh"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &[
            "hostname",
            "port",
            "username",
            "password",
            "private-key",
            "passphrase",
        ]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        let units = self.units;
        Box::pin(async move {
            ctx.tx
                .send(Instruction::new("size", ["0", "320", "160"]))
                .await?;
            for index in 0..units {
                ctx.tx
                    .send(Instruction::new("burst", [index.to_string()]))
                    .await?;
            }
            ctx.tx.sync().await?;
            while let Some(_event) = ctx.events.recv().await {}
            Ok(())
        })
    }
}

/// A VNC plugin for the bounded-backpressure acceptance: after the browser
/// turns shaping on (`bwcap on`), it blasts `frame_count` binary frames
/// totalling far beyond the gateway bucket's burst capacity, so the shaped
/// writer paces the egress and the FIFO stays full while the test pushes
/// ping, key, mouse and ack through the saturated path. Events after the
/// burst are echoed as `log`; teardown is signalled through `done`.
struct VncBurstSpy {
    frame_count: usize,
    frame_bytes: usize,
    done: tokio::sync::mpsc::UnboundedSender<String>,
}
impl ProtocolPlugin for VncBurstSpy {
    fn name(&self) -> &'static str {
        "vnc"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &["hostname", "port"]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        let frame_count = self.frame_count;
        let frame_bytes = self.frame_bytes;
        let done = self.done.clone();
        Box::pin(async move {
            ctx.tx
                .send(Instruction::new("size", ["0", "320", "160"]))
                .await?;
            // Wait for the browser's `bwcap on` so the gateway shaper is
            // enabled for the whole burst.
            while let Some(event) = ctx.events.recv().await {
                if let InputEvent::Bandwidth { enabled: true } = event {
                    ctx.tx
                        .send(Instruction::new("log", ["bandwidth=true"]))
                        .await?;
                    break;
                }
            }
            for index in 0..frame_count {
                let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
                data.resize(8 + frame_bytes, 0xCD);
                ctx.tx
                    .send_frame(BinaryFrame {
                        stream: 0,
                        x: 0,
                        y: index as i32,
                        mime: Mime::Png,
                        data,
                    })
                    .await?;
            }
            ctx.tx.sync().await?;
            while let Some(event) = ctx.events.recv().await {
                let label = match event {
                    InputEvent::Bandwidth { enabled } => format!("bandwidth={enabled}"),
                    InputEvent::Key { keysym, pressed } => format!("key={keysym}:{pressed}"),
                    InputEvent::Mouse { x, y, mask } => format!("mouse={x},{y},{mask}"),
                    _ => "other".to_string(),
                };
                ctx.tx.send(Instruction::new("log", [label])).await?;
            }
            let _ = done.send("closed".to_string());
            Ok(())
        })
    }
}

/// Bounded-backpressure acceptance (legacy): a legitimate burst of 300 text
/// instructions — more than the old 256-slot queue — flows through the
/// demand-driven gateway FIFO in exact order while the browser reads
/// normally; the tunnel stays healthy and closes with 1000.
#[tokio::test]
async fn web_tunnel_legacy_burst_over_queue_capacity_arrives_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(BurstSpy { units: 300 })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(draft()),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let id = connection["id"].as_str().unwrap();
    // A legacy client: no `?binary=1`, no shaping — the text-only path.
    let mut reader = FlowReader::new(open_flow_tunnel(&cookie, web, id, "").await);

    // uuid first, then the 300-unit burst in order, then sync.
    let mut seen_uuid = false;
    let mut bursts: Vec<String> = Vec::with_capacity(300);
    let mut saw_sync = false;
    while !(seen_uuid && bursts.len() == 300 && saw_sync) {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) if i.opcode.is_empty() => {
                    assert!(bursts.is_empty(), "the uuid must come before the burst");
                    seen_uuid = true;
                }
                FlowUnit::Text(i) if i.opcode == "burst" => bursts.push(i.args[0].clone()),
                FlowUnit::Text(i) if i.opcode == "size" => {}
                FlowUnit::Text(i) if i.opcode == "sync" => saw_sync = true,
                other => panic!("unexpected unit in the burst: {other:?}"),
            }
        }
    }
    let expected: Vec<String> = (0..300).map(|i| i.to_string()).collect();
    assert_eq!(
        bursts, expected,
        "every unit arrives exactly once, in order"
    );

    // The tunnel stayed healthy: a clean disconnect closes with 1000.
    close_flow(&mut reader).await;
    shutdown.cancel();
}

/// Bounded-backpressure acceptance (shaped VNC): with the gateway shaper
/// enabled, a burst far beyond the bucket's burst capacity keeps the egress
/// FIFO full and the writer rate-limited. While saturated, the browser's
/// ping, key, mouse and ack still work (a momentarily full FIFO never
/// disconnects the tunnel), every frame arrives in order, the bwcap toggle
/// still echoes afterwards, and disconnect cancels the backend with a 1000
/// close.
#[tokio::test]
async fn web_tunnel_shaped_burst_controls_and_ping_survive_full_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = backend.local_addr().unwrap();
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(guacd::serve(
        backend,
        Arc::new(guacd::Registry::new().with(VncBurstSpy {
            frame_count: 40,
            frame_bytes: 8192,
            done: done_tx,
        })),
        guacd::ServerConfig::default(),
        shutdown.clone(),
    ));
    let service = app(dir.path(), address, shutdown.clone()).await;
    let cookie = login(&service).await;
    let (_, _, connection) = call(
        &service,
        "POST",
        "/api/connections",
        Some(json!({
            "name": "Mac mini",
            "protocol": "vnc",
            "params": {"hostname": "mac.local", "port": "5900"}
        })),
        Some(&cookie),
        "http://localhost",
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = listener.local_addr().unwrap();
    let serving = service.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            serving.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { stop.cancelled().await })
        .await
        .unwrap();
    });
    let id = connection["id"].as_str().unwrap();
    let mut reader = FlowReader::new(
        open_flow_tunnel(&cookie, web, id, "binary=1&bwcap=1&width=320&height=160").await,
    );

    // The opening: uuid, then size — in that order.
    let mut seen_uuid = false;
    let mut seen_size = false;
    while !(seen_uuid && seen_size) {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) if i.opcode.is_empty() => seen_uuid = true,
                FlowUnit::Text(i) if i.opcode == "size" => seen_size = true,
                other => panic!("unexpected opening unit: {other:?}"),
            }
        }
    }

    // Turn shaping on; the plugin echoes it, which proves the gateway
    // shaper is enabled, and then bursts.
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["on"])))
        .await
        .unwrap();
    let mut bandwidth_on = false;
    while !bandwidth_on {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) if i.opcode == "log" && i.args == ["bandwidth=true"] => {
                    bandwidth_on = true;
                }
                FlowUnit::Text(_) => {}
                other => panic!("unexpected unit before the burst: {other:?}"),
            }
        }
    }

    // Saturate the egress: ping, key, mouse and ack while the burst is in
    // flight. The FIFO is full and the writer is rate-limited; none of
    // these may disconnect the tunnel. A pong may or may not squeeze into
    // the full FIFO — bounded by design; it is filtered from the order
    // assertions below.
    reader
        .socket
        .send(flow_text(Instruction::new("", ["ping", "99"])))
        .await
        .unwrap();
    reader
        .socket
        .send(flow_text(Instruction::new("key", ["97", "1"])))
        .await
        .unwrap();
    reader
        .socket
        .send(flow_text(Instruction::new("mouse", ["10", "20", "1"])))
        .await
        .unwrap();
    reader
        .socket
        .send(flow_text(Instruction::new("ack", Vec::<String>::new())))
        .await
        .unwrap();

    // Drain: 40 frames in order (y = index), then sync, then the control
    // echoes — the controls reached the backend while the egress was
    // saturated.
    let mut frames: Vec<i32> = Vec::with_capacity(40);
    let mut logs: Vec<String> = Vec::new();
    let mut saw_sync = false;
    while frames.len() < 40 || logs.len() < 2 || !saw_sync {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Binary(f) => frames.push(f.y),
                FlowUnit::Text(i) if i.opcode == "sync" => saw_sync = true,
                FlowUnit::Text(i) if i.opcode == "log" => logs.push(i.args.join(",")),
                // A ping reply that squeezed into the full FIFO is legal;
                // ignore it for the order assertions.
                FlowUnit::Text(i)
                    if i.opcode.is_empty()
                        && i.args.first().map(String::as_str) == Some("ping") => {}
                other => panic!("unexpected unit during the burst: {other:?}"),
            }
        }
    }
    let expected_frames: Vec<i32> = (0..40).collect();
    assert_eq!(
        frames, expected_frames,
        "every frame arrives exactly once, in order"
    );
    assert!(saw_sync, "the burst ends with a sync");
    // The key and mouse echoes arrived in order (ack is consumed by the
    // session; the ping reply is bounded): the controls reached the backend
    // under saturation.
    assert_eq!(
        logs,
        ["key=97:true", "mouse=10,20,1"],
        "control echoes in arrival order"
    );

    // The bwcap toggle still works after saturation.
    reader
        .socket
        .send(flow_text(Instruction::new("bwcap", ["off"])))
        .await
        .unwrap();
    let mut bandwidth_off = false;
    while !bandwidth_off {
        for unit in reader.next().await {
            match unit {
                FlowUnit::Text(i) if i.opcode == "log" && i.args == ["bandwidth=false"] => {
                    bandwidth_off = true;
                }
                FlowUnit::Text(_) => {}
                other => panic!("unexpected unit before the toggle echo: {other:?}"),
            }
        }
    }

    // Cancellation: disconnect reaches the backend (the plugin's event loop
    // ends and signals `done`) and the tunnel closes with 1000.
    reader
        .socket
        .send(flow_text(Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        )))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
        .await
        .expect("the backend session must be cancelled by disconnect")
        .expect("the plugin must signal its teardown");
    assert_eq!(closed, "closed");
    close_flow(&mut reader).await;
    shutdown.cancel();
}
