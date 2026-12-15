//! HTTP client for the coord `/claims/acquire`, `/claims/heartbeat`, and
//! `/claims/release` endpoints — symbol-claim subset.
//!
//! Backed by the `CoordTransport` trait so the daemon can run in three modes:
//!
//! - **Real coord** (`HttpTransport`): POSTs to `{coord_url}/claims/...`.
//! - **No-coord** (`NoOpTransport`): logs the would-be request and returns
//!   success. Used when `~/.qontinui/machine.json` is missing — the daemon
//!   stays useful (extracts symbols, logs them) instead of erroring out.
//! - **Test** (`MockTransport`): records each call into a `Vec` so unit
//!   tests can assert on the sequence without spinning up a server.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tracing::{debug, warn};

/// TTL for `ClaimKind::Symbol` claims. Matches coord's
/// `default_ttl_for(ClaimKind::Symbol) = 300s` so the daemon and coord
/// agree on dwell time. The daemon also releases on idle (no save
/// within `IDLE_TTL`) so the TTL is primarily a safety-net against
/// daemon crashes.
pub const SYMBOL_CLAIM_TTL_SECONDS: i64 = 300;

/// Per-request HTTP timeout. Symbol claims fire on every save — keep
/// this short so a slow coord doesn't block the watcher loop.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Wire payload sent to `POST /claims/acquire`, `/claims/heartbeat`,
/// `/claims/release`. Fields match `qontinui-coord::claims::ClaimRequest`
/// but only the subset symbol-claims actually populate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimRequestWire {
    pub kind: String,
    pub resource_key: String,
    pub machine_id: String,
    pub ttl_seconds: Option<i64>,
    pub metadata: JsonValue,
}

impl ClaimRequestWire {
    pub fn for_symbol(machine_id: &str, resource_key: &str, metadata: JsonValue) -> Self {
        Self {
            kind: "symbol".to_string(),
            resource_key: resource_key.to_string(),
            machine_id: machine_id.to_string(),
            ttl_seconds: Some(SYMBOL_CLAIM_TTL_SECONDS),
            metadata,
        }
    }
}

/// Subset of coord's `AcquireResult` we care about. We never inspect the
/// `Held` case in this daemon (best-effort claim — if coord reports a
/// conflict, we log and move on; the daemon doesn't try to steal or wait).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    Claimed,
    Renewed,
    HeldBySomeoneElse {
        current_holder: String,
    },
    /// Network / server failure. The daemon ignores these — the file
    /// watcher continues and the next save retries.
    Error(String),
}

/// Subset of coord's `ReleaseResult`. We don't distinguish success modes
/// — any non-error response is "released".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Released,
    Error(String),
}

#[async_trait]
pub trait CoordTransport: Send + Sync {
    async fn acquire(&self, req: ClaimRequestWire) -> AcquireOutcome;
    async fn release(&self, req: ClaimRequestWire) -> ReleaseOutcome;
}

/// How long the local runner's loopback mint may take. A wedged runner must
/// not stall the watcher loop; a credential we cannot get in this long is a
/// credential we do not have for this request.
const RUNNER_MINT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a failed bearer lookup is remembered before the cascade (a runner
/// mint included) is paid again. A 401 bypasses it.
const NEGATIVE_BEARER_CACHE_SECS: i64 = 60;

/// Path of the runner's in-process command door for the device-token probe.
const RUNNER_MINT_PATH: &str = "/ui-bridge/invoke/get_coord_device_token";

/// Source label for the env rung (the token itself is never logged).
const SOURCE_ENV: &str = crate::fleet::DEVICE_JWT_ENV;
/// Source label for the runner loopback mint.
const SOURCE_RUNNER: &str = "runner loopback mint";
/// Source label for the file rung.
const SOURCE_FILE: &str = crate::fleet::SOURCE_FILE;

type StringReader = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// Where [`HttpTransport`] looks for the coord device JWT it presents on
/// claim writes, in this order:
///
/// 1. `$COORD_DEVICE_JWT` (`env_token`);
/// 2. the local runner's loopback mint — `POST
///    http://127.0.0.1:${QONTINUI_RUNNER_PORT:-9876}/ui-bridge/invoke/get_coord_device_token`
///    with `{"args":{}}`, or `{"args":{"tenantId":"<t>"}}` when
///    `$QONTINUI_TENANT_ID` is set (`runner_mint_url`, `tenant_id`). The runner
///    answers `{"success":true,"data":"<jwt>"}`, or `data: null` when it holds
///    no token;
/// 3. `~/.qontinui/coord-device-jwt` (`file_path`), only while its `exp` is in
///    the future. Nothing refreshes that file, so it is the last rung.
///
/// Every rung is shape-checked and an expired token is skipped for the next
/// rung (validity, not presence). Fields are injectable so the order is
/// testable without touching the process environment or the operator's home.
pub struct BearerSources {
    env_token: StringReader,
    tenant_id: StringReader,
    runner_mint_url: Option<String>,
    file_path: Option<std::path::PathBuf>,
}

impl BearerSources {
    /// This box: the process env, the local runner, and the operator's file.
    pub fn ambient() -> Self {
        let port = std::env::var("QONTINUI_RUNNER_PORT")
            .ok()
            .and_then(|p| p.trim().parse::<u16>().ok())
            .unwrap_or(crate::config::RUNNER_API_PORT);
        Self {
            env_token: Box::new(|| std::env::var(crate::fleet::DEVICE_JWT_ENV).ok()),
            tenant_id: Box::new(|| {
                std::env::var("QONTINUI_TENANT_ID")
                    .ok()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
            }),
            runner_mint_url: Some(format!(
                "{}{RUNNER_MINT_PATH}",
                crate::loopback::runner_loopback_base(port)
            )),
            file_path: crate::fleet::device_jwt_file_path(),
        }
    }

    /// Resolve a bearer as of `now`, returning it with its source label.
    async fn resolve(&self, now: i64) -> Option<(String, &'static str)> {
        if let Some(t) =
            crate::fleet::usable_token_at((self.env_token)().as_deref(), SOURCE_ENV, now)
        {
            return Some((t, SOURCE_ENV));
        }
        if let Some(url) = self.runner_mint_url.as_deref() {
            if let Some(t) = self.mint(url, now).await {
                return Some((t, SOURCE_RUNNER));
            }
        }
        let file = match self.file_path.as_deref() {
            Some(p) => tokio::fs::read_to_string(p).await.ok(),
            None => None,
        };
        crate::fleet::usable_token_at(file.as_deref(), SOURCE_FILE, now).map(|t| (t, SOURCE_FILE))
    }

    /// One POST to the runner's loopback mint; `None` on every failure.
    async fn mint(&self, url: &str, now: i64) -> Option<String> {
        let client = reqwest::Client::builder()
            .timeout(RUNNER_MINT_TIMEOUT)
            // A loopback call must never be routed at an env-configured proxy.
            .no_proxy()
            .build()
            .ok()?;
        let body = match (self.tenant_id)() {
            Some(t) => serde_json::json!({ "args": { "tenantId": t } }),
            None => serde_json::json!({ "args": {} }),
        };
        let resp = client.post(url).json(&body).send().await.ok()?;
        if !resp.status().is_success() {
            debug!(
                "symbol_watcher: runner mint answered HTTP {} — no minted device JWT",
                resp.status()
            );
            return None;
        }
        let value: JsonValue = resp.json().await.ok()?;
        crate::fleet::parse_invoked_token(&value, now)
    }
}

/// What the transport last learned about its bearer.
enum CachedBearer {
    Hit(String),
    /// No usable token resolved; do not ask again before this unix time.
    Miss(i64),
}

/// Real HTTP implementation. Constructed once per daemon and shared
/// across all per-file claim emitters.
///
/// Every claim write presents `Authorization: Bearer <device JWT>` resolved
/// from [`BearerSources`] (no header when none resolves, or when the coord base
/// is neither https nor loopback). The token is cached until it is within the
/// expiry skew of its `exp`, re-resolved once on a 401, and never logged.
pub struct HttpTransport {
    base_url: String,
    client: reqwest::Client,
    sources: BearerSources,
    cache: tokio::sync::Mutex<Option<CachedBearer>>,
}

impl HttpTransport {
    pub fn new(base_url: String) -> anyhow::Result<Self> {
        Self::with_sources(base_url, BearerSources::ambient())
    }

    /// [`HttpTransport::new`] with explicit bearer sources (tests).
    pub fn with_sources(base_url: String, sources: BearerSources) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build()?;
        Ok(Self {
            base_url,
            client,
            sources,
            cache: tokio::sync::Mutex::new(None),
        })
    }

    /// The bearer to present, from the cache unless `force` (a 401) or the
    /// cached entry is stale.
    async fn bearer(&self, force: bool) -> Option<String> {
        if !crate::fleet::transport_may_carry_bearer(&self.base_url) {
            return None;
        }
        let now = chrono::Utc::now().timestamp();
        let mut cache = self.cache.lock().await;
        if !force {
            match cache.as_ref() {
                Some(CachedBearer::Hit(t))
                    if crate::fleet::jwt_exp(t)
                        .is_some_and(|exp| exp > now + crate::fleet::EXPIRY_SKEW_SECS) =>
                {
                    return Some(t.clone());
                }
                Some(CachedBearer::Miss(until)) if now < *until => return None,
                _ => {}
            }
        }
        match self.sources.resolve(now).await {
            Some((token, source)) => {
                debug!("symbol_watcher: presenting coord device JWT (source: {source})");
                // A token with no readable `exp` is used, but not cached.
                *cache = crate::fleet::jwt_exp(&token)
                    .is_some()
                    .then(|| CachedBearer::Hit(token.clone()));
                Some(token)
            }
            None => {
                debug!("symbol_watcher: no usable coord device JWT — claim write is anonymous");
                *cache = Some(CachedBearer::Miss(now + NEGATIVE_BEARER_CACHE_SECS));
                None
            }
        }
    }

    /// POST `req` to `url` with the resolved bearer; on a 401, re-resolve
    /// once and retry when that yields a different credential.
    async fn post_claim(
        &self,
        url: &str,
        req: &ClaimRequestWire,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let sent = self.bearer(false).await;
        let resp = self.send_once(url, req, sent.as_deref()).await?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let fresh = self.bearer(true).await;
        if fresh.is_none() || fresh == sent {
            return Ok(resp);
        }
        debug!("symbol_watcher: coord answered 401 — retrying once with a re-resolved JWT");
        self.send_once(url, req, fresh.as_deref()).await
    }

    async fn send_once(
        &self,
        url: &str,
        req: &ClaimRequestWire,
        bearer: Option<&str>,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut rb = self.client.post(url).json(req);
        if let Some(token) = bearer {
            rb = rb.header("Authorization", format!("Bearer {token}"));
        }
        rb.send().await
    }
}

#[async_trait]
impl CoordTransport for HttpTransport {
    async fn acquire(&self, req: ClaimRequestWire) -> AcquireOutcome {
        let url = format!("{}/claims/acquire", self.base_url);
        let resp = match self.post_claim(&url, &req).await {
            Ok(r) => r,
            Err(e) => return AcquireOutcome::Error(format!("acquire POST {url}: {e}")),
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return AcquireOutcome::Error(format!("acquire {url}: HTTP {status} body={body}"));
        }
        // Body is `AcquireResult` serialized with `{ "result": "claimed"|"held"|"renewed", ... }`.
        let json: JsonValue = match resp.json().await {
            Ok(j) => j,
            Err(e) => return AcquireOutcome::Error(format!("acquire {url} parse JSON: {e}")),
        };
        match json.get("result").and_then(|v| v.as_str()) {
            Some("claimed") => AcquireOutcome::Claimed,
            Some("renewed") => AcquireOutcome::Renewed,
            Some("held") => {
                let holder = json
                    .get("current_holder")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                AcquireOutcome::HeldBySomeoneElse {
                    current_holder: holder,
                }
            }
            _ => AcquireOutcome::Error(format!("acquire {url}: unknown result: {json}")),
        }
    }

    async fn release(&self, req: ClaimRequestWire) -> ReleaseOutcome {
        let url = format!("{}/claims/release", self.base_url);
        let resp = match self.post_claim(&url, &req).await {
            Ok(r) => r,
            Err(e) => return ReleaseOutcome::Error(format!("release POST {url}: {e}")),
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return ReleaseOutcome::Error(format!("release {url}: HTTP {status} body={body}"));
        }
        ReleaseOutcome::Released
    }
}

/// No-op transport used when `machine.json` is missing — keeps the
/// daemon useful (extracts + logs symbols) without contacting coord.
pub struct NoOpTransport;

#[async_trait]
impl CoordTransport for NoOpTransport {
    async fn acquire(&self, req: ClaimRequestWire) -> AcquireOutcome {
        debug!(
            "symbol_watcher: NO-COORD mode — would acquire {} (machine_id={})",
            req.resource_key, req.machine_id
        );
        AcquireOutcome::Claimed
    }

    async fn release(&self, req: ClaimRequestWire) -> ReleaseOutcome {
        debug!(
            "symbol_watcher: NO-COORD mode — would release {} (machine_id={})",
            req.resource_key, req.machine_id
        );
        ReleaseOutcome::Released
    }
}

/// In-memory test transport — records every acquire/release into a
/// shared `Vec` for assertions.
#[derive(Default, Clone)]
pub struct MockTransport {
    pub acquires: Arc<Mutex<Vec<ClaimRequestWire>>>,
    pub releases: Arc<Mutex<Vec<ClaimRequestWire>>>,
    /// When set, every acquire returns this outcome instead of `Claimed`.
    pub force_acquire_outcome: Option<AcquireOutcome>,
}

#[async_trait]
impl CoordTransport for MockTransport {
    async fn acquire(&self, req: ClaimRequestWire) -> AcquireOutcome {
        self.acquires.lock().unwrap().push(req);
        self.force_acquire_outcome
            .clone()
            .unwrap_or(AcquireOutcome::Claimed)
    }

    async fn release(&self, req: ClaimRequestWire) -> ReleaseOutcome {
        self.releases.lock().unwrap().push(req);
        ReleaseOutcome::Released
    }
}

/// Best-effort acquire wrapper used by the watcher loop — logs failures
/// at warn but never propagates them. The watcher should not stop on a
/// transient coord outage.
pub async fn acquire_best_effort(transport: &dyn CoordTransport, req: ClaimRequestWire) {
    let key = req.resource_key.clone();
    let outcome = transport.acquire(req).await;
    match outcome {
        AcquireOutcome::Claimed | AcquireOutcome::Renewed => {
            debug!("symbol_watcher: acquired {}", key);
        }
        AcquireOutcome::HeldBySomeoneElse { current_holder } => {
            warn!(
                "symbol_watcher: {} held by {} — not stealing (soft-warn mode)",
                key, current_holder
            );
        }
        AcquireOutcome::Error(e) => {
            warn!("symbol_watcher: acquire {} failed: {}", key, e);
        }
    }
}

/// Best-effort release wrapper — symmetric to [`acquire_best_effort`].
pub async fn release_best_effort(transport: &dyn CoordTransport, req: ClaimRequestWire) {
    let key = req.resource_key.clone();
    match transport.release(req).await {
        ReleaseOutcome::Released => {
            debug!("symbol_watcher: released {}", key);
        }
        ReleaseOutcome::Error(e) => {
            warn!("symbol_watcher: release {} failed: {}", key, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_request_for_symbol_shape() {
        let req = ClaimRequestWire::for_symbol(
            "machine-a",
            "qontinui-supervisor:src/main.rs:foo",
            serde_json::json!({"file": "src/main.rs"}),
        );
        assert_eq!(req.kind, "symbol");
        assert_eq!(req.machine_id, "machine-a");
        assert_eq!(req.ttl_seconds, Some(SYMBOL_CLAIM_TTL_SECONDS));
        // Sanity: serialized JSON has snake_case kind for coord wire compat.
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains("\"kind\":\"symbol\""), "got: {s}");
        assert!(s.contains("\"resource_key\":\"qontinui-supervisor:src/main.rs:foo\""));
    }

    #[tokio::test]
    async fn noop_transport_returns_claimed_and_released() {
        let t = NoOpTransport;
        let req = ClaimRequestWire::for_symbol("m", "r", JsonValue::Null);
        assert_eq!(t.acquire(req.clone()).await, AcquireOutcome::Claimed);
        assert_eq!(t.release(req).await, ReleaseOutcome::Released);
    }

    #[tokio::test]
    async fn mock_transport_records_calls() {
        let t = MockTransport::default();
        let req = ClaimRequestWire::for_symbol("m", "r1", JsonValue::Null);
        let _ = t.acquire(req.clone()).await;
        let _ = t
            .acquire(ClaimRequestWire::for_symbol("m", "r2", JsonValue::Null))
            .await;
        let _ = t.release(req).await;
        assert_eq!(t.acquires.lock().unwrap().len(), 2);
        assert_eq!(t.releases.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mock_transport_force_outcome_propagates() {
        let t = MockTransport {
            force_acquire_outcome: Some(AcquireOutcome::HeldBySomeoneElse {
                current_holder: "other".to_string(),
            }),
            ..Default::default()
        };
        let req = ClaimRequestWire::for_symbol("m", "r", JsonValue::Null);
        match t.acquire(req).await {
            AcquireOutcome::HeldBySomeoneElse { current_holder } => {
                assert_eq!(current_holder, "other");
            }
            other => panic!("expected HeldBySomeoneElse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_transport_parses_claimed_response() {
        // Spin up a tiny axum server that returns a Claimed response and
        // confirm the transport parses it. Uses the real HttpTransport so
        // we exercise the JSON-shape contract end-to-end.
        let app = axum::Router::new().route(
            "/claims/acquire",
            axum::routing::post(|axum::Json(_req): axum::Json<JsonValue>| async {
                axum::Json(serde_json::json!({
                    "result": "claimed",
                    "ttl_seconds": SYMBOL_CLAIM_TTL_SECONDS,
                }))
            }),
        );
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let transport =
            HttpTransport::with_sources(format!("http://127.0.0.1:{port}"), no_sources()).unwrap();
        let req = ClaimRequestWire::for_symbol("m", "r", JsonValue::Null);
        let outcome = transport.acquire(req).await;
        assert_eq!(outcome, AcquireOutcome::Claimed);
    }

    #[tokio::test]
    async fn http_transport_parses_held_response() {
        let app = axum::Router::new().route(
            "/claims/acquire",
            axum::routing::post(|axum::Json(_req): axum::Json<JsonValue>| async {
                axum::Json(serde_json::json!({
                    "result": "held",
                    "current_holder": "other-machine",
                }))
            }),
        );
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let transport =
            HttpTransport::with_sources(format!("http://127.0.0.1:{port}"), no_sources()).unwrap();
        let req = ClaimRequestWire::for_symbol("m", "r", JsonValue::Null);
        let outcome = transport.acquire(req).await;
        match outcome {
            AcquireOutcome::HeldBySomeoneElse { current_holder } => {
                assert_eq!(current_holder, "other-machine");
            }
            other => panic!("expected Held, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_transport_release_success() {
        let app = axum::Router::new().route(
            "/claims/release",
            axum::routing::post(|axum::Json(_req): axum::Json<JsonValue>| async {
                axum::Json(serde_json::json!({"result": "released"}))
            }),
        );
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let transport =
            HttpTransport::with_sources(format!("http://127.0.0.1:{port}"), no_sources()).unwrap();
        let req = ClaimRequestWire::for_symbol("m", "r", JsonValue::Null);
        assert_eq!(transport.release(req).await, ReleaseOutcome::Released);
    }

    // -----------------------------------------------------------------------
    // Device-JWT bearer: source order, expiry, and the 401 re-resolve.
    // -----------------------------------------------------------------------

    fn b64url(bytes: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let mut acc: u32 = 0;
            for (i, &b) in chunk.iter().enumerate() {
                acc |= u32::from(b) << (16 - 8 * i);
            }
            for i in 0..=chunk.len() {
                out.push(A[((acc >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }

    /// An unsigned JWS-compact token with `exp` and a `sub` naming it.
    fn jwt(sub: &str, exp: i64) -> String {
        format!(
            "{}.{}.c2ln",
            b64url(br#"{"alg":"HS256","typ":"JWT"}"#),
            b64url(
                serde_json::json!({ "sub": sub, "exp": exp })
                    .to_string()
                    .as_bytes()
            )
        )
    }

    fn live(sub: &str) -> String {
        jwt(sub, chrono::Utc::now().timestamp() + 3600)
    }

    /// Port 1 on the loopback: nothing listens, the connect is refused.
    const UNREACHABLE_MINT: &str = "http://127.0.0.1:1/ui-bridge/invoke/get_coord_device_token";

    type Seen = Arc<Mutex<Vec<Option<String>>>>;

    /// A stub coord recording each acquire's Authorization header. It answers
    /// 401 to the first `fail_first` requests, then `claimed`.
    async fn stub_coord(fail_first: usize) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let s = seen.clone();
        let app = axum::Router::new().route(
            "/claims/acquire",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let s = s.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string());
                    let n = {
                        let mut g = s.lock().unwrap();
                        g.push(auth);
                        g.len()
                    };
                    if n <= fail_first {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"error": "unauthorized"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"result": "claimed"})),
                    )
                }
            }),
        );
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    /// A stub runner mint answering `tokens[i]` to its i-th call (the last
    /// one repeated), recording each request body.
    async fn stub_mint(tokens: Vec<String>) -> (String, Arc<Mutex<Vec<JsonValue>>>) {
        let bodies: Arc<Mutex<Vec<JsonValue>>> = Arc::default();
        let b = bodies.clone();
        let app = axum::Router::new().route(
            RUNNER_MINT_PATH,
            axum::routing::post(move |axum::Json(body): axum::Json<JsonValue>| {
                let b = b.clone();
                let tokens = tokens.clone();
                async move {
                    let n = {
                        let mut g = b.lock().unwrap();
                        g.push(body);
                        g.len()
                    };
                    let t = tokens[(n - 1).min(tokens.len() - 1)].clone();
                    axum::Json(serde_json::json!({"success": true, "data": t}))
                }
            }),
        );
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}{RUNNER_MINT_PATH}"), bodies)
    }

    /// Sources that resolve nothing — so the parse tests neither read the
    /// operator's env/file nor ask the box's real runner.
    fn no_sources() -> BearerSources {
        BearerSources {
            env_token: Box::new(|| None),
            tenant_id: Box::new(|| None),
            runner_mint_url: None,
            file_path: None,
        }
    }

    fn sources(
        env: Option<String>,
        tenant: Option<&str>,
        mint_url: &str,
        file: Option<&std::path::Path>,
    ) -> BearerSources {
        let tenant = tenant.map(str::to_string);
        BearerSources {
            env_token: Box::new(move || env.clone()),
            tenant_id: Box::new(move || tenant.clone()),
            runner_mint_url: Some(mint_url.to_string()),
            file_path: file.map(std::path::Path::to_path_buf),
        }
    }

    async fn acquire_once(base: &str, src: BearerSources) -> AcquireOutcome {
        let t = HttpTransport::with_sources(base.to_string(), src).unwrap();
        t.acquire(ClaimRequestWire::for_symbol("m", "r", JsonValue::Null))
            .await
    }

    fn bearer(t: &str) -> Option<String> {
        Some(format!("Bearer {t}"))
    }

    #[tokio::test]
    async fn bearer_comes_from_env_then_runner_mint_then_file_in_that_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("coord-device-jwt");
        let (env_t, mint_t, file_t) = (live("env"), live("mint"), live("file"));
        std::fs::write(&file, format!("{file_t}\n")).unwrap();

        // 1. All three present: the env token wins, the runner is not asked.
        let (base, seen) = stub_coord(0).await;
        let (mint_url, mint_bodies) = stub_mint(vec![mint_t.clone()]).await;
        let out = acquire_once(
            &base,
            sources(Some(env_t.clone()), None, &mint_url, Some(&file)),
        )
        .await;
        assert_eq!(out, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&env_t)]);
        assert!(
            mint_bodies.lock().unwrap().is_empty(),
            "env rung must short-circuit the mint"
        );

        // 2. No env: the runner mint wins over a live file token, and the
        //    declared tenant rides inside `args`.
        let (base, seen) = stub_coord(0).await;
        let (mint_url, mint_bodies) = stub_mint(vec![mint_t.clone()]).await;
        let out = acquire_once(&base, sources(None, Some("t-1"), &mint_url, Some(&file))).await;
        assert_eq!(out, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&mint_t)]);
        assert_eq!(
            *mint_bodies.lock().unwrap(),
            vec![serde_json::json!({"args": {"tenantId": "t-1"}})]
        );

        // 2b. No tenant declared: the mint body is `{"args":{}}`.
        let (base, _seen) = stub_coord(0).await;
        let (mint_url, mint_bodies) = stub_mint(vec![mint_t.clone()]).await;
        acquire_once(&base, sources(None, None, &mint_url, None)).await;
        assert_eq!(
            *mint_bodies.lock().unwrap(),
            vec![serde_json::json!({"args": {}})]
        );

        // 3. No env, runner unreachable: the live file token is used.
        let (base, seen) = stub_coord(0).await;
        let out = acquire_once(&base, sources(None, None, UNREACHABLE_MINT, Some(&file))).await;
        assert_eq!(out, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&file_t)]);
    }

    #[tokio::test]
    async fn no_bearer_when_the_file_token_is_expired_and_the_runner_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("coord-device-jwt");
        let expired = jwt("file", chrono::Utc::now().timestamp() - 3600);
        std::fs::write(&file, &expired).unwrap();

        let (base, seen) = stub_coord(0).await;
        // An expired env token is skipped too (validity, not presence).
        let out = acquire_once(
            &base,
            sources(Some(expired.clone()), None, UNREACHABLE_MINT, Some(&file)),
        )
        .await;
        assert_eq!(out, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn a_401_re_resolves_the_bearer_and_retries_once() {
        let (a, b) = (live("first"), live("second"));
        let (base, seen) = stub_coord(1).await;
        let (mint_url, _bodies) = stub_mint(vec![a.clone(), b.clone()]).await;
        let out = acquire_once(&base, sources(None, None, &mint_url, None)).await;
        assert_eq!(out, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&a), bearer(&b)]);
    }

    #[tokio::test]
    async fn a_401_with_no_new_credential_is_not_retried() {
        let a = live("only");
        let (base, seen) = stub_coord(5).await;
        let (mint_url, _bodies) = stub_mint(vec![a.clone()]).await;
        let out = acquire_once(&base, sources(None, None, &mint_url, None)).await;
        assert!(matches!(out, AcquireOutcome::Error(_)), "{out:?}");
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&a)]);
    }

    #[tokio::test]
    async fn a_cached_bearer_is_reused_across_writes() {
        let (base, seen) = stub_coord(0).await;
        let (mint_url, bodies) = stub_mint(vec![live("cached")]).await;
        let t = HttpTransport::with_sources(base, sources(None, None, &mint_url, None)).unwrap();
        for _ in 0..3 {
            t.acquire(ClaimRequestWire::for_symbol("m", "r", JsonValue::Null))
                .await;
        }
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "the mint must be asked once"
        );
    }

    #[tokio::test]
    async fn no_bearer_toward_a_cleartext_non_loopback_coord() {
        let t = HttpTransport::with_sources(
            "http://coord.example.invalid".to_string(),
            sources(Some(live("env")), None, UNREACHABLE_MINT, None),
        )
        .unwrap();
        assert_eq!(t.bearer(false).await, None);
    }
}
