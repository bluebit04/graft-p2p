//! Control-plane hardening: Host allowlist, Origin check, bearer token, and the
//! minimal peer-facing listener.

mod common;

use std::{sync::Arc, time::Duration};

use common::{config, free_tcp_port};
use graft::{Node, gateway};
use reqwest::{Client, Method, StatusCode};

struct Rig {
    control: String,
    control_port: u16,
    public: String,
    token: String,
    client: Client,
    _node: Arc<Node>,
    _dir: std::path::PathBuf,
}

async fn rig(name: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("graft-ctl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = config(dir.join("node"), false);
    let control_port = free_tcp_port();
    let public_port = free_tcp_port();
    cfg.http_listen = format!("127.0.0.1:{control_port}");
    cfg.http_port = public_port;
    let node = Arc::new(Node::start(cfg.clone()).await.unwrap());
    tokio::spawn(gateway::serve_listen(node.clone(), cfg.http_listen.clone()));
    tokio::spawn(gateway::serve(
        node.clone(),
        "127.0.0.1".parse().unwrap(),
        public_port,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let token = std::fs::read_to_string(dir.join("node").join(gateway::CONTROL_TOKEN_FILE))
        .expect("token file written")
        .trim()
        .to_string();
    Rig {
        control: format!("http://127.0.0.1:{control_port}"),
        control_port,
        public: format!("http://127.0.0.1:{public_port}"),
        token,
        client: Client::builder().no_proxy().build().unwrap(),
        _node: node,
        _dir: dir,
    }
}

impl Rig {
    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.control))
    }
    fn authed(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.req(method, path).bearer_auth(&self.token)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_plane_requires_a_token() {
    let r = rig("token").await;

    // No token, wrong token, token in the wrong place: all 401.
    let resp = r.req(Method::GET, "/api/node").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().contains_key("www-authenticate"));
    let resp = r
        .req(Method::GET, "/api/node")
        .bearer_auth("0".repeat(64))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = r
        .req(Method::GET, &format!("/api/node?token={}", r.token))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "query tokens are for media paths only"
    );

    // Correct token: allowed.
    let resp = r.authed(Method::GET, "/api/node").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Mutating routes need it too.
    let body = serde_json::json!({ "paused": true });
    let resp = r
        .req(Method::POST, "/api/seeding")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = r
        .authed(Method::POST, "/api/seeding")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Query tokens never authorize a POST, even on a media path.
    let resp = r
        .req(Method::POST, &format!("/blob/x?token={}", r.token))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Media GETs may use ?token= (players cannot set headers): auth passes and
    // the handler then reports the unknown content, not 401/403.
    let resp = r
        .req(
            Method::GET,
            &format!("/graft/nonexistent/thumb.jpg?token={}", r.token),
        )
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "got {}",
        resp.status()
    );

    // The service-info root is the only unauthenticated control path.
    let resp = r.req(Method::GET, "/").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dns_rebinding_hosts_are_refused() {
    let r = rig("host").await;
    for host in [
        "evil.example",
        "evil.example:7101",
        "127.0.0.1.evil.example",
        "localhost.evil.example",
        "10.0.0.5:7101",
    ] {
        let resp = r
            .authed(Method::GET, "/api/node")
            .header("Host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Host {host} must be refused even with a valid token"
        );
    }
    for host in [
        format!("127.0.0.1:{}", r.control_port),
        format!("localhost:{}", r.control_port),
        "localhost".to_string(),
    ] {
        let resp = r
            .authed(Method::GET, "/api/node")
            .header("Host", &host)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "Host {host}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_origins_are_refused_but_own_origins_work() {
    let r = rig("origin").await;
    let body = serde_json::json!({ "paused": false });

    for origin in [
        "https://evil.example",
        "null",
        "http://127.0.0.1:9",
        "http://localhost",
    ] {
        let resp = r
            .authed(Method::POST, "/api/seeding")
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Origin {origin} must be refused even with a valid token"
        );
    }
    // Also on GET: a cross-origin page must not read the API.
    let resp = r
        .authed(Method::GET, "/api/node")
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // No token and no Origin: unauthenticated, not a free pass.
    let resp = r
        .req(Method::POST, "/api/seeding")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // A same-origin request without a token is still unauthenticated.
    let resp = r
        .req(Method::POST, "/api/seeding")
        .header("Origin", format!("http://127.0.0.1:{}", r.control_port))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // The gateway's own origin and the desktop shell's origin, with a token.
    for origin in [
        format!("http://127.0.0.1:{}", r.control_port),
        "tauri://localhost".to_string(),
    ] {
        let resp = r
            .authed(Method::POST, "/api/seeding")
            .header("Origin", &origin)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "Origin {origin}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_facing_listener_exposes_only_sanitized_status_and_connect() {
    let r = rig("public").await;

    let resp = r
        .client
        .get(format!("{}/status", r.public))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert!(v.get("ticket").is_some(), "bootstrap needs the ticket");
    for k in ["ledger", "used_bytes", "quota_bytes", "max_debt_bytes"] {
        assert!(v.get(k).is_none(), "{k} must not be public");
    }

    // Everything else belongs to the control plane.
    for (method, path) in [
        (Method::GET, "/api/node"),
        (Method::GET, "/api/library"),
        (Method::GET, "/catalog"),
        (Method::POST, "/import"),
        (Method::POST, "/upload"),
        (Method::POST, "/fetch"),
        (Method::POST, "/audit"),
        (Method::POST, "/api/publish/video"),
        (Method::GET, "/blob/00"),
    ] {
        let resp = r
            .client
            .request(method.clone(), format!("{}{path}", r.public))
            .bearer_auth(&r.token)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status() == StatusCode::NOT_FOUND
                || resp.status() == StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} must not exist on the public listener, got {}",
            resp.status()
        );
    }

    // /connect stays small.
    let resp = r
        .client
        .post(format!("{}/connect", r.public))
        .header("content-type", "application/json")
        .body(vec![b'x'; 64 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn token_is_private_stable_and_regenerated_when_malformed() {
    let dir = std::env::temp_dir().join(format!("graft-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let a = gateway::load_or_create_token(&dir).unwrap();
    let b = gateway::load_or_create_token(&dir).unwrap();
    assert_eq!(a, b, "token persists across restarts");
    assert!(a.len() >= 64 && a.bytes().all(|c| c.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join(gateway::CONTROL_TOKEN_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "token file must be owner-only");
    }
    std::fs::write(dir.join(gateway::CONTROL_TOKEN_FILE), "short").unwrap();
    let c = gateway::load_or_create_token(&dir).unwrap();
    assert_ne!(c, "short");
    assert!(c.len() >= 64);
    let _ = std::fs::remove_dir_all(&dir);
}
