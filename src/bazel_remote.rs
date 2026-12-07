//! Row 10 Items 6-7 — bazel-remote HTTP client (CAS + AC).
//!
//! Thin REST client for the `qontinui-canonical-bazel-remote` container
//! (memory `proj_bazel_remote_deployment`). Used by the supervisor
//! build pool to:
//!
//! * **Item 6** — `GET /ac/<key>` before dispatching a build; a hit
//!   short-circuits the cargo invocation.
//! * **Item 7** — `PUT /cas/<sha>` (artifact) then `PUT /ac/<key>`
//!   (REAPI `ActionResult` protobuf) after a green build.
//!
//! ## Fail-open contract
//!
//! Per the Row 10 constraint *"don't break the existing timestamp-keyed
//! pool reuse path"*, every method here is best-effort: a timeout,
//! connection refused, 5xx, or malformed body is reported as
//! `Ok(None)` / `Err` that the caller treats as **cache miss** and
//! proceeds with a normal build. bazel-remote being down must never
//! fail or stall a build — it is a pure accelerator.
//!
//! Endpoint resolution: `QONTINUI_BAZEL_REMOTE_URL` env →
//! `BAZEL_REMOTE_HTTP_URL` env (the `qontinui-stack/.env` name) →
//! `http://127.0.0.1:9094` (the host-side default; an IPv4 literal, so
//! the client never dials `::1` first, and reachable under today's stack
//! compose binds, which all include `127.0.0.1`). Set
//! `QONTINUI_BAZEL_REMOTE_DISABLED=1` to hard-off the integration.
//!
//! ## Write credential
//!
//! When `QONTINUI_BAZEL_REMOTE_USER` and `QONTINUI_BAZEL_REMOTE_PASSWORD_FILE`
//! are both set, the two PUTs (`cas_put`, `ac_put`) send HTTP Basic
//! authentication; the password is the first line, trimmed, of that file
//! (keep it outside every repository). GETs stay unauthenticated. The
//! credential travels APART from the URL: any userinfo in the configured URL
//! is stripped before the URL is stored, because `base_url()` is served back
//! by `GET /builds/cache-stats` and a password inside it would leak there.
//! The file is read once, when the client is built, so a rotated password
//! takes effect at the next supervisor start.

use std::time::Duration;

use crate::reapi::ActionResult;

/// Host-side default: bazel-remote's HTTP port as `qontinui-stack` publishes
/// it, dialled on the IPv4 loopback literal so the client never tries `::1`
/// first. A `BAZEL_REMOTE_HTTP_URL` exported from the stack's `.env` wins over
/// it (resolution order below).
const DEFAULT_URL: &str = "http://127.0.0.1:9094";
/// Cache-hit path must stay well under the 2s done-criteria budget;
/// the AC HEAD/GET + CAS GET each get their own short timeout.
const AC_TIMEOUT: Duration = Duration::from_millis(1500);
const CAS_TIMEOUT: Duration = Duration::from_secs(30);

/// The inputs `from_env` reads, taken as plain values so the resolution can
/// be tested without touching process environment (cargo runs a crate's
/// tests on parallel threads, and env is process-global).
#[derive(Debug, Default, Clone)]
pub struct BazelRemoteInputs {
    /// `QONTINUI_BAZEL_REMOTE_URL`.
    pub url: Option<String>,
    /// `BAZEL_REMOTE_HTTP_URL`, consulted only when `url` is unset.
    pub fallback_url: Option<String>,
    /// `QONTINUI_BAZEL_REMOTE_USER`.
    pub user: Option<String>,
    /// `QONTINUI_BAZEL_REMOTE_PASSWORD_FILE`.
    pub password_file: Option<String>,
    /// `QONTINUI_BAZEL_REMOTE_DISABLED`.
    pub disabled: bool,
}

impl BazelRemoteInputs {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Build the inputs from any variable lookup, so tests can exercise the
    /// names, trimming and empty-filtering without touching process env.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let var = |k: &str| {
            lookup(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            url: var("QONTINUI_BAZEL_REMOTE_URL"),
            fallback_url: var("BAZEL_REMOTE_HTTP_URL"),
            user: var("QONTINUI_BAZEL_REMOTE_USER"),
            password_file: var("QONTINUI_BAZEL_REMOTE_PASSWORD_FILE"),
            disabled: lookup("QONTINUI_BAZEL_REMOTE_DISABLED")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
        }
    }
}

/// HTTP Basic credential for the two PUTs. `Debug` never prints the password.
#[derive(Clone)]
struct WriteCredential {
    user: String,
    password: String,
}

impl std::fmt::Debug for WriteCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteCredential")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Resolve the endpoint: `url` → `fallback_url` → [`DEFAULT_URL`], with any
/// trailing `/` and any userinfo (`user:password@`) removed.
pub fn resolve_base_url(url: Option<&str>, fallback_url: Option<&str>) -> String {
    let raw = url.or(fallback_url).unwrap_or(DEFAULT_URL);
    strip_userinfo(raw).trim_end_matches('/').to_string()
}

/// Drop `user[:password]@` from a URL, failing closed: everything after the
/// scheme up to and including the LAST `@` anywhere in the value goes.
///
/// No URL parse decides where the userinfo ends, because a password holding an
/// unencoded `/`, `?` or `#` can parse as a different, valid URL (`u:12/ss@h`
/// reads as host `u`, port `12`), which would keep the password. A host never
/// contains `@`, so whatever follows the last one is host and path, and nothing
/// of the userinfo can survive. The cost is that an `@` inside a path or query
/// cuts at that `@` instead, so the client dials whatever follows it — a
/// different host. A bazel-remote endpoint has no `@` in its path, and
/// [`BazelRemoteClient::from_inputs`] refuses the write credential for any
/// URL that carried an `@`, so a re-targeted host never receives it.
fn strip_userinfo(raw: &str) -> String {
    // A scheme is RFC 3986's `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` at
    // the very start; a `://` anywhere else (inside a password) is userinfo.
    let scheme_len = raw.find("://").filter(|&i| {
        let s = &raw[..i];
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let (scheme, rest) = match scheme_len {
        Some(i) => (&raw[..i + 3], &raw[i + 3..]),
        None => ("", raw),
    };
    match rest.rfind('@') {
        Some(at) => {
            tracing::warn!(
                "bazel-remote URL carried userinfo; it was removed (use \
                 QONTINUI_BAZEL_REMOTE_USER / QONTINUI_BAZEL_REMOTE_PASSWORD_FILE)"
            );
            format!("{scheme}{}", &rest[at + 1..])
        }
        None => raw.to_string(),
    }
}

/// True for an `https` URL, or one whose host is a loopback address,
/// `localhost`, or a tailnet address (100.64.0.0/10 or fd7a:115c:a1e0::/48)
/// — the transports where Basic auth is not expected to cross a network in
/// cleartext. 100.64.0.0/10 is RFC 6598 shared space, which Tailscale carries
/// inside WireGuard but a carrier-grade NAT does not: a remote reached over a
/// carrier-grade NAT address would receive the credential in cleartext, so do
/// not set a credential for one.
fn is_private_transport(base_url: &str) -> bool {
    let Ok(u) = url::Url::parse(base_url) else {
        return false;
    };
    if u.scheme() == "https" {
        return true;
    }
    match u.host() {
        Some(url::Host::Ipv4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || (a == 100 && (64..128).contains(&b))
        }
        Some(url::Host::Ipv6(ip)) => {
            // Tailscale's IPv6 range, fd7a:115c:a1e0::/48.
            let s = ip.segments();
            ip.is_loopback() || (s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0)
        }
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Read the write credential: both inputs set, the file readable, and its
/// first line non-blank — else `None` (PUTs go unauthenticated, fail-open).
fn resolve_credential(user: Option<&str>, password_file: Option<&str>) -> Option<WriteCredential> {
    let (user, path) = (user?, password_file?);
    if user.contains(':') {
        tracing::warn!(
            "QONTINUI_BAZEL_REMOTE_USER contains ':', which Basic auth cannot carry; \
             bazel-remote PUTs go unauthenticated"
        );
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let password = text.lines().next().unwrap_or("").trim().to_string();
            if password.is_empty() {
                tracing::warn!(
                    "QONTINUI_BAZEL_REMOTE_PASSWORD_FILE is empty; bazel-remote PUTs go unauthenticated"
                );
                None
            } else {
                Some(WriteCredential {
                    user: user.to_string(),
                    password,
                })
            }
        }
        Err(e) => {
            tracing::warn!(
                "QONTINUI_BAZEL_REMOTE_PASSWORD_FILE unreadable ({}); bazel-remote PUTs go unauthenticated",
                e.kind()
            );
            None
        }
    }
}

#[derive(Clone)]
pub struct BazelRemoteClient {
    base_url: String,
    http: reqwest::Client,
    enabled: bool,
    credential: Option<WriteCredential>,
}

impl BazelRemoteClient {
    pub fn from_env() -> Self {
        Self::from_inputs(&BazelRemoteInputs::from_env())
    }

    pub fn from_inputs(inputs: &BazelRemoteInputs) -> Self {
        let base_url = resolve_base_url(inputs.url.as_deref(), inputs.fallback_url.as_deref());
        let mut credential =
            resolve_credential(inputs.user.as_deref(), inputs.password_file.as_deref());
        let raw_url = inputs.url.as_deref().or(inputs.fallback_url.as_deref());
        if credential.is_some() && raw_url.is_some_and(|u| u.contains('@')) {
            // The URL carried an `@`: either userinfo (the credential belongs
            // in the two variables, not the URL) or an `@` in a path, which
            // stripping turns into a different host. Either way, do not send
            // the credential to whatever host is left.
            tracing::warn!(
                "bazel-remote write credential NOT used: the configured URL contained '@'"
            );
            credential = None;
        }
        if credential.is_some() && !is_private_transport(&base_url) {
            // Refuse rather than send the password in cleartext; the PUTs go
            // unauthenticated and the client stays fail-open.
            tracing::warn!(
                "bazel-remote write credential NOT used: {} is neither https, loopback \
                 nor a tailnet address, so Basic auth would cross the network in cleartext",
                base_url
            );
            credential = None;
        }
        // No proxy: the transport check above judges the host actually
        // dialled, and an env proxy (HTTP_PROXY / ALL_PROXY) would carry the
        // Basic credential to the proxy in cleartext instead.
        let http = match reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(800))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "bazel-remote client builder failed ({e}); using a minimal no-proxy client"
                );
                // Retry with no proxy rather than `Client::new()`, which would
                // honour the env proxy.
                match reqwest::Client::builder().no_proxy().build() {
                    Ok(c) => c,
                    Err(_) => {
                        // Last resort, as before this change: `Client::new()`,
                        // which may use an env proxy, so it gets no credential.
                        credential = None;
                        reqwest::Client::default()
                    }
                }
            }
        };
        Self {
            base_url,
            http,
            enabled: !inputs.disabled,
            credential,
        }
    }

    /// Attach the write credential, when one is configured, to a PUT.
    fn authorize(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.credential {
            Some(c) => req.basic_auth(&c.user, Some(&c.password)),
            None => req,
        }
    }

    /// The `bazel_remote` object `GET /builds/cache-stats` serves. Carries the
    /// stored URL (never any userinfo) and whether a write credential is set
    /// (never the credential).
    pub fn stats_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled(),
            "url": self.base_url(),
            "write_auth": self.credential.is_some(),
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /ac/<key>` → decoded `ActionResult` on a hit. `Ok(None)`
    /// for a clean miss (404) or any fail-open condition.
    pub async fn ac_get(&self, key: &str) -> Option<ActionResult> {
        if !self.enabled {
            return None;
        }
        let url = format!("{}/ac/{}", self.base_url, key);
        let resp = self.http.get(&url).timeout(AC_TIMEOUT).send().await.ok()?;
        if resp.status() != reqwest::StatusCode::OK {
            return None;
        }
        let body = resp.bytes().await.ok()?;
        match ActionResult::decode(&body) {
            Ok(ar) => Some(ar),
            Err(e) => {
                tracing::warn!(
                    "bazel-remote AC body at {} failed protobuf decode (treating as miss): {}",
                    key,
                    e
                );
                None
            }
        }
    }

    /// `GET /cas/<sha>` → blob bytes, or `None` (fail-open).
    pub async fn cas_get(&self, sha: &str) -> Option<bytes::Bytes> {
        if !self.enabled {
            return None;
        }
        let url = format!("{}/cas/{}", self.base_url, sha);
        let resp = self.http.get(&url).timeout(CAS_TIMEOUT).send().await.ok()?;
        if resp.status() != reqwest::StatusCode::OK {
            return None;
        }
        resp.bytes().await.ok()
    }

    /// `PUT /cas/<sha>` with the artifact bytes. Returns `true` on 2xx.
    /// Best-effort: a failed CAS write just means the next consumer
    /// rebuilds.
    pub async fn cas_put(&self, sha: &str, body: Vec<u8>) -> bool {
        if !self.enabled {
            return false;
        }
        let url = format!("{}/cas/{}", self.base_url, sha);
        match self
            .authorize(self.http.put(&url))
            .timeout(CAS_TIMEOUT)
            .body(body)
            .send()
            .await
        {
            Ok(r) => {
                if r.status().is_success() {
                    true
                } else {
                    tracing::warn!("bazel-remote CAS PUT {} rejected: HTTP {}", sha, r.status());
                    false
                }
            }
            Err(e) => {
                tracing::warn!("bazel-remote CAS PUT {} failed: {}", sha, e);
                false
            }
        }
    }

    /// `PUT /ac/<key>` with the serialized REAPI `ActionResult`.
    ///
    /// Item 7 contract: validation is ON server-side, so the body MUST
    /// be a valid `ActionResult` whose digests are already present in
    /// CAS — callers PUT CAS blobs *first*. Returns `true` on 2xx.
    pub async fn ac_put(&self, key: &str, ar: &ActionResult) -> bool {
        if !self.enabled {
            return false;
        }
        let url = format!("{}/ac/{}", self.base_url, key);
        match self
            .authorize(self.http.put(&url))
            .timeout(AC_TIMEOUT)
            .body(ar.encode())
            .send()
            .await
        {
            Ok(r) => {
                if r.status().is_success() {
                    true
                } else {
                    tracing::warn!(
                        "bazel-remote AC PUT {} rejected: HTTP {} (validation may have failed)",
                        key,
                        r.status()
                    );
                    false
                }
            }
            Err(e) => {
                tracing::warn!("bazel-remote AC PUT {} failed: {}", key, e);
                false
            }
        }
    }
}

impl Default for BazelRemoteClient {
    fn default() -> Self {
        Self::from_env()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::put,
        Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// `base64("u:p")` — the header a stub accepts.
    const BASIC_U_P: &str = "Basic dTpw";

    #[test]
    fn default_url_is_ipv4_loopback_and_resolution_order_holds() {
        let none = resolve_base_url(None, None);
        assert_eq!(none, "http://127.0.0.1:9094");
        let host = url::Url::parse(&none).unwrap();
        assert_eq!(host.host_str(), Some("127.0.0.1"));
        assert_eq!(
            resolve_base_url(Some("http://a:1/"), Some("http://b:2")),
            "http://a:1"
        );
        assert_eq!(resolve_base_url(None, Some("http://b:2/")), "http://b:2");
        // The client built from no inputs resolves the same default.
        let c = BazelRemoteClient::from_inputs(&BazelRemoteInputs::default());
        assert_eq!(c.base_url(), "http://127.0.0.1:9094");
        assert!(c.enabled());
    }

    #[test]
    fn only_https_loopback_and_tailnet_count_as_private_transport() {
        assert!(is_private_transport("http://127.0.0.1:9094"));
        assert!(is_private_transport("http://[::1]:9094"));
        assert!(is_private_transport("http://localhost:9094"));
        assert!(is_private_transport("https://cache.example:9094"));
        assert!(is_private_transport("http://100.64.0.1:9094"));
        assert!(is_private_transport("http://100.127.255.254:9094"));
        assert!(is_private_transport("http://[fd7a:115c:a1e0::1]:9094"));
        assert!(!is_private_transport("http://[fd7a:115c:a1e1::1]:9094"));
        assert!(!is_private_transport("http://100.128.0.1:9094"));
        assert!(!is_private_transport("http://100.63.0.1:9094"));
        assert!(!is_private_transport("http://10.0.0.5:9094"));
        assert!(!is_private_transport("not a url"));
    }

    #[test]
    fn userinfo_is_stripped_from_every_password_shape() {
        // Each password holds a character that ends the userinfo early under
        // a URL parser: an unencoded `/` (with a non-numeric and a numeric
        // prefix, the second of which parses as a valid port), `?` and `#`.
        for (raw, password, expected) in [
            ("http://u:pa/ss@h:1/x", "pa/ss", "http://h:1/x"),
            ("http://u:12/ss@h:1/x", "12/ss", "http://h:1/x"),
            ("http://u:p?ss@h:1", "p?ss", "http://h:1"),
            ("http://u:p#ss@h:1", "p#ss", "http://h:1"),
            ("http://u:12#ss@h:1", "12#ss", "http://h:1"),
            ("http://u:p@ss@h:1", "p@ss", "http://h:1"),
            ("weird://u:p@host:1/x", "u:p", "weird://host:1/x"),
            ("u:p@host:1", "u:p", "host:1"),
            ("u:a://b@h:1", "a://b", "h:1"),
        ] {
            let cut = strip_userinfo(raw);
            assert_eq!(cut, expected, "{raw}");
            assert!(
                !cut.contains(password) && !cut.contains('@'),
                "{raw} -> {cut}"
            );
        }
        assert_eq!(strip_userinfo("http://host:1"), "http://host:1");
    }

    #[test]
    fn a_credential_is_refused_for_cleartext_remotes_and_colon_users() {
        let pw = password_file("p\n");
        let path = pw.path().to_string_lossy().into_owned();
        let build = |url: &str, user: &str| {
            BazelRemoteClient::from_inputs(&BazelRemoteInputs {
                url: Some(url.into()),
                user: Some(user.into()),
                password_file: Some(path.clone()),
                ..Default::default()
            })
            .stats_json()["write_auth"]
                .clone()
        };
        assert_eq!(build("http://127.0.0.1:9094", "u"), true);
        assert_eq!(build("http://100.100.1.2:9094", "u"), true);
        assert_eq!(build("https://cache.example:9094", "u"), true);
        assert_eq!(build("http://10.0.0.5:9094", "u"), false);
        assert_eq!(build("http://127.0.0.1:9094", "u:x"), false);
    }

    #[test]
    fn an_empty_or_unreadable_password_file_leaves_puts_unauthenticated() {
        let empty = password_file("\n");
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created");
        for path in [
            empty.path().to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
        ] {
            let c = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
                url: Some("http://127.0.0.1:9094".into()),
                user: Some("u".into()),
                password_file: Some(path.clone()),
                ..Default::default()
            });
            assert_eq!(c.stats_json()["write_auth"], false, "{path}");
        }
    }

    /// A stub bazel-remote that answers 401 to a PUT unless it carries
    /// `Authorization: Basic base64(u:p)`, and counts the PUTs it accepted.
    /// Counts of the PUTs the stub accepted and rejected.
    #[derive(Clone, Default)]
    struct StubCounts {
        ok: Arc<AtomicUsize>,
        rejected: Arc<AtomicUsize>,
    }

    async fn spawn_stub() -> (u16, StubCounts) {
        async fn guarded(State(n): State<StubCounts>, headers: HeaderMap) -> StatusCode {
            match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                Some(BASIC_U_P) => {
                    n.ok.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
                _ => {
                    n.rejected.fetch_add(1, Ordering::SeqCst);
                    StatusCode::UNAUTHORIZED
                }
            }
        }
        let counts = StubCounts::default();
        let app = Router::new()
            .route("/cas/{sha}", put(guarded))
            .route("/ac/{key}", put(guarded))
            .with_state(counts.clone());
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (port, counts)
    }

    fn password_file(contents: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        f
    }

    #[tokio::test]
    async fn puts_carry_basic_auth_only_when_both_inputs_are_set() {
        let (port, counts) = spawn_stub().await;
        let (ok, rejected) = (counts.ok.clone(), counts.rejected.clone());
        let url = format!("http://127.0.0.1:{port}");
        let ar = ActionResult::default();

        // Neither input: both PUTs are refused, and the client stays fail-open
        // (false, never a panic or an Err surfacing to the caller).
        let anon = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(url.clone()),
            ..Default::default()
        });
        assert!(!anon.cas_put("aa", b"x".to_vec()).await);
        assert!(!anon.ac_put("bb", &ar).await);
        assert_eq!(ok.load(Ordering::SeqCst), 0);
        assert_eq!(anon.stats_json()["write_auth"], false);

        // User without a password file: still unauthenticated.
        let half = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(url.clone()),
            user: Some("u".into()),
            ..Default::default()
        });
        assert!(!half.cas_put("aa", b"x".to_vec()).await);

        // Password file without a user: still unauthenticated.
        let pw_only = password_file("p\n");
        let no_user = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(url.clone()),
            password_file: Some(pw_only.path().to_string_lossy().into_owned()),
            ..Default::default()
        });
        assert!(!no_user.ac_put("bb", &ar).await);
        // All four reached the stub and were refused there for lacking the
        // header, so `false` above is "sent unauthenticated", not "never sent".
        assert_eq!(rejected.load(Ordering::SeqCst), 4);
        assert_eq!(ok.load(Ordering::SeqCst), 0);

        // Both inputs: the first line of the file, trimmed, is the password.
        let pw = password_file("p  \nsecond-line-ignored\n");
        let authed = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(url.clone()),
            user: Some("u".into()),
            password_file: Some(pw.path().to_string_lossy().into_owned()),
            ..Default::default()
        });
        assert!(authed.cas_put("aa", b"x".to_vec()).await);
        assert!(authed.ac_put("bb", &ar).await);
        assert_eq!(ok.load(Ordering::SeqCst), 2);
        assert_eq!(authed.stats_json()["write_auth"], true);
        let debug = format!("{:?}", authed.credential);
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("\"p\""), "{debug}");
    }

    #[test]
    fn inputs_read_their_named_variables_trimmed_and_non_empty() {
        let env: std::collections::HashMap<&str, &str> = [
            ("QONTINUI_BAZEL_REMOTE_URL", "  http://a:1  "),
            ("BAZEL_REMOTE_HTTP_URL", "http://b:2"),
            ("QONTINUI_BAZEL_REMOTE_USER", " u "),
            ("QONTINUI_BAZEL_REMOTE_PASSWORD_FILE", "   "),
            ("QONTINUI_BAZEL_REMOTE_DISABLED", "TRUE"),
        ]
        .into_iter()
        .collect();
        let i = BazelRemoteInputs::from_lookup(|k| env.get(k).map(|v| v.to_string()));
        assert_eq!(i.url.as_deref(), Some("http://a:1"));
        assert_eq!(i.fallback_url.as_deref(), Some("http://b:2"));
        assert_eq!(i.user.as_deref(), Some("u"));
        assert_eq!(i.password_file, None, "a blank value counts as unset");
        assert!(i.disabled);

        for (v, want) in [("1", true), ("true", true), ("0", false), ("yes", false)] {
            let i = BazelRemoteInputs::from_lookup(|k| {
                (k == "QONTINUI_BAZEL_REMOTE_DISABLED").then(|| v.to_string())
            });
            assert_eq!(i.disabled, want, "{v}");
        }
        let none = BazelRemoteInputs::from_lookup(|_| None);
        assert_eq!(none.url, None);
        assert!(!none.disabled);
    }

    #[tokio::test]
    async fn gets_never_carry_the_write_credential() {
        async fn seen(State(n): State<Arc<AtomicUsize>>, headers: HeaderMap) -> StatusCode {
            // Each GET adds 1; one carrying a credential adds 1000 more, so
            // the final count proves both that the GETs arrived and that
            // none was authenticated.
            n.fetch_add(1, Ordering::SeqCst);
            if headers.contains_key("authorization") {
                n.fetch_add(1000, Ordering::SeqCst);
            }
            StatusCode::NOT_FOUND
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/cas/{sha}", axum::routing::get(seen))
            .route("/ac/{key}", axum::routing::get(seen))
            .with_state(hits.clone());
        let (listener, port) = crate::test_ports::held_ephemeral_tokio_listener().await;
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let pw = password_file("p\n");
        let authed = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(format!("http://127.0.0.1:{port}")),
            user: Some("u".into()),
            password_file: Some(pw.path().to_string_lossy().into_owned()),
            ..Default::default()
        });
        assert_eq!(authed.stats_json()["write_auth"], true);
        assert!(authed.ac_get("k").await.is_none());
        assert!(authed.cas_get("s").await.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_password_in_the_url_never_reaches_the_served_url() {
        let (port, _counts) = spawn_stub().await;
        let c = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
            url: Some(format!("http://u:sekrit@127.0.0.1:{port}/")),
            ..Default::default()
        });
        assert_eq!(c.base_url(), format!("http://127.0.0.1:{port}"));
        let body = c.stats_json().to_string();
        assert!(!body.contains("sekrit"), "{body}");
        assert!(!body.contains('@'), "{body}");
        // The URL is not a credential channel: with userinfo stripped and no
        // explicit credential, the PUT goes unauthenticated and is refused.
        assert!(!c.cas_put("aa", b"x".to_vec()).await);
    }

    #[tokio::test]
    async fn a_url_with_an_at_sign_never_receives_the_write_credential() {
        let (port, counts) = spawn_stub().await;
        let pw = password_file("p\n");
        // An `@` in the path re-targets the host on stripping (here onto the
        // loopback stub); the credential must not follow it there, nor be sent
        // alongside URL userinfo.
        for url in [
            format!("http://unrelated.invalid:1/p@127.0.0.1:{port}"),
            format!("http://x:y@127.0.0.1:{port}"),
        ] {
            let c = BazelRemoteClient::from_inputs(&BazelRemoteInputs {
                url: Some(url.clone()),
                user: Some("u".into()),
                password_file: Some(pw.path().to_string_lossy().into_owned()),
                ..Default::default()
            });
            assert_eq!(c.base_url(), format!("http://127.0.0.1:{port}"), "{url}");
            assert_eq!(c.stats_json()["write_auth"], false, "{url}");
            assert!(!c.cas_put("aa", b"x".to_vec()).await, "{url}");
        }
        assert_eq!(counts.rejected.load(Ordering::SeqCst), 2);
        assert_eq!(counts.ok.load(Ordering::SeqCst), 0);
    }
}
