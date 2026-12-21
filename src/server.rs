//! Embedded HTTPS (TLS 1.3) + PIN-authenticated WebApp & WebSocket server for UziGamepad.

use crate::auth::{AuthManager, PairResult};
use crate::rumble::RumblePattern;
use crate::state::{AppBridge, SettingsPatch};
use crate::tester::stream_gamepad_tester;
use crate::tls::{detect_lan_ip, load_or_generate_tls_config, local_hostname};
use crate::vgamepad::{VirtualPadManager, handle_vpad_ws};
use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

const INDEX_HTML: &str = include_str!("../web/index.html");
const MANIFEST_JSON: &str = include_str!("../web/manifest.json");
const ICON_SVG: &str = include_str!("../web/icon.svg");
const SESSION_COOKIE: &str = "uzigamepad_session";

pub struct ServerContext {
    pub bridge: Arc<AppBridge>,
    pub auth: Arc<AuthManager>,
    pub vpad_mgr: Arc<VirtualPadManager>,
}

type Ctx = Arc<ServerContext>;

pub async fn run_web_server(
    bridge: Arc<AppBridge>,
    auth: Arc<AuthManager>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let cfg = bridge.config();
    if !cfg.web_enabled {
        info!("UziGamepad WebApp disabled in configuration.");
        return Ok(());
    }

    let tls_cfg = if cfg.web_tls {
        Some(load_or_generate_tls_config()?)
    } else {
        None
    };

    let addr = format!("{}:{}", cfg.web_bind, cfg.web_port);
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind UziGamepad web server on {addr}"))?;

    let scheme = cfg.web_scheme();
    let lan_ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    info!(
        "UziGamepad WebApp listening on {scheme}://{lan_ip}:{} (TLS={}, PIN={})",
        cfg.web_port, cfg.web_tls, cfg.web_require_pin
    );

    let ctx = Arc::new(ServerContext {
        bridge,
        auth,
        vpad_mgr: Arc::new(VirtualPadManager::new()),
    });
    let router = create_router(ctx);
    let acceptor = tls_cfg.map(TlsAcceptor::from);
    let port = cfg.web_port;

    loop {
        let accepted = tokio::select! {
            _ = shutdown_rx.changed() => {
                info!("Shutting down UziGamepad WebApp server.");
                break;
            }
            res = listener.accept() => res,
        };

        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(e) => {
                warn!("Web accept error: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };

        let _ = stream.set_nodelay(true);
        let router_c = router.clone();
        let acceptor_c = acceptor.clone();

        tokio::spawn(async move {
            let service = TowerToHyperService::new(router_c);
            let builder = AutoServerBuilder::new(TokioExecutor::new());

            let Some(acceptor) = acceptor_c else {
                if let Err(e) = builder
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await
                {
                    debug!("HTTP connection error from {peer}: {e}");
                }
                return;
            };

            // Peek first byte: TLS ClientHello starts with 0x16.
            // Redirect plain HTTP hits cleanly to HTTPS on the same port.
            let mut first = [0u8; 1];
            match tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut first)).await {
                Ok(Ok(1)) if first[0] != 0x16 => {
                    redirect_http_to_https(stream, port).await;
                    return;
                }
                Ok(Ok(1)) => {}
                _ => return,
            }

            let tls_stream =
                match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
                {
                    Ok(Ok(s)) => s,
                    Ok(Err(err)) => {
                        debug!("TLS handshake error from {peer}: {err}");
                        return;
                    }
                    Err(_) => {
                        debug!("TLS handshake timed out from {peer}");
                        return;
                    }
                };

            if let Err(e) = builder
                .serve_connection_with_upgrades(TokioIo::new(tls_stream), service)
                .await
            {
                debug!("HTTPS connection error from {peer}: {e}");
            }
        });
    }

    Ok(())
}

async fn redirect_http_to_https(mut stream: TcpStream, port: u16) {
    let mut buf = [0u8; 2048];
    let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
        Ok(Ok(n)) => n,
        _ => 0,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let target = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .filter(|p| p.starts_with('/'))
        .unwrap_or("/");
    let host = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("host") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
            format!("{ip}:{port}")
        });
    let location = format!("https://{host}{target}");
    let body = format!("Redirecting to {location}\n");
    let resp = format!(
        "HTTP/1.1 302 Found\r\n\
         Location: {location}\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

fn create_router(ctx: Ctx) -> Router {
    Router::new()
        // Embedded PWA assets
        .route("/", get(index_html))
        .route("/index.html", get(index_html))
        .route("/manifest.json", get(manifest_json))
        .route("/icon.svg", get(icon_svg))
        // WebSockets
        .route("/ws/state", get(ws_state))
        .route("/ws/tester", get(ws_tester))
        .route("/ws/vpad", get(ws_vpad))
        // Public auth API
        .route("/api/info", get(api_info))
        .route("/api/pair", post(api_pair))
        .route("/api/logout", post(api_logout))
        // Authenticated API
        .route("/api/auth/check", get(api_auth_check))
        .route("/api/state", get(api_state))
        .route("/api/controllers/swap", post(api_swap))
        .route("/api/controllers/make-p1", post(api_make_p1))
        .route("/api/controllers/off", post(api_off))
        .route("/api/controllers/rumble", post(api_rumble))
        .route("/api/controllers/profile", post(api_upsert_profile))
        .route("/api/controllers/profile/{mac}", delete(api_delete_profile))
        .route("/api/settings", post(api_settings))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .with_state(ctx)
}

// ---------- Response & Auth Helpers ----------

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

fn static_response(content_type: &'static str, body: &'static str) -> Response {
    let mut resp = Response::new(Body::from(body));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    resp
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        if let Ok(raw) = val.to_str() {
            for part in raw.split(';') {
                if let Some((k, v)) = part.trim().split_once('=')
                    && k.trim() == name
                {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

fn is_authorized(ctx: &ServerContext, headers: &HeaderMap) -> bool {
    if !ctx.bridge.config().web_require_pin {
        return true;
    }
    if let Some(tok) = extract_cookie(headers, SESSION_COOKIE)
        && ctx.auth.verify_token(&tok)
    {
        return true;
    }
    if let Some(auth_hdr) = headers.get(header::AUTHORIZATION)
        && let Ok(raw) = auth_hdr.to_str()
        && let Some(bearer) = raw.strip_prefix("Bearer ")
        && ctx.auth.verify_token(bearer.trim())
    {
        return true;
    }
    false
}

fn unauthorized() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({ "ok": false, "error": "unauthorized" }),
    )
}

// ---------- Static Routes ----------

async fn index_html() -> Response {
    static_response("text/html; charset=utf-8", INDEX_HTML)
}

async fn manifest_json() -> Response {
    static_response("application/manifest+json; charset=utf-8", MANIFEST_JSON)
}

async fn icon_svg() -> Response {
    static_response("image/svg+xml; charset=utf-8", ICON_SVG)
}

async fn not_found(State(ctx): State<Ctx>, req: Request) -> Response {
    if req.uri().path().starts_with("/api/") {
        if !is_authorized(&ctx, req.headers()) {
            return unauthorized();
        }
        return json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "ok": false, "error": "not_found" }),
        );
    }
    let mut resp = Response::new(Body::from("Not Found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

// ---------- Public Auth Routes ----------

async fn api_info(State(ctx): State<Ctx>) -> Response {
    let cfg = ctx.bridge.config();
    let lan_ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "app": "UziGamepad",
            "version": env!("CARGO_PKG_VERSION"),
            "hostname": local_hostname(),
            "lan_ip": lan_ip,
            "port": cfg.web_port,
            "tls": cfg.web_tls,
            "require_pin": cfg.web_require_pin,
        }),
    )
}

#[derive(Deserialize)]
struct PairRequest {
    pin: String,
}

async fn api_pair(State(ctx): State<Ctx>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<PairRequest>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "error": "Invalid JSON body." }),
        );
    };

    match ctx.auth.pair_with_pin(&req.pin) {
        PairResult::Ok(token) => {
            let secure = if ctx.bridge.config().web_tls {
                "; Secure"
            } else {
                ""
            };
            let cookie = format!(
                "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000{secure}"
            );
            let mut resp = json_response(StatusCode::OK, serde_json::json!({ "ok": true }));
            if let Ok(val) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, val);
            }
            resp
        }
        PairResult::InvalidPin => json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "ok": false, "error": "Invalid PIN. Check UziGamepad tray or run 'uzigamepad pin'." }),
        ),
        PairResult::LockedOut { retry_after_secs } => json_response(
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({
                "ok": false,
                "error": format!("Too many attempts. Try again in {retry_after_secs}s."),
                "retry_after_secs": retry_after_secs,
            }),
        ),
    }
}

async fn api_logout(State(ctx): State<Ctx>) -> Response {
    let secure = if ctx.bridge.config().web_tls {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}");
    let mut resp = json_response(StatusCode::OK, serde_json::json!({ "ok": true }));
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn api_auth_check(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    json_response(StatusCode::OK, serde_json::json!({ "ok": true }))
}

// ---------- Authenticated REST Routes ----------

async fn api_state(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let snap = ctx.bridge.snapshot();
    json_response(
        StatusCode::OK,
        serde_json::to_value(snap).unwrap_or_else(|_| serde_json::json!({})),
    )
}

async fn api_swap(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let res = ctx.bridge.swap_slots().await;
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

#[derive(Deserialize)]
struct IdRequest {
    id: String,
}

async fn api_make_p1(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Ok(req) = serde_json::from_slice::<IdRequest>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "message": "Missing controller id." }),
        );
    };
    let res = ctx.bridge.make_p1(&req.id).await;
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

async fn api_off(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Ok(req) = serde_json::from_slice::<IdRequest>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "message": "Missing controller id." }),
        );
    };
    let res = ctx.bridge.power_off(&req.id).await;
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

#[derive(Deserialize)]
struct RumbleRequest {
    id: String,
    #[serde(default)]
    pattern: Option<String>,
}

async fn api_rumble(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Ok(req) = serde_json::from_slice::<RumbleRequest>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "message": "Missing controller id." }),
        );
    };
    let pat = RumblePattern::from_str(req.pattern.as_deref().unwrap_or("ping"));
    let res = ctx.bridge.rumble(&req.id, pat).await;
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

#[derive(Deserialize)]
struct ProfileRequest {
    mac: String,
    name: String,
    #[serde(default)]
    icon: String,
}

async fn api_upsert_profile(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Ok(req) = serde_json::from_slice::<ProfileRequest>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "message": "Invalid profile payload." }),
        );
    };
    let res = ctx.bridge.upsert_profile(&req.mac, &req.name, &req.icon);
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

async fn api_delete_profile(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    AxumPath(mac): AxumPath<String>,
) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let res = ctx.bridge.delete_profile(&mac);
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

async fn api_settings(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Ok(patch) = serde_json::from_slice::<SettingsPatch>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "message": "Invalid settings JSON." }),
        );
    };
    let res = ctx.bridge.update_settings(patch);
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    json_response(
        status,
        serde_json::to_value(res).unwrap_or_else(|_| serde_json::json!({"ok": false})),
    )
}

// ---------- WebSocket Handlers ----------

async fn ws_state(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    ws.on_upgrade(move |socket| handle_ws_state(socket, ctx))
        .into_response()
}

async fn handle_ws_state(mut socket: WebSocket, ctx: Ctx) {
    let mut rx = ctx.bridge.subscribe();

    // Send initial snapshot immediately
    if send_state_frame(&mut socket, &ctx).await.is_err() {
        return;
    }

    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if send_state_frame(&mut socket, &ctx).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = tick.tick() => {
                // Keep live session & idle timers ticking smoothly when controllers are connected
                if !ctx.bridge.snapshot().controllers.is_empty()
                    && send_state_frame(&mut socket, &ctx).await.is_err()
                {
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn send_state_frame(socket: &mut WebSocket, ctx: &ServerContext) -> Result<(), ()> {
    let snap = ctx.bridge.snapshot();
    let payload = serde_json::json!({
        "type": "state",
        "data": snap,
    });
    let text = serde_json::to_string(&payload).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

#[derive(Deserialize)]
struct TesterQuery {
    id: String,
}

async fn ws_tester(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    Query(query): Query<TesterQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let Some((ev_path, name)) = ctx.bridge.find_event_dev(&query.id) else {
        return json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "ok": false, "error": "Controller not found or has no event node." }),
        );
    };
    ws.on_upgrade(move |socket| stream_gamepad_tester(socket, ev_path, name))
        .into_response()
}

async fn ws_vpad(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_authorized(&ctx, &headers) {
        return unauthorized();
    }
    let bridge = ctx.bridge.clone();
    let mgr = ctx.vpad_mgr.clone();
    ws.on_upgrade(move |socket| handle_vpad_ws(socket, bridge, mgr))
        .into_response()
}
