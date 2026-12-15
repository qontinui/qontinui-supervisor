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

/// How long a token coord refused 401 is withheld from later writes (sent
/// anonymously instead) when re-resolving produced the same token again.
const REJECTED_BEARER_SECS: i64 = 60;

/// Real HTTP implementation. Constructed once per daemon and shared
/// across all per-file claim emitters.
///
/// Every claim write presents `Authorization: Bearer <device JWT>` resolved by
/// fleet's shared device-bearer cascade
/// ([`crate::fleet::resolve_device_bearer_cached_for`]): `$COORD_DEVICE_JWT`,
/// then `~/.qontinui/coord-device-jwt`, each only while unexpired, then a mint
/// from the PRIMARY runner's UI Bridge naming `$QONTINUI_TENANT_ID` when set.
/// That cascade carries the transport guard (no header to a cleartext
/// non-loopback base), the token cache and the negative cache. A 401 on a
/// credentialed write re-resolves once from the runner mint alone (bypassing
/// the cache and the seeded rungs, which would return the refused token), and
/// retries only with a DIFFERENT token; a token refused and re-resolved unchanged is
/// withheld for [`REJECTED_BEARER_SECS`]. The token is never logged and the
/// header value is marked sensitive.
pub struct HttpTransport {
    base_url: String,
    client: reqwest::Client,
    sources: crate::fleet::DeviceSources,
    /// A token coord refused that re-resolving handed back, and until when
    /// (unix secs) it is withheld.
    rejected: std::sync::Mutex<Option<(String, i64)>>,
}

impl HttpTransport {
    pub fn new(base_url: String) -> anyhow::Result<Self> {
        // The symbol watcher is a CLI subcommand outside the supervisor
        // config's `AmbientCoord` switch (its base comes from its own
        // variable), and its transport is built only once `machine.json`
        // resolved — so it reads this box's credential.
        Self::with_sources(
            base_url,
            crate::fleet::DeviceSources::for_access(&crate::config::AmbientCoord::Read),
        )
    }

    /// [`HttpTransport::new`] with explicit bearer sources (tests).
    pub(crate) fn with_sources(
        base_url: String,
        sources: crate::fleet::DeviceSources,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build()?;
        Ok(Self {
            base_url,
            client,
            sources,
            rejected: std::sync::Mutex::new(None),
        })
    }

    /// Whether `token` is the one coord refused and re-resolving returned.
    fn is_rejected(&self, token: &str, now: i64) -> bool {
        self.rejected
            .lock()
            .map(|g| matches!(g.as_ref(), Some((t, until)) if t == token && now < *until))
            .unwrap_or(false)
    }

    fn note_rejected(&self, token: String, now: i64) {
        if let Ok(mut g) = self.rejected.lock() {
            *g = Some((token, now + REJECTED_BEARER_SECS));
        }
    }

    /// The bearer to present now, or `None` (anonymous write).
    async fn bearer(&self) -> Option<String> {
        let (token, source) =
            crate::fleet::resolve_device_bearer_cached_for(&self.base_url, &self.sources).await;
        let token = token?;
        if self.is_rejected(&token, chrono::Utc::now().timestamp()) {
            debug!(
                "symbol_watcher: withholding the coord device JWT coord just refused \
                 (source: {source}) — claim write is anonymous"
            );
            return None;
        }
        debug!("symbol_watcher: presenting coord device JWT (source: {source})");
        Some(token)
    }

    /// POST `req` to `url` with the resolved bearer. On a 401 to a
    /// credentialed write, re-resolve once from the runner mint alone and retry
    /// when that yields a different token; an anonymous 401 is final.
    async fn post_claim(
        &self,
        url: &str,
        req: &ClaimRequestWire,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let sent = self.bearer().await;
        let resp = self.send_once(url, req, sent.as_deref()).await?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let Some(sent) = sent else {
            return Ok(resp);
        };
        let (fresh, _source) =
            crate::fleet::resolve_device_bearer_refreshed_for(&self.base_url, &self.sources).await;
        let now = chrono::Utc::now().timestamp();
        match fresh {
            Some(fresh) if fresh != sent => {
                debug!("symbol_watcher: coord answered 401 — retrying once with a re-resolved JWT");
                let retried = self.send_once(url, req, Some(&fresh)).await?;
                if retried.status() == reqwest::StatusCode::UNAUTHORIZED {
                    self.note_rejected(fresh, now);
                }
                Ok(retried)
            }
            _ => {
                self.note_rejected(sent, now);
                Ok(resp)
            }
        }
    }

    async fn send_once(
        &self,
        url: &str,
        req: &ClaimRequestWire,
        bearer: Option<&str>,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut rb = self.client.post(url).json(req);
        if let Some(token) = bearer {
            // The cascade shape-checks every token to base64url segments, so
            // this cannot fail on a token it returned; an invalid value is
            // dropped (anonymous) rather than failing the write.
            if let Ok(mut value) =
                reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            {
                value.set_sensitive(true);
                rb = rb.header(reqwest::header::AUTHORIZATION, value);
            }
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
    // Device-JWT bearer: fleet's cascade order, caches, and the 401 path.
    // These reach fleet's process-global bearer cache, so each holds
    // `fleet::BEARER_CACHE_TESTS` and starts from an empty cache.
    // -----------------------------------------------------------------------

    use crate::fleet::{clear_bearer_cache, DeviceSources, Seeded, BEARER_CACHE_TESTS};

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

    fn expired(sub: &str) -> String {
        jwt(sub, chrono::Utc::now().timestamp() - 3600)
    }

    /// Port 1 on the loopback: nothing listens, the connect is refused.
    const UNREACHABLE_RUNNER: &str = "http://127.0.0.1:1";

    type Seen = Arc<Mutex<Vec<Option<String>>>>;

    /// A stub coord recording each acquire's Authorization header. It answers
    /// 401 when `refuse(n, header)` says so for the n-th request (1-based),
    /// else `claimed`.
    async fn stub_coord(refuse: fn(usize, Option<&str>) -> bool) -> (String, Seen) {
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
                        g.push(auth.clone());
                        g.len()
                    };
                    if refuse(n, auth.as_deref()) {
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

    /// A stub runner whose invoke mint answers `tokens[i]` to its i-th call
    /// (the last repeated; `None` is the runner's unpaired `null`), recording
    /// each request body. Returns the runner BASE.
    async fn stub_runner(tokens: Vec<Option<String>>) -> (String, Arc<Mutex<Vec<JsonValue>>>) {
        let bodies: Arc<Mutex<Vec<JsonValue>>> = Arc::default();
        let b = bodies.clone();
        let app = axum::Router::new().route(
            "/ui-bridge/invoke/get_coord_device_token",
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
        (format!("http://127.0.0.1:{port}"), bodies)
    }

    /// Sources that resolve nothing, so the parse tests neither read the
    /// operator's env/file nor ask the box's real runner.
    fn no_sources() -> DeviceSources {
        DeviceSources::for_access(&crate::config::AmbientCoord::Ignore)
    }

    fn sources(env: Option<String>, file: Option<String>, runner: &str) -> DeviceSources {
        DeviceSources {
            seeded: Seeded::Fixed { env, file },
            ..DeviceSources::fixture(runner)
        }
    }

    fn transport(base: &str, src: DeviceSources) -> HttpTransport {
        HttpTransport::with_sources(base.to_string(), src).unwrap()
    }

    async fn write(t: &HttpTransport) -> AcquireOutcome {
        t.acquire(ClaimRequestWire::for_symbol("m", "r", JsonValue::Null))
            .await
    }

    fn bearer(t: &str) -> Option<String> {
        Some(format!("Bearer {t}"))
    }

    fn never(_: usize, _: Option<&str>) -> bool {
        false
    }

    #[tokio::test]
    async fn bearer_comes_from_env_then_file_then_runner_mint() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        let (env_t, file_t, mint_t) = (live("env"), live("file"), live("mint"));

        // 1. All three present: the env token wins, the runner is not asked.
        clear_bearer_cache();
        let (base, seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![Some(mint_t.clone())]).await;
        let t = transport(
            &base,
            sources(Some(env_t.clone()), Some(file_t.clone()), &runner),
        );
        assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&env_t)]);
        assert!(
            bodies.lock().unwrap().is_empty(),
            "env must short-circuit the mint"
        );

        // 2. Expired env: the live file token, still no mint.
        clear_bearer_cache();
        let (base, seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![Some(mint_t.clone())]).await;
        let t = transport(
            &base,
            sources(Some(expired("env")), Some(file_t.clone()), &runner),
        );
        write(&t).await;
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&file_t)]);
        assert!(bodies.lock().unwrap().is_empty());

        // 3. Both seeded rungs expired: the runner mint, default slot `{}`.
        clear_bearer_cache();
        let (base, seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![Some(mint_t.clone())]).await;
        let t = transport(
            &base,
            sources(Some(expired("env")), Some(expired("file")), &runner),
        );
        write(&t).await;
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&mint_t)]);
        assert_eq!(*bodies.lock().unwrap(), vec![serde_json::json!({})]);

        // 4. A declared tenant rides inside `args`.
        clear_bearer_cache();
        let (base, _seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![Some(mint_t.clone())]).await;
        let mut src = sources(None, None, &runner);
        src.tenant_id = Some("t-1".to_string());
        write(&transport(&base, src)).await;
        assert_eq!(
            *bodies.lock().unwrap(),
            vec![serde_json::json!({"args": {"tenantId": "t-1"}})]
        );
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn no_bearer_when_the_file_token_is_expired_and_the_runner_is_unreachable() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let (base, seen) = stub_coord(never).await;
        let t = transport(
            &base,
            sources(None, Some(expired("file")), UNREACHABLE_RUNNER),
        );
        assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![None]);
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn a_miss_is_cached_so_the_mint_is_asked_once_per_window() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let (base, seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![None]).await;
        let t = transport(&base, sources(None, None, &runner));
        for _ in 0..3 {
            write(&t).await;
        }
        assert_eq!(*seen.lock().unwrap(), vec![None, None, None]);
        assert_eq!(bodies.lock().unwrap().len(), 1, "the miss is remembered");
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn a_cached_hit_is_reused_across_writes() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let a = live("cached");
        let (base, seen) = stub_coord(never).await;
        let (runner, bodies) = stub_runner(vec![Some(a.clone())]).await;
        let t = transport(&base, sources(None, None, &runner));
        for _ in 0..3 {
            write(&t).await;
        }
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&a); 3]);
        assert_eq!(bodies.lock().unwrap().len(), 1, "the mint is asked once");
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn a_401_after_a_cached_hit_re_resolves_and_retries_with_the_new_token() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let (a, b) = (live("first"), live("second"));
        // Write 1 succeeds with A (cached); write 2's A is refused once.
        let (base, seen) = stub_coord(|n, _| n == 2).await;
        let (runner, bodies) = stub_runner(vec![Some(a.clone()), Some(b.clone())]).await;
        let t = transport(&base, sources(None, None, &runner));
        assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![bearer(&a), bearer(&a), bearer(&b)]
        );
        assert_eq!(
            bodies.lock().unwrap().len(),
            2,
            "one mint, one forced re-mint"
        );
        // The re-resolved token is now the cached one.
        write(&t).await;
        assert_eq!(seen.lock().unwrap().last().cloned().flatten(), bearer(&b));
        assert_eq!(bodies.lock().unwrap().len(), 2);
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn a_refused_env_token_falls_through_to_the_runner_mint() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let (env_t, mint_t) = (live("revoked-env"), live("minted"));
        // Coord refuses the first (env-credentialed) write only.
        let (base, seen) = stub_coord(|n, _| n == 1).await;
        let (runner, bodies) = stub_runner(vec![Some(mint_t.clone())]).await;
        let t = transport(&base, sources(Some(env_t.clone()), None, &runner));
        assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&env_t), bearer(&mint_t)]);
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "the refresh asked the mint"
        );
        // The minted token is now the cached one; the env token is not re-read.
        write(&t).await;
        assert_eq!(seen.lock().unwrap()[2], bearer(&mint_t));
        assert_eq!(bodies.lock().unwrap().len(), 1);
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn a_refused_token_that_re_resolves_unchanged_is_not_retried_and_then_withheld() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let a = live("refused");
        // Coord refuses any credentialed write, accepts anonymous ones.
        let (base, seen) = stub_coord(|_, auth| auth.is_some()).await;
        let (runner, bodies) = stub_runner(vec![Some(a.clone())]).await;
        let t = transport(&base, sources(None, None, &runner));
        let first = write(&t).await;
        assert!(matches!(first, AcquireOutcome::Error(_)), "{first:?}");
        for _ in 0..2 {
            assert_eq!(write(&t).await, AcquireOutcome::Claimed);
        }
        assert_eq!(*seen.lock().unwrap(), vec![bearer(&a), None, None]);
        assert_eq!(
            bodies.lock().unwrap().len(),
            2,
            "the refusal re-resolves once, not on every write"
        );
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn an_anonymous_401_does_not_force_a_re_resolve() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let (base, seen) = stub_coord(|_, _| true).await;
        let (runner, bodies) = stub_runner(vec![None]).await;
        let t = transport(&base, sources(None, None, &runner));
        assert!(matches!(write(&t).await, AcquireOutcome::Error(_)));
        assert_eq!(*seen.lock().unwrap(), vec![None]);
        assert_eq!(bodies.lock().unwrap().len(), 1, "no forced re-mint");
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn the_token_never_appears_in_an_error_outcome() {
        let _serial = BEARER_CACHE_TESTS.lock().await;
        clear_bearer_cache();
        let a = live("secret");
        let (base, _seen) = stub_coord(|_, _| true).await;
        let (runner, _bodies) = stub_runner(vec![Some(a.clone())]).await;
        let t = transport(&base, sources(None, None, &runner));
        match write(&t).await {
            AcquireOutcome::Error(e) => assert!(!e.contains(&a), "token leaked: {e}"),
            other => panic!("expected Error, got {other:?}"),
        }
        // A transport error (coord unreachable) does not carry it either.
        let t = transport(
            "http://127.0.0.1:1",
            sources(Some(a.clone()), None, &runner),
        );
        match write(&t).await {
            AcquireOutcome::Error(e) => assert!(!e.contains(&a), "token leaked: {e}"),
            other => panic!("expected Error, got {other:?}"),
        }
        clear_bearer_cache();
    }

    #[tokio::test]
    async fn no_bearer_toward_a_cleartext_non_loopback_coord() {
        let t = transport(
            "http://coord.example.invalid",
            sources(Some(live("env")), None, UNREACHABLE_RUNNER),
        );
        assert_eq!(t.bearer().await, None);
    }
}
