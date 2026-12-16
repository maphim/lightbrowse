//! `lightbrowse-cdp` — headless Chromium backend, driven through the Chrome
//! DevTools Protocol (CDP) with a small hand-rolled JSON-RPC client.
//!
//! Design goals (in priority order):
//! 1. **Low RAM** — Chromium is spawned lazily (only when a page actually
//!    needs JS), killed when idle, and launched with memory-conservative
//!    flags (`--disable-gpu`, capped JS heap, no background services).
//! 2. **Full web support** — real JS rendering for SPA-heavy sites, then the
//!    rendered DOM is handed to the core extractors (same pipeline as fetch).
//! 3. **Zero magic deps** — the CDP client is ~250 lines over a websocket;
//!    no chromiumoxide, no browser driver.

use std::collections::{HashMap, VecDeque};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use lightbrowse_core::backend::BrowserBackend;
use lightbrowse_core::config::Config;
use lightbrowse_core::error::{Error, Result};
use lightbrowse_core::page::Page;
use lightbrowse_core::session::Session;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

static RPC_ID: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Persistent page connections
// ---------------------------------------------------------------------------

/// obscura-style CDP servers bind page state to the CONNECTION (each
/// websocket gets its own copy of the browser context, `connection_copy`), so
/// per-operation connections would each materialize a fresh blank document.
/// Chrome tolerates connect-per-call; obscura does not. Cache one websocket
/// per page endpoint and reuse it across navigate/evaluate/screenshot/click.
static PAGE_CONNS: std::sync::LazyLock<Mutex<HashMap<String, CdpWs>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Take the cached websocket for a page endpoint, opening one when absent.
async fn take_page_ws(ws_url: &str) -> Result<CdpWs> {
    if let Some(ws) = PAGE_CONNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(ws_url)
    {
        return Ok(ws);
    }
    let (ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| Error::Transport(format!("cdp connect: {e}")))?;
    Ok(ws)
}

/// Return a healthy websocket to the cache after a successful operation.
fn keep_page_ws(ws_url: &str, ws: CdpWs) {
    let mut map = PAGE_CONNS.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= 8 {
        // Evict an arbitrary idle connection when over budget; closing the
        // stream drops the socket.
        if let Some(key) = map.keys().next().cloned() {
            map.remove(&key);
        }
    }
    map.insert(ws_url.to_string(), ws);
}

/// Discard a cached websocket after a failed operation — the next call will
/// reconnect instead of reusing a broken stream.
fn drop_page_ws(ws_url: &str) {
    PAGE_CONNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(ws_url);
}

/// Drop every cached page websocket (browser reset / shutdown).
fn clear_page_ws() {
    PAGE_CONNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// A live browser tab kept open so actions (click/type/submit) can run
/// against the page an agent is currently looking at.
#[derive(Clone)]
pub struct ActivePage {
    pub port: u16,
    pub target_id: String,
    pub ws_url: String,
}

/// Per-session tab bookkeeping for the resource manager.
#[derive(Clone)]
pub struct TabInfo {
    pub page: ActivePage,
    /// Last activity (navigate/action) — used for LRU eviction.
    pub last_used: Instant,
    /// When the tab was created — for age reporting.
    pub created: Instant,
    /// URL the tab was created/navigated with — used to re-create the tab
    /// after a renderer crash (with_recovery).
    pub url: String,
}

/// One recorded action in the session trail (feed for runbook/save).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TrailStep {
    pub action: String,
    pub selector: Option<String>,
    /// Alternative ways to find the same element (id/name/placeholder/...).
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// Typed text (`type`) or the awaited substring (`wait_for`).
    pub text: Option<String>,
    pub key: Option<String>,
    pub ms: Option<u64>,
    /// True when `text` carried a secret and was deliberately withheld.
    #[serde(default)]
    pub secret: bool,
    /// Variable template resolved at replay time (e.g. `{{PASSWORD}}`).
    /// Never contains the secret itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    /// `wait_for` steps: await `location.href` containing this substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_contains: Option<String>,
    /// `wait_for` steps: explicit timeout budget (ms). `ms` mirrors it for
    /// readers that only know the legacy sleep-step shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// `wait_for` steps: JS expression condition (replay only — the audit
    /// log never stores it, only its length class via the step).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}

/// A replayable runbook step.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunbookStep {
    pub action: String,
    pub selector: Option<String>,
    #[serde(default)]
    pub fallbacks: Vec<String>,
    pub text: Option<String>,
    pub key: Option<String>,
    pub ms: Option<u64>,
    /// See [`TrailStep::secret`].
    #[serde(default)]
    pub secret: bool,
    /// See [`TrailStep::secret_ref`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    /// See [`TrailStep::url_contains`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_contains: Option<String>,
    /// See [`TrailStep::timeout_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// See [`TrailStep::expression`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}

/// Explicit step-sync condition for [`CdpBackend::wait_for`]: every set
/// field must hold (AND). At least one field is required. This replaces
/// blind sleeps in runbooks: the poll checks the live page every
/// `poll_ms` until the condition holds or `timeout_ms` elapses.
#[derive(Debug, Clone, Default)]
pub struct WaitCondition {
    /// A visible element matching this CSS selector exists (any frame).
    pub selector: Option<String>,
    /// `document.body.innerText` contains this substring.
    pub text: Option<String>,
    /// `location.href` contains this substring.
    pub url_contains: Option<String>,
    /// Arbitrary JS expression evaluating truthy (polled like the rest).
    pub expression: Option<String>,
    /// Hard deadline (ms). Surfaces clamp to 60_000; 0 = check once.
    pub timeout_ms: u64,
    /// Poll interval (ms), clamped to 50..=2000 by [`CdpBackend::wait_for`].
    pub poll_ms: u64,
}

impl WaitCondition {
    /// Human-readable list of the condition kinds present (audit detail —
    /// never carries the awaited text/expression itself).
    fn kinds(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.selector.is_some() {
            parts.push("selector");
        }
        if self.text.is_some() {
            parts.push("text");
        }
        if self.url_contains.is_some() {
            parts.push("url_contains");
        }
        if self.expression.is_some() {
            parts.push("expression");
        }
        parts.join("+")
    }

    fn is_empty(&self) -> bool {
        self.selector.is_none()
            && self.text.is_none()
            && self.url_contains.is_none()
            && self.expression.is_none()
    }
}

/// Default variable name for a withheld secret when no `secret_ref` is set.
const DEFAULT_SECRET_VAR: &str = "PASSWORD";

/// Build the trail step for a `type` action. When `secret` is set the literal
/// `text` is dropped and only a `{{PASSWORD}}` template is kept, so a password
/// can never be persisted in a runbook or returned by `runbook/get`.
fn type_trail_step(selector: &str, fallbacks: Vec<String>, text: &str, secret: bool) -> TrailStep {
    TrailStep {
        action: "type".into(),
        selector: Some(selector.to_string()),
        fallbacks,
        text: if secret { None } else { Some(text.to_string()) },
        key: None,
        ms: None,
        secret,
        secret_ref: if secret {
            Some(format!("{{{{{DEFAULT_SECRET_VAR}}}}}"))
        } else {
            None
        },
        url_contains: None,
        timeout_ms: None,
        expression: None,
    }
}

/// Extract the variable name from a secret template like `{{PASSWORD}}`.
fn secret_var_name(secret_ref: Option<&str>) -> &str {
    let raw = secret_ref.unwrap_or(DEFAULT_SECRET_VAR).trim();
    raw.strip_prefix("{{")
        .and_then(|s| s.strip_suffix("}}"))
        .unwrap_or(raw)
}

/// Field types whose value must never be echoed back or persisted.
fn is_secret_field(ftype: &str) -> bool {
    ftype.eq_ignore_ascii_case("password")
}

/// Redact a field value for a tool result: a password never round-trips.
fn redact_value(ftype: &str, value: &str) -> Value {
    if is_secret_field(ftype) {
        Value::Null
    } else {
        Value::String(value.to_string())
    }
}

/// Build a `type` result. A secret is reported as `value: null` with
/// `secret: true` — protecting storage is not enough if the response echoes the
/// value back into the tool/LLM context.
fn type_result(value: Value, secret: bool) -> Value {
    json!({
        "ok": true,
        "value": if secret { Value::Null } else { value },
        "secret": secret,
    })
}

/// Defense in depth for runbook reads (`runbook/get` on every surface):
/// a step flagged `secret` never returns a literal text, even if an older
/// or imported runbook somehow still carries one.
pub fn redact_secret_steps(steps: &mut Value) {
    let Some(arr) = steps.as_array_mut() else {
        return;
    };
    for step in arr.iter_mut() {
        let is_secret = step
            .get("secret")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_secret {
            if let Some(obj) = step.as_object_mut() {
                obj.insert("text".into(), Value::Null);
            }
        }
    }
}

/// Operation-audit rotation ceiling: past this size the file is rotated
/// to `<path>.1` (one generation kept) before the next append. Rotation is
/// explicit and bounded — reads never silently lose whole files.
pub const AUDIT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// JS truthiness for `wait_for` expression results (CDP returns by-value):
/// false/null/undefined/0/"" are not met; everything else is.
fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty() && s != "undefined",
        _ => true,
    }
}

/// Strip query/fragment from a URL for audit lines (queries routinely carry
/// tokens and search terms the audit log must not persist).
fn audit_url(url: &str) -> String {
    match url.find(['?', '#']) {
        Some(i) => url[..i].to_string(),
        None => url.to_string(),
    }
}

/// Append one JSONL line to the audit file (single O_APPEND write), rotating
/// to `<path>.1` first when over `max_bytes`. Parent dirs are created.
fn append_audit_line(path: &std::path::Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    if let Ok(md) = std::fs::metadata(path) {
        if md.len() >= max_bytes {
            let rotated = std::path::PathBuf::from(format!("{}.1", path.display()));
            let _ = std::fs::rename(path, &rotated);
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// CDP backend with lazy Chromium spawn + idle suspension.
pub struct CdpBackend {
    config: Config,
    inner: tokio::sync::Mutex<Option<CdpBrowser>>,
    /// Open tabs, keyed by session id. Each session gets its own tab so
    /// concurrent agents never step on each other's page state.
    tabs: tokio::sync::Mutex<HashMap<String, TabInfo>>,
    trail: Mutex<Vec<TrailStep>>,
    last_used: Mutex<Instant>,
    shutdown: CancellationToken,
    /// Runtime proxy override (set via `set_proxy`). Applied at Chromium
    /// launch; takes precedence over `config.proxy`.
    proxy_override: Mutex<Option<String>>,
    /// Highest Chromium RAM ever observed (MB) — for monitoring.
    peak_ram: std::sync::atomic::AtomicU64,
    /// Navigations performed since start.
    navigations: std::sync::atomic::AtomicU64,
    /// Recent programmatic downloads (last 200): url, saved path, bytes, ts.
    /// Lets agents confirm a download finished and see the final filename
    /// (after Chromium dedupe) instead of polling ~/Downloads (#25).
    recent_downloads: Arc<Mutex<VecDeque<Value>>>,
    /// Per-session network capture state, keyed by session id. Capture is
    /// session-scoped: one tab can never stop or read another tab's log.
    network_captures: Mutex<HashMap<String, NetworkCapture>>,
    /// Operation-audit sequence (per process; only bumped when an audit
    /// sink is configured).
    audit_seq: AtomicU64,
}

/// Live capture state for one session/tab.
struct NetworkCapture {
    token: CancellationToken,
    log: Arc<Mutex<VecDeque<Value>>>,
    active: Arc<std::sync::atomic::AtomicBool>,
}

impl CdpBackend {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            inner: tokio::sync::Mutex::new(None),
            tabs: tokio::sync::Mutex::new(HashMap::new()),
            trail: Mutex::new(Vec::new()),
            last_used: Mutex::new(Instant::now()),
            shutdown: CancellationToken::new(),
            proxy_override: Mutex::new(None),
            peak_ram: std::sync::atomic::AtomicU64::new(0),
            navigations: std::sync::atomic::AtomicU64::new(0),
            recent_downloads: Arc::new(Mutex::new(VecDeque::new())),
            network_captures: Mutex::new(HashMap::new()),
            audit_seq: AtomicU64::new(0),
        }
    }

    /// Named profile this backend was launched with (`--profile-name`),
    /// if any. Runbook save/replay use it for profile binding.
    pub fn profile_name(&self) -> Option<String> {
        self.config.profile_name.clone()
    }

    /// Change the proxy at runtime. The new proxy is applied the next time
    /// Chromium launches; if a browser is already running it is restarted so
    /// the change takes effect immediately. Pass `None` to go direct.
    ///
    /// The URL is validated up front (http/https/socks5/socks5h).
    pub async fn set_proxy(&self, proxy: Option<String>) -> lightbrowse_core::Result<()> {
        if let Some(p) = &proxy {
            lightbrowse_core::proxy::parse_proxy(p)?;
        }
        {
            let mut guard = self
                .proxy_override
                .lock()
                .map_err(|_| lightbrowse_core::Error::Transport("proxy lock poisoned".into()))?;
            if *guard == proxy {
                return Ok(());
            }
            *guard = proxy;
        }
        if self.is_running().await {
            tracing::info!("cdp: proxy changed — restarting Chromium");
            self.reset_browser().await;
        }
        Ok(())
    }

    /// Currently effective proxy URL (`None` = direct).
    pub fn proxy(&self) -> Option<String> {
        self.proxy_override
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.config.proxy.clone())
    }

    /// Start the idle watcher: after `idle_timeout_secs` without activity the
    /// Chromium process is killed and its RAM released. Call once after the
    /// backend is wrapped in an `Arc`.
    pub fn spawn_idle_watcher(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let idle = self.config.idle_timeout_secs;
        let token = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    // On shutdown (MCP process exit / Drop), kill Chromium so
                    // no headless orphan is left behind (macOS issue).
                    _ = token.cancelled() => {
                        tracing::info!("cdp: shutdown — cleaning up Chromium");
                        this.reset_browser().await;
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                let idle_elapsed = this
                    .last_used
                    .lock()
                    .map(|g| g.elapsed())
                    .unwrap_or_default();
                if idle_elapsed > Duration::from_secs(idle) {
                    this.suspend(idle).await;
                }
            }
        });
    }

    /// Reset browser state: kill any Chromium (alive or zombie), drop all
    /// tabs. Used when a connection dies so the next call starts fresh.
    pub async fn reset_browser(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(mut b) = guard.take() {
            if b.is_alive() {
                b.close_gracefully().await;
            } else {
                tracing::warn!("cdp: Chromium process was already dead — cleaned up");
            }
        }
        {
            let mut caps = self
                .network_captures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, c) in caps.drain() {
                c.token.cancel();
            }
        }
        self.tabs.lock().await.clear();
        // Page connections point at the dead browser — force reconnects.
        clear_page_ws();
    }

    /// Close Chromium gracefully (cookies flushed to the profile) and
    /// release its RAM. Called on idle timeout / shutdown.
    ///
    /// Re-checks `last_used` AFTER acquiring the browser lock: between the
    /// watcher's idle check and this lock, an action may have touched the
    /// backend or a fresh browser may have been spawned after a crash
    /// recovery — we must never kill that one (observed race: tab created
    /// 16:47:29 → suspended 16:47:31, i.e. a 1.8s-old browser killed).
    pub async fn suspend(&self, idle_secs: u64) {
        let mut guard = self.inner.lock().await;
        let still_idle = self
            .last_used
            .lock()
            .map(|g| g.elapsed() > Duration::from_secs(idle_secs))
            .unwrap_or(true);
        if !still_idle {
            tracing::debug!("cdp: idle suspend skipped — activity detected after check");
            return;
        }
        if let Some(b) = guard.take() {
            b.close_gracefully().await;
            self.tabs.lock().await.clear();
            tracing::info!("cdp: Chromium suspended (RAM released, cookies flushed)");
        }
    }

    /// Is a Chromium instance alive right now?
    pub async fn is_running(&self) -> bool {
        self.inner.lock().await.is_some()
    }

    /// Current RAM usage of the Chromium process tree (MB), or `None` when it
    /// cannot be measured (attached browser, unsupported platform) — callers
    /// must treat `None` as unknown, never as 0 MB.
    pub async fn memory_usage_mb(&self) -> Option<usize> {
        match self.inner.lock().await.as_ref() {
            Some(b) => b.memory_usage_mb(),
            None => None,
        }
    }

    /// Peak Chromium RAM observed (MB).
    pub fn peak_ram_mb(&self) -> u64 {
        self.peak_ram.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total navigations performed.
    pub fn navigate_count(&self) -> u64 {
        self.navigations.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn touch(&self) {
        if let Ok(mut g) = self.last_used.lock() {
            *g = Instant::now();
        }
    }

    /// Resource manager — mark a session's tab as recently used.
    async fn touch_tab(&self, session_id: &str) {
        let mut g = self.tabs.lock().await;
        if let Some(t) = g.get_mut(session_id) {
            t.last_used = Instant::now();
        }
    }

    /// Resource manager — current open tab count (per-session).
    pub async fn tab_count(&self) -> usize {
        self.tabs.lock().await.len()
    }

    /// Resource manager — snapshot of open tabs for monitoring (/health).
    pub async fn tabs_snapshot(&self) -> Vec<serde_json::Value> {
        self.tabs
            .lock()
            .await
            .iter()
            .map(|(sid, t)| {
                serde_json::json!({
                    "session": sid,
                    "age_secs": t.created.elapsed().as_secs_f64().round(),
                    "idle_secs": t.last_used.elapsed().as_secs_f64().round(),
                })
            })
            .collect()
    }

    /// Close the tab of one session (manual eviction). Returns an error when
    /// the session has no open tab.
    pub async fn close_tab(&self, session_id: &str) -> Result<()> {
        // Drop any network capture owned by this session so a later start is
        // not blocked by a stale entry.
        if let Some(c) = self
            .network_captures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        {
            c.token.cancel();
        }
        let page = {
            let mut tabs = self.tabs.lock().await;
            match tabs.remove(session_id) {
                Some(t) => t.page,
                None => {
                    return Err(Error::NotInitialized(format!(
                        "no open tab for session '{session_id}'"
                    )))
                }
            }
        };
        // The cached connection for this page is closing — drop it so the
        // next navigation opens a fresh one.
        drop_page_ws(&page.ws_url);
        let url = format!(
            "http://127.0.0.1:{}/json/close/{}",
            page.port, page.target_id
        );
        if let Err(e) = reqwest::Client::new().get(&url).send().await {
            // Engines without the HTTP /json/close endpoint (obscura serve)
            // are closed via Target.closeTarget over the browser websocket.
            if let Err(e2) = browser_target_rpc(
                page.port,
                "Target.closeTarget",
                json!({ "targetId": page.target_id }),
            )
            .await
            {
                tracing::warn!(
                    "cdp: close tab {session_id}: {e}; Target.closeTarget also failed: {e2}"
                );
            }
        }
        tracing::info!("cdp: closed tab of session {session_id}");
        Ok(())
    }

    /// Resource manager — evict the least-recently-used tab (LRU policy),
    /// never the one in `except`. Returns the evicted session id, if any.
    async fn evict_lru_tab(&self, except: Option<&str>) -> Option<String> {
        let victim = {
            let tabs = self.tabs.lock().await;
            tabs.iter()
                .filter(|(sid, _)| Some(sid.as_str()) != except)
                .min_by_key(|(_, t)| t.last_used)
                .map(|(sid, _)| sid.clone())
        };
        if let Some(ref v) = victim {
            self.close_tab(v).await.ok();
        }
        victim
    }

    /// Resource manager — RAM governor: while Chromium RAM exceeds the
    /// budget, evict idle tabs (never the one in `keep`) until we fit or
    /// only the kept tab remains.
    async fn enforce_ram_budget(&self, keep: &str) {
        let mut rounds = 0;
        loop {
            let Some(ram) = self.memory_usage_mb().await else {
                tracing::debug!("cdp: RAM unknown — skipping budget enforcement");
                break;
            };
            if ram <= self.config.memory_budget_mb || self.tab_count().await <= 1 || rounds >= 8 {
                break;
            }
            rounds += 1;
            match self.evict_lru_tab(Some(keep)).await {
                Some(victim) => tracing::warn!(
                    "cdp: RAM {ram} MB > budget {} MB — evicted LRU tab (session {victim})",
                    self.config.memory_budget_mb
                ),
                None => break,
            }
        }
    }

    /// Resolve the tab an action should target: the named session's tab, or
    /// (when `None`) the most-recently-used tab. Returns (session_id, page).
    /// Run a CDP operation with one self-healing retry. If the tab's
    /// renderer died mid-call (genuine ws reset — e.g. "Connection reset
    /// without closing handshake" after a heavy SPA like Teams OOMs its
    /// renderer), drop the dead tab, re-create it against its last URL and
    /// retry the operation once. Mirrors `navigate`'s reset-and-retry for
    /// the read-only tools (current/screenshot/evaluate).
    async fn with_recovery<T, F, Fut>(&self, session: Option<&str>, op: F) -> Result<T>
    where
        F: Fn(&ActivePage) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let (sid, active) = self.active_page(session).await?;
        match op(&active).await {
            Err(e) if is_recoverable_error(&e) => {
                let last_url = {
                    let tabs = self.tabs.lock().await;
                    tabs.get(&sid).map(|t| t.url.clone()).unwrap_or_default()
                };
                tracing::warn!(
                    "cdp: tab connection died ({e}) — re-creating tab for session {sid} and retrying once"
                );
                self.tabs.lock().await.remove(&sid);
                let active2 = self.ensure_page(&sid, &last_url).await?;
                // The fresh tab starts loading last_url asynchronously — give
                // it a moment to produce a document before the retry runs.
                wait_for_tab_ready(&active2.ws_url).await;
                op(&active2).await
            }
            other => other,
        }
    }

    async fn active_page(&self, session: Option<&str>) -> Result<(String, ActivePage)> {
        let tabs = self.tabs.lock().await;
        match session {
            Some(id) => tabs
                .get(id)
                .map(|t| (id.to_string(), t.page.clone()))
                .ok_or_else(|| {
                    Error::NotInitialized(format!(
                        "no tab for session '{id}' — navigate with engine=cdp first"
                    ))
                }),
            None => tabs
                .iter()
                .max_by_key(|(_, t)| t.last_used)
                .map(|(sid, t)| (sid.clone(), t.page.clone()))
                .ok_or_else(|| {
                    Error::NotInitialized("no active page — navigate with engine=cdp first".into())
                }),
        }
    }

    /// Session action trail (feed for `runbook/save`).
    pub fn trail(&self) -> Vec<TrailStep> {
        self.trail.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_trail(&self) {
        if let Ok(mut g) = self.trail.lock() {
            g.clear();
        }
    }

    /// Record a trail step (runbook feed) AND its operation-audit line.
    /// `text_len` is the typed length for `type` steps (the audit log never
    /// stores the text itself — only its length — so secrets and PII typed
    /// into forms cannot leak into the audit file).
    fn record_step(
        &self,
        step: TrailStep,
        session: Option<&str>,
        text_len: Option<usize>,
        ok: bool,
        duration_ms: u64,
    ) {
        self.audit(
            &step.action,
            session,
            None,
            step.selector.as_deref(),
            step.key.as_deref(),
            text_len,
            step.secret,
            ok,
            duration_ms,
        );
        if let Ok(mut g) = self.trail.lock() {
            g.push(step);
        }
    }

    /// Append one operation-audit event (JSONL) when a sink is configured
    /// (`--audit-log`). No-op otherwise. Audit failures never fail the
    /// action being audited — they are logged and dropped.
    ///
    /// `url=None` resolves the tab's cached URL without a JS round-trip.
    #[allow(clippy::too_many_arguments)]
    fn audit(
        &self,
        action: &str,
        session: Option<&str>,
        url: Option<&str>,
        selector: Option<&str>,
        detail: Option<&str>,
        text_len: Option<usize>,
        secret: bool,
        ok: bool,
        duration_ms: u64,
    ) {
        let Some(path) = &self.config.audit_log else {
            return;
        };
        let seq = self.audit_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let resolved_url = match url {
            Some(u) => Some(audit_url(u)),
            None => self.cached_tab_url(session).map(|u| audit_url(&u)),
        };
        let line = json!({
            "seq": seq,
            "ts_ms": ts_ms,
            "action": action,
            "session": session,
            "profile": self.config.profile_name,
            "url": resolved_url,
            "selector": selector,
            "detail": detail,
            "text_len": text_len,
            "secret": secret,
            "ok": ok,
            "duration_ms": duration_ms,
        })
        .to_string();
        if let Err(e) = append_audit_line(path, &line, AUDIT_MAX_BYTES) {
            tracing::warn!("cdp: audit append failed ({}): {e}", path.display());
        }
    }

    /// Best-effort cached URL for a tab (no JS evaluation — TabInfo tracks
    /// the last navigated URL per session).
    fn cached_tab_url(&self, session: Option<&str>) -> Option<String> {
        let tabs = self.tabs.try_lock().ok()?;
        match session {
            Some(sid) => tabs.get(sid).map(|t| t.url.clone()),
            None => tabs
                .values()
                .max_by_key(|t| t.last_used)
                .map(|t| t.url.clone()),
        }
    }

    /// Collect alternative selectors for an element (id, name, placeholder,
    /// aria-label) so replays survive small DOM changes. Searches across
    /// frames so iframe-hosted fields get fallbacks too.
    async fn collect_fallbacks(&self, selector: &str, session: Option<&str>) -> Vec<String> {
        let sel = serde_json::to_string(selector).unwrap_or_default();
        let (_, active) = match self.active_page(session).await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        eval_across_frames_value(
            active.port,
            &active.ws_url,
            &format!(
                "(() => {{ const el = document.querySelector({sel}); if (!el) return null;              const out = [];              if (el.id) out.push('#' + CSS.escape(el.id));              if (el.name) out.push(`[name=\"${{el.name}}\"]`);              if (el.placeholder) out.push(`[placeholder=\"${{el.placeholder}}\"]`);              if (el.getAttribute('aria-label')) out.push(`[aria-label=\"${{el.getAttribute('aria-label')}}\"]`);              return out.slice(0,3); }})()"
            ),
        )
        .await
        .and_then(|v| serde_json::from_value(v).map_err(|e| Error::Parse(e.to_string())))
        .unwrap_or_default()
    }
}

impl Drop for CdpBackend {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[async_trait]
impl lightbrowse_core::backend::ProxyControl for CdpBackend {
    async fn set_proxy(&self, proxy: Option<String>) -> Result<()> {
        CdpBackend::set_proxy(self, proxy).await
    }

    fn proxy(&self) -> Option<String> {
        CdpBackend::proxy(self)
    }
}

#[async_trait]
impl BrowserBackend for CdpBackend {
    fn name(&self) -> &'static str {
        "cdp"
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    async fn navigate(&self, session: &Session, url: &str) -> Result<Page> {
        let started = Instant::now();
        let mut result = self.try_navigate(session, url).await;
        if let Err(e) = &result {
            // Only surface an error when the FINAL retry fails: on redirect
            // chains (1drv.ms → onedrive.live.com) the DevTools connection
            // routinely closes mid-load while the navigation itself succeeds
            // (#26). Reset Chromium and retry once; verify the page rendered.
            if is_recoverable(e) {
                tracing::warn!("cdp: navigate failed ({e}) — resetting Chromium and retrying once");
                self.reset_browser().await;
                let retried = self.try_navigate(session, url).await;
                if let Ok(p) = &retried {
                    let rendered = !p.html.trim().is_empty() || !p.title.trim().is_empty();
                    if !rendered {
                        tracing::warn!(
                            "cdp: navigate retry succeeded but page looks empty ({} bytes, title {:?})",
                            p.html.len(),
                            p.title
                        );
                    }
                }
                result = retried;
            }
        }
        // Operation audit (navigate is audit-only: runbooks already start
        // from their saved URL, so it never enters the replay trail).
        self.audit(
            "navigate",
            Some(&session.id),
            Some(url),
            None,
            None,
            None,
            false,
            result.is_ok(),
            started.elapsed().as_millis() as u64,
        );
        result
    }
}

impl CdpBackend {
    /// Single navigation attempt (no retry) — see `navigate`.
    async fn try_navigate(&self, session: &Session, url: &str) -> Result<Page> {
        let active = self.ensure_page(&session.id, url).await?;
        // CDP pages advertise the REAL Chrome version (chrome_version_ua) so
        // version-gated sites (Slack, Google) don't block us — not the
        // session default that may lag behind the installed binary.
        let ua = self
            .inner
            .lock()
            .await
            .as_ref()
            .map(|b| b.user_agent.clone())
            .unwrap_or_else(|| session.user_agent.clone());
        let result = navigate_and_render(
            &active.ws_url,
            url,
            &ua,
            self.config.js_wait_ms,
            self.config.stealth,
            self.config.preload_script.as_deref(),
            self.config.download_dir.as_deref(),
        )
        .await;
        if result.is_ok() {
            if let Some(ram) = self.memory_usage_mb().await {
                if ram > self.config.memory_budget_mb {
                    tracing::warn!(
                        "cdp: actual Chromium RAM {ram} MB exceeds budget {} MB — evicting idle tabs",
                        self.config.memory_budget_mb
                    );
                    self.enforce_ram_budget(&session.id).await;
                }
            }
        }
        let (html, title, final_url) = result?;
        tracing::debug!(
            "TEMP nav ok title={title:?} url={final_url} len={}",
            html.len()
        );
        self.navigations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(ram) = self.memory_usage_mb().await {
            self.peak_ram
                .fetch_max(ram as u64, std::sync::atomic::Ordering::Relaxed);
        }
        self.touch();
        self.touch_tab(&session.id).await;
        Ok(Page {
            url: final_url,
            title,
            status: 200,
            headers: Default::default(),
            html,
            truncated: false,
            mime: Some("text/html".into()),
        })
    }

    /// Make sure Chromium is alive and a tab exists for `session_id`;
    /// returns that session's tab. Enforces the per-tab budget (max_tabs)
    /// with LRU eviction when the limit is hit.
    async fn ensure_page(&self, session_id: &str, url: &str) -> Result<ActivePage> {
        // Mark activity immediately: a navigate/action is starting (or a
        // crash-recovery is re-creating the tab). This makes the idle
        // watcher's re-check in `suspend()` skip killing the browser we're
        // about to use.
        self.touch();
        // The browser struct may be alive while the process is actually dead
        // (crashed/killed) — detect zombies FIRST so we never reuse a dead
        // tab's websocket (macOS: 'Connection refused' / 'closed connection').
        {
            let mut guard = self.inner.lock().await;
            if let Some(b) = guard.as_mut() {
                if !b.is_alive() {
                    drop(guard);
                    tracing::warn!("cdp: Chromium process dead but state alive — resetting");
                    self.reset_browser().await;
                }
            }
        }
        // Reuse this session's tab if it already has one.
        {
            let mut tabs = self.tabs.lock().await;
            if let Some(t) = tabs.get_mut(session_id) {
                t.last_used = Instant::now();
                tracing::debug!("cdp: reusing tab of session {session_id} for {url}");
                return Ok(t.page.clone());
            }
            // Resource manager: cap concurrent tabs (per-tab budget).
            let max_tabs = self.config.max_tabs.clamp(1, 16);
            if tabs.len() >= max_tabs {
                let victim = tabs
                    .iter()
                    .min_by_key(|(_, t)| t.last_used)
                    .map(|(sid, _)| sid.clone());
                drop(tabs);
                if let Some(v) = victim {
                    tracing::warn!(
                        "cdp: {max_tabs} tab limit reached — evicting LRU tab (session {v})"
                    );
                    self.close_tab(&v).await.ok();
                }
            }
        }
        tracing::debug!("cdp: creating new tab for {url}");
        let port = {
            let mut guard = self.inner.lock().await;
            if guard.is_none() {
                tracing::info!("cdp: spawning headless Chromium (lazy)");
                // Runtime proxy override (if any) wins over config.
                let mut cfg = self.config.clone();
                if let Ok(p) = self.proxy_override.lock() {
                    if let Some(proxy) = p.clone() {
                        cfg.proxy = Some(proxy);
                    }
                }
                // Spawn with one internal retry: right after a hard-killed
                // server, the profile can briefly contend with the dying
                // Chromium (stale socket / port race) and the endpoint may
                // not come up in time. The failed child is already killed by
                // spawn(), so a retry is safe and virtually always succeeds.
                let mut spawned = match &self.config.cdp_url {
                    Some(endpoint) => {
                        tracing::info!("cdp: attaching to existing Chrome at {endpoint}");
                        match CdpBrowser::attach(endpoint).await {
                            Ok(b) => Ok(b),
                            // Endpoint unreachable — if a managed CDP server
                            // binary is configured, spawn one and attach to it
                            // (the process becomes OURS: idle-killed).
                            Err(e) => match &self.config.cdp_binary {
                                Some(bin) => {
                                    tracing::info!(
                                        "cdp: {endpoint} unreachable ({e}) — spawning managed '{bin}'"
                                    );
                                    CdpBrowser::spawn_managed_cdp(bin, endpoint, &cfg).await
                                }
                                None => Err(e),
                            },
                        }
                    }
                    None => CdpBrowser::spawn(&cfg, self.shutdown.clone()).await,
                };
                if spawned.is_err() && self.config.cdp_url.is_none() {
                    tracing::warn!(
                        "cdp: Chromium spawn failed — retrying once after a short pause"
                    );
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    spawned = CdpBrowser::spawn(&cfg, self.shutdown.clone()).await;
                }
                *guard = Some(spawned?);
            }
            guard.as_ref().expect("just spawned").port
        };
        let http = reqwest::Client::new();
        // Prefer the DevTools HTTP endpoint (`/json/new`, Chrome-style); fall
        // back to `Target.createTarget` over the browser websocket for engines
        // that do not implement it (e.g. obscura's CDP serve).
        let target = match http
            .put(format!(
                "http://127.0.0.1:{port}/json/new?{}",
                urlencoding(url)
            ))
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(v) if v.get("webSocketDebuggerUrl").is_some() => v,
                other => {
                    tracing::debug!(
                        "cdp: /json/new unusable ({:?}) — falling back to Target.createTarget",
                        other.as_ref().map(|_| ()).err()
                    );
                    // Create a BLANK target: navigate_and_render issues the real
                    // Page.navigate right after. Creating with the final URL makes
                    // obscura-style engines start their own navigation inline,
                    // and the spawned re-navigation then resets the document
                    // under us (blank flash after load — DOM read races it).
                    browser_target_rpc(port, "Target.createTarget", json!({ "url": "about:blank" }))
                        .await?
                }
            },
            Err(e) => {
                tracing::debug!(
                    "cdp: /json/new unreachable ({e}) — falling back to Target.createTarget"
                );
                browser_target_rpc(port, "Target.createTarget", json!({ "url": "about:blank" }))
                    .await?
            }
        };
        let page_ws = target
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Transport("no page ws url".into()))?
            .to_string();
        let target_id = target
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let active = ActivePage {
            port,
            target_id,
            ws_url: page_ws,
        };
        self.tabs.lock().await.insert(
            session_id.to_string(),
            TabInfo {
                page: active.clone(),
                last_used: Instant::now(),
                created: Instant::now(),
                url: url.to_string(),
            },
        );
        tracing::info!(
            "cdp: tab created for session {session_id} (target={})",
            active.target_id
        );
        Ok(active)
    }

    /// The URL the currently-targeted tab is showing (via JS).
    pub async fn current_url(&self, session: Option<&str>) -> Option<String> {
        let (sid, active) = self.active_page(session).await.ok()?;
        let v = evaluate_js(&active.ws_url, "location.href").await.ok()?;
        self.touch_tab(&sid).await;
        v.as_str().map(|s| s.to_string())
    }

    /// Evaluate JS on the targeted tab; returns the result value.
    /// Audited as `evaluate` with only the expression LENGTH — the code
    /// itself may embed secrets and never reaches the audit file.
    pub async fn evaluate(&self, expr: &str, session: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let result = self
            .with_recovery(session, |active| {
                let ws_url = active.ws_url.clone();
                let expr = expr.to_string();
                async move { evaluate_js(&ws_url, &expr).await }
            })
            .await;
        if result.is_err() {
            tracing::warn!("cdp: evaluate called with no active page");
        }
        self.audit(
            "evaluate",
            session,
            None,
            None,
            Some(&format!("expr_len={}", expr.len())),
            None,
            false,
            result.is_ok(),
            started.elapsed().as_millis() as u64,
        );
        let v = result?;
        if let Ok((sid, _)) = self.active_page(session).await {
            self.touch();
            self.touch_tab(&sid).await;
        }
        Ok(v)
    }

    /// Poll the targeted tab until every condition in `cond` holds or the
    /// timeout elapses — the explicit step-sync primitive for runbooks.
    ///
    /// Semantics: checked immediately at t=0, then every `poll_ms`
    /// (clamped 50..=2000). Timeout is NOT an error: the result is
    /// `{ok:false, found:false, waited_ms, polls, timeout_ms}` so agents
    /// and runbook replay can branch on it (an `ok:true` on timeout would
    /// be a silent false-pass — exactly what this replaces). Every call
    /// records a `wait_for` trail step + one audit line, success or not,
    /// so `runbook/save` replays the sync point at the same place.
    pub async fn wait_for(&self, cond: &WaitCondition, session: Option<&str>) -> Result<Value> {
        if cond.is_empty() {
            return Err(Error::Unsupported(
                "wait_for requires one of selector/text/url_contains/expression".into(),
            ));
        }
        let timeout_ms = cond.timeout_ms.min(60_000);
        let poll_ms = cond.poll_ms.clamp(50, 2_000);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(timeout_ms);
        let (sid, active) = self.active_page(session).await?;

        let mut polls: u64 = 0;
        let mut found = false;
        loop {
            polls += 1;
            if self.wait_condition_met(cond, &active).await {
                found = true;
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remain = deadline - now;
            tokio::time::sleep(remain.min(Duration::from_millis(poll_ms))).await;
        }
        let waited_ms = started.elapsed().as_millis() as u64;

        self.touch();
        self.touch_tab(&sid).await;
        self.record_step(
            TrailStep {
                action: "wait_for".into(),
                selector: cond.selector.clone(),
                fallbacks: Vec::new(),
                text: cond.text.clone(),
                key: None,
                ms: Some(timeout_ms),
                secret: false,
                secret_ref: None,
                url_contains: cond.url_contains.clone(),
                timeout_ms: Some(timeout_ms),
                expression: cond.expression.clone(),
            },
            Some(&sid),
            cond.text.as_ref().map(|t| t.len()),
            found,
            waited_ms,
        );

        Ok(json!({
            "ok": found,
            "found": found,
            "waited_ms": waited_ms,
            "polls": polls,
            "timeout_ms": timeout_ms,
            "condition": cond.kinds(),
        }))
    }

    /// One poll of every set condition (AND). Poll errors (navigating,
    /// renderer gone) count as "not yet" — the deadline decides.
    async fn wait_condition_met(&self, cond: &WaitCondition, active: &ActivePage) -> bool {
        if let Some(sel) = &cond.selector {
            let sel_json = serde_json::to_string(sel).unwrap_or_default();
            let expr = format!(
                "(() => {{ const els = document.querySelectorAll({sel_json}); \
                 for (const el of els) {{ \
                   const r = el.getBoundingClientRect(); \
                   if (r.width < 1 || r.height < 1) continue; \
                   const cs = getComputedStyle(el); \
                   if (cs.visibility === 'hidden' || cs.display === 'none') continue; \
                   return true; }} \
                 return false; }})()"
            );
            match eval_across_frames_value(active.port, &active.ws_url, &expr).await {
                Ok(v) if v.as_bool() == Some(true) => {}
                _ => return false,
            }
        }
        if let Some(text) = &cond.text {
            let t_json = serde_json::to_string(text).unwrap_or_default();
            let expr = format!(
                "(() => !!(document.body && document.body.innerText.includes({t_json})))()"
            );
            match evaluate_js(&active.ws_url, &expr).await {
                Ok(v) if v.as_bool() == Some(true) => {}
                _ => return false,
            }
        }
        if let Some(u) = &cond.url_contains {
            let u_json = serde_json::to_string(u).unwrap_or_default();
            let expr = format!("(() => location.href.includes({u_json}))()");
            match evaluate_js(&active.ws_url, &expr).await {
                Ok(v) if v.as_bool() == Some(true) => {}
                _ => return false,
            }
        }
        if let Some(expr) = &cond.expression {
            match evaluate_js(&active.ws_url, expr).await {
                Ok(v) if js_truthy(&v) => {}
                _ => return false,
            }
        }
        true
    }

    /// All cookies visible to the browser session (including httpOnly and
    /// SameSite), via CDP `Network.getAllCookies` on the active tab. Lets
    /// agents export a session to replay it with curl or another tool —
    /// `document.cookie` only exposes non-httpOnly cookies.
    pub async fn cookies(&self, session: Option<&str>) -> Result<Value> {
        let (sid, active) = self.active_page(session).await?;
        let mut ws = take_page_ws(&active.ws_url).await?;
        let result: Result<Value> = async {
            let v = rpc_expect(&mut ws, "Network.getAllCookies", json!({})).await?;
            Ok(v.get("cookies").cloned().unwrap_or(Value::Null))
        }
        .await;
        match &result {
            Ok(_) => keep_page_ws(&active.ws_url, ws),
            Err(_) => drop_page_ws(&active.ws_url),
        }
        let v = result?;
        self.touch();
        self.touch_tab(&sid).await;
        Ok(v)
    }

    /// Trigger a programmatic download of `url` on the active tab and wait
    /// for the file to land in the configured download directory.
    /// Returns the saved path and size, or a descriptive error.
    pub async fn download(
        &self,
        url: &str,
        filename: Option<&str>,
        session: Option<&str>,
    ) -> Result<Value> {
        // A requested filename must stay inside the download directory.
        let filename = match filename {
            Some(f) => Some(safe_download_name(f).ok_or_else(|| {
                Error::Transport(format!(
                    "unsafe download filename '{f}' — path separators, '..' and absolute paths are rejected"
                ))
            })?),
            None => None,
        };
        let (sid, active) = self.active_page(session).await?;
        let dir = self
            .config
            .download_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("lightbrowse-downloads"));
        std::fs::create_dir_all(&dir).ok();
        // Files present before the click — the new download is any file that
        // appears after this snapshot.
        let before: std::collections::HashSet<std::path::PathBuf> = std::fs::read_dir(&dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        let mut ws = take_page_ws(&active.ws_url).await?;
        // Set the download behavior on THIS connection, right before the
        // click — and KEEP the connection open until the file lands. Chrome
        // decides the save path asynchronously after the click; if the
        // connection that called setDownloadBehavior closes first, the
        // behavior reverts and the file silently lands in ~/Downloads
        // instead (verified live on Chrome 149). With the page-connection
        // cache the same connection is reused, which keeps the behavior
        // active for obscura-style servers too.
        match rpc_expect(
            &mut ws,
            "Browser.setDownloadBehavior",
            json!({ "behavior": "allow", "downloadPath": dir.display().to_string() }),
        )
        .await
        {
            Ok(v) => tracing::debug!("cdp: download(): setDownloadBehavior ok ({v})"),
            Err(e) => tracing::warn!("cdp: download: setDownloadBehavior failed: {e}"),
        }
        let eval_res = rpc_expect(
            &mut ws,
            "Runtime.evaluate",
            json!({
                "expression": format!(
                    "(() => {{ let a = document.getElementById('__lb_download_anchor'); \
                     if (!a) {{ a = document.createElement('a'); a.id = '__lb_download_anchor'; \
                     a.style.cssText = 'position:fixed;left:0;top:0;width:1px;height:1px;opacity:0;'; \
                     document.body.appendChild(a); }} \
                     a.href = {url_json}; a.download = {file_json}; \
                     a.dispatchEvent(new MouseEvent('click', {{bubbles: true, cancelable: true, view: window}})); \
                     return 'triggered'; }})()",
                    url_json = serde_json::to_string(url).unwrap_or_default(),
                    file_json = serde_json::to_string(filename.as_deref().unwrap_or("")).unwrap_or_default()
                ),
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await;
        match &eval_res {
            Ok(v) => tracing::debug!("cdp: download click triggered on {}: {v}", active.ws_url),
            Err(e) => tracing::warn!("cdp: download click evaluate failed: {e}"),
        }
        let _ = eval_res?;
        self.touch();
        self.touch_tab(&sid).await;
        // Poll the download dir for a new file (up to 60s) while keeping the
        // ws open so the download behavior stays in effect.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut last = Err(Error::Transport(format!(
            "download: no file appeared in {} within 60s",
            dir.display()
        )));
        while Instant::now() < deadline {
            let now: std::collections::HashSet<std::path::PathBuf> = std::fs::read_dir(&dir)
                .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
                .unwrap_or_default();
            let fresh: Vec<_> = now
                .difference(&before)
                .filter(|p| !p.extension().map(|e| e == "crdownload").unwrap_or(false))
                .collect();
            if !fresh.is_empty() {
                let path = fresh[0].clone();
                // Wait for the file to finish (size stable across 2 reads —
                // Chrome writes in chunks; a partial read would report a
                // truncated size).
                let mut stable = 0usize;
                let mut prev_size = 0u64;
                for _ in 0..8 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    if size == prev_size && size > 0 {
                        stable += 1;
                        if stable >= 2 {
                            break;
                        }
                    } else {
                        stable = 0;
                        prev_size = size;
                    }
                }
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                // Honor the requested filename by renaming after the download
                // completes — the `download` attribute is only a hint and is
                // ignored on cross-origin URLs, so renaming is deterministic.
                let final_path = match filename.as_deref() {
                    Some(name)
                        if !name.is_empty()
                            && name
                                != path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default() =>
                    {
                        let target = dir.join(name);
                        let target = if target.exists() {
                            // avoid overwriting an existing file with a (N) suffix
                            let (stem, ext) = match name.rsplit_once('.') {
                                Some((s, e)) => (s.to_string(), format!(".{e}")),
                                None => (name.to_string(), String::new()),
                            };
                            let mut n = 1usize;
                            loop {
                                let cand = dir.join(format!("{stem} ({n}){ext}"));
                                if !cand.exists() {
                                    break cand;
                                }
                                n += 1;
                            }
                        } else {
                            target
                        };
                        let _ = std::fs::rename(&path, &target);
                        target
                    }
                    _ => path,
                };
                let size = std::fs::metadata(&final_path)
                    .map(|m| m.len())
                    .unwrap_or(size);
                last = Ok(json!({
                    "ts": now_ms(),
                    "url": url,
                    "saved": final_path.display().to_string(),
                    "bytes": size,
                    "dir": dir.display().to_string(),
                    "session": sid.clone()
                }));
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        keep_page_ws(&active.ws_url, ws);
        if let Ok(event) = &last {
            let mut log = self
                .recent_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if log.len() >= 200 {
                log.pop_front();
            }
            log.push_back(event.clone());
        }
        last
    }

    /// Recent programmatic downloads (last 200), newest first. Each entry:
    /// ts, url, saved (final filename after Chromium dedupe), bytes, dir.
    pub fn downloads(&self) -> Vec<Value> {
        let log = self
            .recent_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        log.iter().rev().cloned().collect()
    }

    /// Start (`enable=true`) or stop (`enable=false`) a network capture on
    /// the tab for `session`. Capture is PER SESSION: stopping or reading one
    /// session can never affect another. While capturing, a background task
    /// holds a DevTools connection open and records requests/responses/failures
    /// (url, method, status, mime) into a bounded ring buffer tagged with the
    /// session id — for SPA API discovery (#31) and auth-flow analysis (#29).
    pub async fn network_capture(&self, enable: bool, session: Option<&str>) -> Result<Value> {
        let (sid, active) = self.active_page(session).await?;
        // Decide under the lock, then release it BEFORE any await so this
        // future stays Send (axum handlers require that).
        enum Plan {
            Stopped(usize),
            Already(bool, usize),
            Start,
        }
        type StartState = (
            CancellationToken,
            Arc<Mutex<VecDeque<Value>>>,
            Arc<std::sync::atomic::AtomicBool>,
        );
        let mut started: Option<StartState> = None;
        let plan = {
            let mut caps = self
                .network_captures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !enable {
                // Stop keeps the entry (and its log) for inspection; a later
                // start replaces it.
                Plan::Stopped(match caps.get(&sid) {
                    Some(c) => {
                        c.token.cancel();
                        c.active.store(false, Ordering::Relaxed);
                        c.log.lock().unwrap_or_else(|e| e.into_inner()).len()
                    }
                    None => 0,
                })
            } else if let Some(_c) = caps.get(&sid).filter(|c| c.active.load(Ordering::Relaxed)) {
                let n = _c.log.lock().unwrap_or_else(|e| e.into_inner()).len();
                Plan::Already(true, n)
            } else {
                // No entry, or a stale one whose loop already ended: (re)create
                // so capture can restart and stale events are not returned.
                if let Some(old) = caps.remove(&sid) {
                    old.token.cancel();
                }
                let token = CancellationToken::new();
                let log: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
                let active_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
                caps.insert(
                    sid.clone(),
                    NetworkCapture {
                        token: token.clone(),
                        log: log.clone(),
                        active: active_flag.clone(),
                    },
                );
                started = Some((token, log, active_flag));
                Plan::Start
            }
        };
        match plan {
            Plan::Stopped(events) => {
                Ok(json!({ "capturing": false, "events": events, "session": sid }))
            }
            Plan::Already(capturing, n) => {
                Ok(json!({ "capturing": capturing, "events": n, "session": sid }))
            }
            Plan::Start => {
                let ws_url = active.ws_url.clone();
                self.touch_tab(&sid).await;
                let sid_for_task = sid.clone();
                if let Some((token, log, active_flag)) = started {
                    tokio::spawn(async move {
                        let res = network_capture_loop(&ws_url, &log, &token, &sid_for_task).await;
                        if let Err(e) = res {
                            tracing::warn!("cdp: network capture ended: {e}");
                        }
                        active_flag.store(false, Ordering::Relaxed);
                    });
                }
                Ok(json!({ "capturing": true, "events": 0, "session": sid }))
            }
        }
    }

    /// Captured events (newest first). `Some(session)` returns only that
    /// session's log; `None` aggregates every session (HTTP/legacy callers).
    pub fn network_log(&self, session: Option<&str>) -> Vec<Value> {
        let caps = self
            .network_captures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Value> = match session {
            Some(s) => caps
                .get(s)
                .map(|c| {
                    c.log
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .rev()
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            None => caps
                .values()
                .flat_map(|c| {
                    c.log
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .rev()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect(),
        };
        out.sort_by_key(|v| v.get("ts").and_then(|t| t.as_u64()).unwrap_or(0));
        out.reverse();
        out
    }

    /// Whether a network capture is running for `session` (`None` = any).
    pub fn network_capturing(&self, session: Option<&str>) -> bool {
        let caps = self
            .network_captures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match session {
            Some(s) => caps
                .get(s)
                .map(|c| c.active.load(Ordering::Relaxed))
                .unwrap_or(false),
            None => caps.values().any(|c| c.active.load(Ordering::Relaxed)),
        }
    }

    /// Clear captured events for `session` (`None` = all sessions).
    pub fn network_log_clear(&self, session: Option<&str>) {
        let caps = self
            .network_captures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match session {
            Some(s) => {
                if let Some(c) = caps.get(s) {
                    c.log.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
            }
            None => {
                for c in caps.values() {
                    c.log.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
            }
        }
    }
    /// pressed → released at the element's center), which is far harder for
    /// anti-bot systems to flag than `el.click()`. Works across iframes
    /// (selectors are resolved in every frame; coordinates are viewport
    /// based so the CDP mouse events land correctly).
    pub async fn click(&self, selector: &str, session: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let sel = serde_json::to_string(selector).map_err(|e| Error::Parse(e.to_string()))?;
        let (sid, active) = self.active_page(session).await?;
        let fe = eval_across_frames(
            active.port,
            &active.ws_url,
            &format!(
                "(() => {{ const els = document.querySelectorAll({sel}); \
                 for (const el of els) {{ \
                   const r = el.getBoundingClientRect(); \
                   if (r.width < 1 || r.height < 1) continue; \
                   const cs = getComputedStyle(el); \
                   if (cs.visibility === 'hidden' || cs.display === 'none') continue; \
                   el.scrollIntoView({{block:'center'}}); \
                   const r2 = el.getBoundingClientRect(); \
                   return {{x: r2.x + r2.width/2, y: r2.y + r2.height/2, tag: el.tagName.toLowerCase()}}; \
                 }} \
                 return null; }})()"
            ),
        )
        .await;
        let fe = match fe {
            Ok(v) => v,
            Err(e) => {
                self.audit(
                    "click",
                    Some(&sid),
                    None,
                    Some(selector),
                    None,
                    None,
                    false,
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(e);
            }
        };
        let point = &fe.value;
        let x = point.get("x").and_then(|v| v.as_f64());
        let y = point.get("y").and_then(|v| v.as_f64());
        let Some((mut x, mut y)) = x.zip(y) else {
            // Audit the failure too: a missing selector is the most common
            // agent-probing path and must leave evidence, not silence.
            self.audit(
                "click",
                Some(&sid),
                None,
                Some(selector),
                None,
                None,
                false,
                false,
                started.elapsed().as_millis() as u64,
            );
            return Ok(json!({"ok": false, "reason": "element not found"}));
        };
        // When the element lives in an iframe, its rect is frame-relative —
        // add the iframe's own offset in the top viewport so the mouse event
        // lands on the real element.
        if let Some(fid) = &fe.frame_id {
            tracing::debug!("cdp: element found in frame {fid}");
            // Cached page connection — obscura-style servers keep page state
            // per connection, so reuse instead of connecting per call.
            if let Ok(mut ws) = take_page_ws(&active.ws_url).await {
                let got = iframe_viewport_offset(&mut ws, fid).await;
                match got {
                    Some((ox, oy)) => {
                        tracing::debug!("cdp: iframe offset ({ox}, {oy})");
                        x += ox;
                        y += oy;
                        keep_page_ws(&active.ws_url, ws);
                    }
                    None => {
                        tracing::warn!("cdp: could not compute iframe offset for frame {fid}");
                        drop_page_ws(&active.ws_url);
                    }
                }
            }
        }
        let tag = point
            .get("tag")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut ws = take_page_ws(&active.ws_url).await?;
        for (typ, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            if let Err(e) = rpc_expect(
                &mut ws,
                "Input.dispatchMouseEvent",
                json!({
                    "type": typ,
                    "x": x.round() as u64,
                    "y": y.round() as u64,
                    "button": "left",
                    "buttons": buttons,
                    "clickCount": 1
                }),
            )
            .await
            {
                drop_page_ws(&active.ws_url);
                self.audit(
                    "click",
                    Some(&sid),
                    None,
                    Some(selector),
                    None,
                    None,
                    false,
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(e);
            }
        }
        let _ = ws.close(None).await;
        self.touch();
        self.touch_tab(&sid).await;
        let fallbacks = self.collect_fallbacks(selector, session).await;
        self.record_step(
            TrailStep {
                action: "click".into(),
                selector: Some(selector.to_string()),
                fallbacks,
                text: None,
                key: None,
                ms: None,
                secret: false,
                secret_ref: None,
                url_contains: None,
                timeout_ms: None,
                expression: None,
            },
            Some(&sid),
            None,
            true,
            started.elapsed().as_millis() as u64,
        );
        Ok(json!({ "ok": true, "tag": tag, "x": x.round() as u64, "y": y.round() as u64 }))
    }

    /// Click at raw viewport coordinates (CSS px, top-left origin) — the
    /// "human pointing" action for SoM/vision agents. Dispatches a real
    /// mouseMoved → pressed → released sequence at the given point.
    pub async fn click_at(&self, x: f64, y: f64, session: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let (sid, active) = self.active_page(session).await?;
        if x < 0.0 || y < 0.0 {
            self.audit(
                "click_at",
                Some(&sid),
                None,
                None,
                Some(&format!("{x},{y}")),
                None,
                false,
                false,
                started.elapsed().as_millis() as u64,
            );
            return Ok(json!({ "ok": false, "reason": "coordinates must be >= 0" }));
        }
        let mut ws = take_page_ws(&active.ws_url).await?;
        let (rx, ry) = (x.round() as u64, y.round() as u64);
        for (typ, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            if let Err(e) = rpc_expect(
                &mut ws,
                "Input.dispatchMouseEvent",
                json!({
                    "type": typ,
                    "x": rx,
                    "y": ry,
                    "button": "left",
                    "buttons": buttons,
                    "clickCount": 1
                }),
            )
            .await
            {
                drop_page_ws(&active.ws_url);
                self.audit(
                    "click_at",
                    Some(&sid),
                    None,
                    None,
                    Some(&format!("{rx},{ry}")),
                    None,
                    false,
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(e);
            }
        }
        keep_page_ws(&active.ws_url, ws);
        self.touch();
        self.touch_tab(&sid).await;
        self.audit(
            "click_at",
            Some(&sid),
            None,
            None,
            Some(&format!("{rx},{ry}")),
            None,
            false,
            true,
            started.elapsed().as_millis() as u64,
        );
        Ok(json!({ "ok": true, "x": rx, "y": ry }))
    }

    /// Get viewport bounding boxes for a batch of CSS selectors in ONE JS
    /// pass. Returns a map {selector: [x, y, w, h]} for elements that are
    /// visible and non-zero-sized. Selectors are top-document paths (the
    /// same ones the snapshot tree emits).
    pub async fn element_rects(
        &self,
        selectors: &[String],
        session: Option<&str>,
    ) -> Result<std::collections::HashMap<String, [f64; 4]>> {
        if selectors.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let list = serde_json::to_string(selectors)
            .map_err(|e| Error::Parse(format!("element_rects encode: {e}")))?;
        let expr = format!(
            "(() => {{ const sels = {list}; const out = {{}}; \
             for (const s of sels) {{ \
               const el = document.querySelector(s); if (!el) continue; \
               const r = el.getBoundingClientRect(); \
               if (r.width < 1 || r.height < 1) continue; \
               const cs = getComputedStyle(el); \
               if (cs.visibility === 'hidden' || cs.display === 'none') continue; \
               out[s] = [Math.round(r.x), Math.round(r.y), Math.round(r.width), Math.round(r.height)]; \
             }} \
             return out; }})()"
        );
        let v = self.evaluate(&expr, session).await?;
        let mut out = std::collections::HashMap::new();
        if let Some(obj) = v.as_object() {
            for (sel, arr) in obj {
                if let Some(a) = arr.as_array() {
                    let vals: Vec<f64> = a.iter().filter_map(|x| x.as_f64()).collect();
                    if vals.len() == 4 {
                        out.insert(sel.clone(), [vals[0], vals[1], vals[2], vals[3]]);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Type text like a real keyboard (CDP `Input.insertText` — fires genuine
    /// input events; React and anti-bot both see a human typing).
    pub async fn type_text(
        &self,
        selector: &str,
        text: &str,
        session: Option<&str>,
    ) -> Result<Value> {
        self.type_text_impl(selector, text, None, session).await
    }

    /// Type a value that is known to be sensitive (e.g. a password). The
    /// session trail records only a redacted marker — never the literal text —
    /// so the secret cannot leak into a saved runbook.
    pub async fn type_text_secret(
        &self,
        selector: &str,
        text: &str,
        session: Option<&str>,
    ) -> Result<Value> {
        self.type_text_impl(selector, text, Some(true), session)
            .await
    }

    async fn type_text_impl(
        &self,
        selector: &str,
        text: &str,
        secret: Option<bool>,
        session: Option<&str>,
    ) -> Result<Value> {
        let started = Instant::now();
        // Focus the field first with a real click.
        let clicked = match self.click(selector, session).await {
            Ok(v) => v,
            Err(e) => {
                self.audit(
                    "type",
                    session,
                    None,
                    Some(selector),
                    None,
                    Some(text.len()),
                    secret.unwrap_or(false),
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(e);
            }
        };
        if clicked.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            self.audit(
                "type",
                session,
                None,
                Some(selector),
                None,
                Some(text.len()),
                secret.unwrap_or(false),
                false,
                started.elapsed().as_millis() as u64,
            );
            return Ok(clicked);
        }
        let (sid, active) = self.active_page(session).await?;
        let sel = serde_json::to_string(selector).map_err(|e| Error::Parse(e.to_string()))?;
        // Classify secret BEFORE typing: the element is still present here, so a
        // field that navigates/removes itself during input can never be
        // misread as non-secret (which would persist the literal).
        let is_secret = match secret {
            Some(s) => s,
            None => eval_across_frames_value(
                active.port,
                &active.ws_url,
                &format!(
                    "(() => {{ const el = document.querySelector({sel}); return el ? (el.type || '').toLowerCase() === 'password' : false; }})()"
                ),
            )
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        };
        let mut ws = take_page_ws(&active.ws_url).await?;
        if let Err(e) = rpc_expect(&mut ws, "Input.insertText", json!({ "text": text })).await {
            drop_page_ws(&active.ws_url);
            self.audit(
                "type",
                Some(&sid),
                None,
                Some(selector),
                None,
                Some(text.len()),
                is_secret,
                false,
                started.elapsed().as_millis() as u64,
            );
            return Err(e);
        }
        keep_page_ws(&active.ws_url, ws);
        self.touch();
        self.touch_tab(&sid).await;
        // Confirm the landed value only for non-secret input — never read a
        // secret back into the tool result.
        let value = if is_secret {
            Value::Null
        } else {
            match eval_across_frames_value(
                active.port,
                &active.ws_url,
                &format!(
                    "(() => {{ const el = document.querySelector({sel}); return el ? el.value : null; }})()"
                ),
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    self.audit(
                        "type",
                        Some(&sid),
                        None,
                        Some(selector),
                        None,
                        Some(text.len()),
                        is_secret,
                        false,
                        started.elapsed().as_millis() as u64,
                    );
                    return Err(e);
                }
            }
        };
        let fallbacks = self.collect_fallbacks(selector, session).await;
        self.record_step(
            type_trail_step(selector, fallbacks, text, is_secret),
            Some(&sid),
            Some(text.len()),
            true,
            started.elapsed().as_millis() as u64,
        );
        Ok(type_result(value, is_secret))
    }

    /// Press a physical key on the focused element (Enter, Tab, Backspace...).
    pub async fn press_key(&self, key: &str, session: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let (key_code, text) = match key {
            "Enter" => (13, "\r"),
            "Tab" => (9, "\t"),
            "Backspace" => (8, "\u{8}"),
            "Escape" => (27, "\u{1b}"),
            "ArrowDown" => (40, ""),
            "ArrowUp" => (38, ""),
            other => {
                self.audit(
                    "press",
                    session,
                    None,
                    None,
                    Some(other),
                    None,
                    false,
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(Error::Unsupported(format!("unsupported key '{other}'")));
            }
        };
        let (sid, active) = self.active_page(session).await?;
        let mut ws = take_page_ws(&active.ws_url).await?;
        for typ in ["keyDown", "keyUp"] {
            if let Err(e) = rpc_expect(
                &mut ws,
                "Input.dispatchKeyEvent",
                json!({
                    "type": typ,
                    "key": key,
                    "code": key,
                    "text": if typ == "keyDown" { text } else { "" },
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code
                }),
            )
            .await
            {
                drop_page_ws(&active.ws_url);
                self.audit(
                    "press",
                    Some(&sid),
                    None,
                    None,
                    Some(key),
                    None,
                    false,
                    false,
                    started.elapsed().as_millis() as u64,
                );
                return Err(e);
            }
        }
        keep_page_ws(&active.ws_url, ws);
        self.touch();
        self.touch_tab(&sid).await;
        self.record_step(
            TrailStep {
                action: "press".into(),
                selector: None,
                fallbacks: Vec::new(),
                text: None,
                key: Some(key.to_string()),
                ms: None,
                secret: false,
                secret_ref: None,
                url_contains: None,
                timeout_ms: None,
                expression: None,
            },
            Some(&sid),
            None,
            true,
            started.elapsed().as_millis() as u64,
        );
        Ok(json!({ "ok": true, "key": key }))
    }

    /// Detect the visible, enabled, non-readonly username/password fields on
    /// the current page (direct JS pass — depth-independent, unlike the
    /// snapshot tree). Returns `(username, password)` selectors; `None` means
    /// the field is absent from view.
    async fn detect_login_fields(
        &self,
        session: Option<&str>,
    ) -> Result<(Option<String>, Option<String>)> {
        let expr = r#"(() => {
  const inputs = Array.from(document.querySelectorAll('input'));
  const visible = (el) => {
    if (!el || el.getClientRects().length === 0) return false;
    const s = getComputedStyle(el);
    return s.visibility !== 'hidden' && s.display !== 'none' && s.opacity !== '0';
  };
  const editable = (i) => {
    if (!visible(i) || i.disabled || i.readOnly) return false;
    const t = (i.type || 'text').toLowerCase();
    return !['hidden','checkbox','radio','submit','button','image','reset','file'].includes(t);
  };
  const pass = inputs.find(i => editable(i) && (i.type || '').toLowerCase() === 'password');
  const hint = (i) => (i.name || '') + ' ' + (i.placeholder || '') + ' ' + (i.id || '');
  const user = inputs.find(i => editable(i) && i !== pass
      && /(user|login|email|mail|account|username|t\u00ean|t\u00e0i kho\u1ea3n|\u0111\u0103ng nh\u1eadp)/i.test(hint(i)))
    || inputs.find(i => editable(i) && i !== pass);
  const css = (el) => {
    if (!el) return null;
    if (el.id) return '#' + CSS.escape(el.id);
    if (el.name) return el.tagName.toLowerCase() + '[name="' + CSS.escape(el.name) + '"]';
    // nth-of-type path from body
    const parts = []; let e = el;
    while (e && e !== document.documentElement) {
      const sib = Array.from(e.parentElement ? e.parentElement.children : []).filter(c => c.tagName === e.tagName);
      const idx = sib.indexOf(e) + 1;
      parts.unshift(e.tagName.toLowerCase() + ':nth-of-type(' + idx + ')');
      e = e.parentElement;
    }
    return parts.join(' > ');
  };
  return JSON.stringify({pass: css(pass), user: css(user)});
})()"#;
        let v = self.evaluate(expr, session).await?;
        let raw = v.as_str().unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| Error::Parse(format!("fill_login detect parse: {e}")))?;
        let user_sel = parsed
            .get("user")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());
        let pass_sel = parsed
            .get("pass")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());
        Ok((user_sel, pass_sel))
    }

    /// One-call login: detect the visible username + password fields on the
    /// CURRENT page, fill them and submit. Single-step when both fields are
    /// visible; otherwise submit the username first and wait for the password
    /// step to render (Google/Slack style two-step login). Returns what was
    /// filled, how many steps were needed, and where.
    pub async fn fill_login(
        &self,
        username: &str,
        password: &str,
        session: Option<&str>,
    ) -> Result<Value> {
        let (user_sel, pass_sel) = self.detect_login_fields(session).await?;
        let Some(user_sel) = user_sel else {
            return Ok(json!({
                "ok": false,
                "reason": "no visible username field found",
                "multi_step": false,
            }));
        };

        // ── Step 1: fill the username.
        let mut filled = Vec::new();
        let u = self.type_text(&user_sel, username, session).await?;
        filled.push(json!({ "field": "username", "selector": user_sel, "ok": u.get("ok") }));
        if u.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(json!({
                "ok": false,
                "reason": "username fill failed",
                "filled": filled,
                "multi_step": false,
            }));
        }

        // ── Step 2: password on the same page, or submit the username and
        // wait for the password step to appear (multi-step login flow).
        let (multi_step, pass_sel) = match pass_sel {
            Some(p) => (false, Some(p)),
            None => {
                self.press_key("Enter", session).await?;
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let (_, p) = self.detect_login_fields(session).await?;
                (true, p)
            }
        };
        let Some(pass_sel) = pass_sel else {
            return Ok(json!({
                "ok": false,
                "reason": "password field did not appear after username submit",
                "filled": filled,
                "multi_step": multi_step,
            }));
        };

        // ── Step 3: fill the password and submit.
        let p = self.type_text_secret(&pass_sel, password, session).await?;
        filled.push(json!({ "field": "password", "selector": pass_sel, "ok": p.get("ok") }));
        if p.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(json!({
                "ok": false,
                "reason": "password fill failed",
                "filled": filled,
                "multi_step": multi_step,
            }));
        }
        let submitted = self.press_key("Enter", session).await?;
        Ok(json!({
            "ok": true,
            "filled": filled,
            "submitted": submitted,
            "multi_step": multi_step,
            "note": "credentials are handled by the caller; consider vault:<name>.field to keep secrets out of context",
        }))
    }

    /// Generic form/survey filler — the "human fills a form" action.
    ///
    /// Enumerates every editable field on the page (inputs, selects,
    /// textareas, checkboxes, radios) with labels, then:
    /// 1. matches caller-provided `values` (key = label / name / id / placeholder),
    /// 2. auto-generates sensible test data for the rest (`auto: true`),
    /// 3. fills everything and optionally submits.
    ///
    /// `values` is a JSON object, e.g. `{"email": "a@b.com", "Họ tên": "A B"}`.
    pub async fn fill_form(
        &self,
        values: &serde_json::Map<String, Value>,
        auto: bool,
        submit: bool,
        session: Option<&str>,
    ) -> Result<Value> {
        // ── 1. Enumerate editable fields (depth-independent JS pass).
        let enum_js = r#"(() => {
  const out = [];
  document.querySelectorAll('input, select, textarea').forEach((el) => {
    const tag = el.tagName.toLowerCase();
    const t = tag === 'select' ? 'select' : tag === 'textarea' ? 'textarea' : (el.type || 'text').toLowerCase();
    if (['hidden','submit','button','image','reset','file'].includes(t)) return;
    if (el.disabled || el.readOnly) return;
    const label = (el.labels && el.labels.length ? el.labels[0].textContent : (el.closest('label') || {}).textContent || '').trim().replace(/\s+/g, ' ').slice(0, 80);
    let css = null;
    if (el.id) css = '#' + CSS.escape(el.id);
    else if (el.name) css = tag + '[name="' + CSS.escape(el.name) + '"]';
    else if (el.type === 'checkbox' || el.type === 'radio') return;
    if (!css) return;
    out.push({
      tag, type: t, name: el.name || '', id: el.id || '', placeholder: el.placeholder || '',
      label, required: !!el.required, checked: !!(el.checked),
      options: t === 'select' ? Array.from(el.options).filter(o => o.value !== '').map(o => o.textContent.trim().replace(/\s+/g,' ').slice(0, 40)) : [],
      css
    });
  });
  return JSON.stringify(out);
})()"#;
        let v = self.evaluate(enum_js, session).await?;
        let raw = v.as_str().unwrap_or("[]");
        let fields: Vec<Value> = serde_json::from_str(raw)
            .map_err(|e| Error::Parse(format!("fill_form enumerate parse: {e}")))?;

        // ── 2. Build match keys (normalized) for caller values.
        let norm =
            |s: &str| -> String { s.to_lowercase().trim().trim_end_matches(':').to_string() };
        let mut used = std::collections::HashSet::new();
        let mut filled = Vec::new();
        let mut unmatched_user_keys = Vec::new();

        for f in &fields {
            let ftype = f.get("type").and_then(|x| x.as_str()).unwrap_or("text");
            let name = f.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let id = f.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let placeholder = f.get("placeholder").and_then(|x| x.as_str()).unwrap_or("");
            let label = f.get("label").and_then(|x| x.as_str()).unwrap_or("");
            let css = f
                .get("css")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();

            let keys: Vec<String> = [label, name, id, placeholder]
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| norm(s))
                .collect();

            // a) explicit value match (exact then substring)
            let mut value: Option<(&str, &str)> = None; // (user_key, value)
            'outer: for (uk, uv) in values {
                let un = norm(uk);
                for k in &keys {
                    if *k == un {
                        value = Some((uk, uv.as_str().unwrap_or("")));
                        break 'outer;
                    }
                }
            }
            if value.is_none() {
                'outer2: for (uk, uv) in values {
                    let un = norm(uk);
                    for k in &keys {
                        if k.contains(&un) || un.contains(k) {
                            value = Some((uk, uv.as_str().unwrap_or("")));
                            break 'outer2;
                        }
                    }
                }
            }

            // b) auto-generate for unmatched fields
            let options: Vec<Value> = f
                .get("options")
                .and_then(|o| o.as_array())
                .cloned()
                .unwrap_or_default();
            let generated = if value.is_none() && auto {
                Some(auto_value(
                    ftype,
                    &norm(&format!("{name} {label} {placeholder}")),
                    &rand_suffix(),
                    &options,
                ))
            } else {
                None
            };

            let val = match (value, generated) {
                (Some((uk, uv)), _) => {
                    used.insert(uk.to_string());
                    uv.to_string()
                }
                (None, Some(g)) => g,
                (None, None) => {
                    if value.is_none() {
                        // user key never matched anything
                    }
                    continue;
                }
            };

            // ── 3. Fill by type.
            let ok = match ftype {
                "checkbox" => {
                    let target = val.eq_ignore_ascii_case("true")
                        || val.eq_ignore_ascii_case("yes")
                        || val == "1"
                        || val.is_empty();
                    if target != f.get("checked").and_then(|c| c.as_bool()).unwrap_or(false) {
                        self.click(&css, session)
                            .await
                            .map(|r| r.get("ok").and_then(|o| o.as_bool()).unwrap_or(false))
                            .unwrap_or(false)
                    } else {
                        true
                    }
                }
                "radio" => self
                    .click(&css, session)
                    .await
                    .map(|r| r.get("ok").and_then(|o| o.as_bool()).unwrap_or(false))
                    .unwrap_or(false),
                "select" => {
                    let set_js = format!(
                        "(() => {{ const el = document.querySelector({sel}); if (!el) return false;                          const want = {want}; const opt = Array.from(el.options).find(o => o.value === want || o.textContent.trim() === want);                          if (!opt) return false; el.value = opt.value;                          el.dispatchEvent(new Event('change', {{bubbles: true}})); return true; }})()",
                        sel = serde_json::to_string(&css).unwrap_or_default(),
                        want = serde_json::to_string(&val).unwrap_or_default()
                    );
                    self.evaluate(&set_js, session)
                        .await
                        .map(|r| r.as_bool().unwrap_or(false))
                        .unwrap_or(false)
                }
                "date" | "time" | "month" => {
                    let set_js = format!(
                        "(() => {{ const el = document.querySelector({sel}); if (!el) return false;                          el.value = {want}; el.dispatchEvent(new Event('input', {{bubbles: true}}));                          el.dispatchEvent(new Event('change', {{bubbles: true}})); return el.value === {want}; }})()",
                        sel = serde_json::to_string(&css).unwrap_or_default(),
                        want = serde_json::to_string(&val).unwrap_or_default()
                    );
                    self.evaluate(&set_js, session)
                        .await
                        .map(|r| r.as_bool().unwrap_or(false))
                        .unwrap_or(false)
                }
                _ => {
                    let typed = if is_secret_field(ftype) {
                        self.type_text_secret(&css, &val, session).await?
                    } else {
                        self.type_text(&css, &val, session).await?
                    };
                    typed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false)
                }
            };

            filled.push(json!({
                "field": if !label.is_empty() { label } else if !name.is_empty() { name } else { id },
                "key": value.map(|(k, _)| k).unwrap_or("(auto)"),
                "type": ftype,
                "value": redact_value(ftype, &val),
                "secret": is_secret_field(ftype),
                "ok": ok,
            }));
        }

        for (uk, _) in values {
            if !used.contains(uk) {
                unmatched_user_keys.push(uk.clone());
            }
        }

        // ── 4. Optional submit.
        let submitted = if submit {
            let sub_js = r#"(() => {
  const btn = Array.from(document.querySelectorAll('button[type=submit], input[type=submit], button'))
    .find(b => /submit|login|log\s*in|sign\s*in|sign\s*up|register|create|save|continue|next|đăng ký|đăng nhập|đồng ý|tiếp tục|gửi/i.test((b.textContent || b.value || '')));
  if (btn) { btn.click(); return 'click:' + (btn.textContent || btn.value || '').trim().slice(0, 30); }
  return null;
})()"#;
            let r = self.evaluate(sub_js, session).await;
            match r {
                Ok(rr) => match rr.as_str() {
                    Some(s) if !s.is_empty() && !s.starts_with("null") => json!(s),
                    _ => {
                        let k = self.press_key("Enter", session).await?;
                        json!(k.get("ok"))
                    }
                },
                Err(_) => json!("none"),
            }
        } else {
            json!(false)
        };

        Ok(json!({
            "ok": true,
            "filled": filled,
            "unmatched_values": unmatched_user_keys,
            "submitted": submitted,
        }))
    }

    /// Probe whether a login attempt actually succeeded: page left the login
    /// URL and/or a logged-in indicator (logout link, user menu, avatar)
    /// appeared. Heuristic — used to decide auto-save to the vault.
    pub async fn login_success_probe(&self, session: Option<&str>) -> Result<Value> {
        let expr = r#"(() => {
  const url = location.href;
  const onLoginPage = /login|log\s*in|signin|sign\s*in|dang\s*nhap|\u0111\u0103ng\s*nh\u1eadp/i.test(url);
  const loginLink = document.querySelector('a[href*="login" i], a[href*="log-in" i], a[href*="signin" i], a[href*="sign-in" i]');
  const logout = document.querySelector('a[href*="logout" i], a[href*="log-out" i], [data-xf-click="logout"]');
  const userMenu = document.querySelector('.p-navgroup-link--account, .p-navEl--user, [data-user="1"], .navbar-user, .header-account, [class*="account"]');
  const avatar = document.querySelector('.avatar, img[alt*="avatar" i], .user-avatar');
  return JSON.stringify({
    url,
    on_login_page: !!onLoginPage,
    has_login_link: !!loginLink,
    has_logout: !!logout,
    has_user_menu: !!userMenu,
    has_avatar: !!avatar
  });
})()"#;
        let v = self.evaluate(expr, session).await?;
        let raw = v.as_str().unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| Error::Parse(format!("login probe parse: {e}")))?;
        let on_login = parsed
            .get("on_login_page")
            .and_then(|b| b.as_bool())
            .unwrap_or(true);
        let logged_in = parsed
            .get("has_logout")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
            || parsed
                .get("has_user_menu")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
        let url = parsed
            .get("url")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let detected = !on_login || logged_in;
        Ok(json!({
            "detected": detected,
            "on_login_page": on_login,
            "has_logout": parsed.get("has_logout"),
            "has_user_menu": parsed.get("has_user_menu"),
            "url": url,
        }))
    }

    pub async fn submit(&self, selector: &str, session: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let sel = serde_json::to_string(selector).map_err(|e| Error::Parse(e.to_string()))?;
        let (sid, active) = self.active_page(session).await?;
        let result = eval_across_frames_value(
            active.port,
            &active.ws_url,
            &format!(
                "(() => {{ const el = document.querySelector({sel}); if (!el) return null;              const form = el.tagName === 'FORM' ? el : el.form; if (!form) return {{ok:false, reason:'no parent form'}};              form.requestSubmit(); return {{ok:true, action: form.action || null}}; }})()"
            ),
        )
        .await;
        let ok = matches!(&result, Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true));
        self.audit(
            "submit",
            Some(&sid),
            None,
            Some(selector),
            None,
            None,
            false,
            ok,
            started.elapsed().as_millis() as u64,
        );
        result
    }

    /// Capture the targeted tab as a PNG. `full_page` stitches the whole
    /// scrollable document (requires `captureBeyondViewport`).
    pub async fn screenshot(
        &self,
        path: &std::path::Path,
        full_page: bool,
        session: Option<&str>,
    ) -> Result<std::path::PathBuf> {
        let out = self
            .with_recovery(session, |active| {
                let ws_url = active.ws_url.clone();
                let path = path.to_path_buf();
                async move {
                    let mut ws = take_page_ws(&ws_url).await?;

                    // Stretch the viewport to the full content height for full-page shots.
                    if full_page {
                        let _ = rpc_expect(
                            &mut ws,
                            "Emulation.setDeviceMetricsOverride",
                            json!({
                                "width": 1280,
                                "height": 1000,
                                "deviceScaleFactor": 1,
                                "mobile": false
                            }),
                        )
                        .await;
                        let _ = rpc_expect(
                            &mut ws,
                            "Page.setDeviceMetricsOverride",
                            json!({ "width": 1280, "height": 1000 }),
                        )
                        .await;
                    }

                    let result = rpc_expect(
                        &mut ws,
                        "Page.captureScreenshot",
                        json!({
                            "format": "png",
                            "captureBeyondViewport": full_page,
                            "fromSurface": true
                        }),
                    )
                    .await?;
                    let b64 = result
                        .get("data")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| Error::Parse("screenshot: no data returned".into()))?;

                    use base64::Engine as _;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| Error::Parse(format!("screenshot: base64: {e}")))?;

                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir).ok();
                    }
                    std::fs::write(&path, &bytes).map_err(Error::Io)?;
                    // Cache is only healthy on Chrome; obscura ignores the
                    // Page.* variant. Either way the connection stays usable.
                    keep_page_ws(&ws_url, ws);
                    Ok(path)
                }
            })
            .await?;
        if let Ok((sid, _)) = self.active_page(session).await {
            self.touch();
            self.touch_tab(&sid).await;
        }
        Ok(out)
    }

    /// Serialize the targeted tab's rendered DOM (html, title, url).
    /// Child-frame (iframe) HTML is appended so agents can see login forms
    /// hosted in iframes (e.g. Microsoft's fpt.live.com).
    pub async fn current_dom(&self, session: Option<&str>) -> Result<(String, String, String)> {
        let (html, title, url) = self
            .with_recovery(session, |active| {
                let ws_url = active.ws_url.clone();
                let port = active.port;
                async move {
                    let expr = "JSON.stringify({title: document.title, url: location.href, html: document.documentElement.outerHTML})";
                    let v = evaluate_js(&ws_url, expr).await?;
                    let parsed: Value = serde_json::from_str(v.as_str().unwrap_or("{}"))
                        .map_err(|e| Error::Parse(e.to_string()))?;
                    let mut html = parsed
                        .get("html")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    // Append iframe contents so snapshot/ask see frame-hosted fields.
                    let frames = collect_frame_htmls(port, &ws_url).await;
                    if !frames.is_empty() {
                        html.push_str(&format!("<div data-lb-frames=\"{}:\">", frames.len()));
                        for (i, fh) in frames.iter().enumerate() {
                            html.push_str(&format!("<div data-lb-frame=\"{i}\">{fh}</div>"));
                        }
                        html.push_str("</div>");
                    }
                    Ok((
                        html,
                        parsed
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        parsed
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ))
                }
            })
            .await?;
        if let Ok((sid, _)) = self.active_page(session).await {
            self.touch();
            self.touch_tab(&sid).await;
        }
        Ok((html, title, url))
    }
}

// ---------------------------------------------------------------------------
// Browser process
// ---------------------------------------------------------------------------

struct CdpBrowser {
    /// The spawned Chrome process. `None` in attach mode (external Chrome
    /// via `--cdp-url`) — we must never kill the user's browser.
    child: Option<Child>,
    port: u16,
    browser_ws: String,
    /// True when attached to an external Chrome instead of spawning one.
    attached: bool,
    /// Effective User-Agent: matches the actual Chrome binary version so
    /// sites (Slack, Google) don't reject us as an "old browser" — see
    /// `chrome_version_ua`. Overridable via LIGHTBROWSE_UA.
    user_agent: String,
    _user_data_dir: std::path::PathBuf,
}

impl CdpBrowser {
    async fn spawn(config: &Config, shutdown: CancellationToken) -> Result<Self> {
        let chrome = config
            .chrome_path
            .clone()
            .or_else(detect_chrome)
            .ok_or_else(|| {
                Error::NotInitialized(
                    "no Chrome/Chromium binary found (set --chrome <path> or CHROME_PATH)".into(),
                )
            })?;

        let port = pick_free_port().await?;
        // Persistent profile keeps logins alive across restarts; without one
        // we use a throwaway temp profile (stateless browsing).
        let user_data = match &config.profile_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).ok();
                tracing::info!("cdp: using persistent profile {}", dir.display());
                dir.clone()
            }
            None => std::env::temp_dir().join(format!(
                "lightbrowse-chrome-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )),
        };
        // A hard-killed previous server (SIGKILL) leaves its Chromium orphaned
        // and holding the profile's SingletonLock — the next spawn then hangs
        // ("Chrome DevTools endpoint did not come up in 20s"). Reap orphans
        // and clear stale locks before launching.
        clean_stale_profile_locks(&user_data);
        std::fs::create_dir_all(&user_data).ok();

        // JS heap cap from the memory budget: keep ~250 MB for the browser
        // itself, give the rest to the page.
        let js_heap_mb = config.memory_budget_mb.saturating_sub(250).clamp(64, 2048);

        // Low-memory mode: when the budget is tight, shed every optional
        // process and cache so a single tab fits in ~200 MB.
        let low_mem = config.memory_budget_mb < 350;

        let mut cmd = Command::new(&chrome);
        cmd.args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--disable-default-apps",
            "--metrics-recording-only",
            "--disable-dev-shm-usage",
            "--mute-audio",
            "--window-size=1280,800",
            &format!("--js-flags=--max-old-space-size={js_heap_mb}"),
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", user_data.display()),
            "about:blank",
        ]);
        // Route all Chromium traffic through the configured proxy. The URL is
        // normalized (e.g. socks5h → socks5, default ports applied) so Chrome
        // always gets a well-formed `--proxy-server` value.
        if let Some(proxy) = &config.proxy {
            match lightbrowse_core::proxy::parse_proxy(proxy) {
                Ok(spec) => {
                    tracing::info!("cdp: routing via proxy {}", spec.describe());
                    cmd.arg(format!("--proxy-server={}", spec.chrome_arg()));
                }
                Err(e) => {
                    tracing::warn!("cdp: ignoring invalid proxy '{proxy}': {e}");
                }
            }
        }
        if low_mem {
            tracing::info!(
                "cdp: low-memory mode (budget {} MB) — single renderer, no cache",
                config.memory_budget_mb
            );
            // Note: --no-zygote crashes Chrome on some systems — do not add.
            cmd.args([
                "--renderer-process-limit=1",
                "--disable-software-rasterizer",
                "--disk-cache-size=1",
                "--disable-features=Translate,MediaRouter,OptimizationHints",
            ]);
        }
        cmd.stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Transport(format!("failed to launch Chrome ({chrome}): {e}")))?;

        // Wait for the DevTools endpoint to come up.
        let http = reqwest::Client::new();
        let browser_ws = match wait_for_devtools(&http, port).await {
            Ok(ws) => ws,
            // Do NOT leak the freshly launched Chrome: a spawn failure (e.g.
            // endpoint timeout after a profile-lock conflict) must kill the
            // child, otherwise every retry accumulates another Chromium that
            // keeps poisoning the profile and times out forever.
            Err(e) => {
                tracing::error!("cdp: spawn failed ({e}) — killing freshly launched Chrome");
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        // Log renderer crashes (Target.targetCrashed) so "Connection reset
        // without closing handshake" failures can be attributed to a real
        // renderer death (e.g. heavy SPA OOM) instead of guessed network
        // issues. Runs until the backend shuts down.
        spawn_crash_listener(browser_ws.clone(), shutdown);

        Ok(Self {
            child: Some(child),
            port,
            browser_ws,
            attached: false,
            // Prefer an explicit override, else match the real binary version.
            user_agent: std::env::var("LIGHTBROWSE_UA")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| chrome_version_ua(&chrome))
                .unwrap_or_else(|| lightbrowse_core::session::DEFAULT_UA.to_string()),
            _user_data_dir: user_data,
        })
    }

    /// Spawn a third-party CDP server binary (obscura serve, ...) when the
    /// configured `--cdp-url` endpoint is unreachable, wait for its DevTools
    /// HTTP endpoint, and attach. The child process is OURS: idle suspension
    /// and shutdown kill it (unlike plain attach mode, where the external
    /// browser is never ours to close). Lets `--cdp-binary obscura
    /// --cdp-url http://127.0.0.1:9333` work with zero manual server setup.
    async fn spawn_managed_cdp(bin: &str, endpoint: &str, _config: &Config) -> Result<Self> {
        // Reuse the endpoint's port when it points at localhost; remote or
        // ws:// endpoints cannot be spawned onto — pick a free local port.
        let (host, port) = match parse_local_endpoint(endpoint) {
            Some((h, p)) => (h, p),
            None => ("127.0.0.1".to_string(), pick_free_port().await?),
        };
        let mut cmd = Command::new(bin);
        cmd.args(["serve", "--host", &host, "--port", &port.to_string()]);
        // obscura's fingerprint-masking mode. Gated on the binary name so a
        // generic CDP server without that flag isn't broken by it.
        let bin_name = bin.rsplit('/').next().unwrap_or(bin);
        if bin_name.contains("obscura") {
            cmd.arg("--stealth");
        }
        let mut child = cmd
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| {
                Error::NotInitialized(format!(
                    "cdp: cannot spawn managed '{bin}' (set --cdp-binary <path>): {e}"
                ))
            })?;
        // Wait for /json/version to come up (cold start is fast, but the very
        // first run may do binary checks). Abort as soon as the child exits.
        let http = reqwest::Client::new();
        let base = format!("http://{host}:{port}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if tokio::time::Instant::now() >= deadline {
                let _ = child.kill();
                return Err(Error::NotInitialized(format!(
                    "cdp: managed '{bin}' serve did not come up on {base} in 20s"
                )));
            }
            if let Ok(resp) = http.get(format!("{base}/json/version")).send().await {
                if resp.status().is_success() {
                    break;
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(Error::NotInitialized(format!(
                    "cdp: managed '{bin}' serve exited early ({status}) — check the binary's flags"
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let local = format!("http://{host}:{port}");
        let mut browser = CdpBrowser::attach(&local).await?;
        browser.child = Some(child);
        browser.attached = false;
        tracing::info!("cdp: spawned managed '{bin}' on {base} (killed on idle/shutdown)");
        Ok(browser)
    }

    /// Attach to an EXISTING Chrome/Chromium DevTools endpoint instead of
    /// spawning our own headless instance. The user's browser may already
    /// have logins (cookies/localStorage) — reusing it skips every SSO flow.
    /// We never kill or close the external browser.
    ///
    /// Accepts `http://host:port` (probed via `/json/version`) or a direct
    /// `ws://.../devtools/browser/...` URL.
    async fn attach(endpoint: &str) -> Result<Self> {
        let endpoint = endpoint.trim();
        let (http_base, browser_ws) =
            if endpoint.starts_with("ws://") || endpoint.starts_with("wss://") {
                // Derive an http base from the ws URL for /json/new calls.
                let http_base = endpoint
                    .replace("ws://", "http://")
                    .replace("wss://", "https://")
                    .trim_end_matches("/devtools/browser")
                    .trim_end_matches("/devtools/page")
                    .to_string();
                (http_base, endpoint.to_string())
            } else {
                let base = endpoint
                    .trim_end_matches('/')
                    .strip_prefix("http://")
                    .or_else(|| endpoint.strip_prefix("https://"))
                    .map(|s| format!("http://{}", s))
                    .unwrap_or_else(|| format!("http://{}", endpoint));
                let http = reqwest::Client::new();
                let version: Value = http
                    .get(format!("{base}/json/version"))
                    .send()
                    .await
                    .map_err(|e| Error::Transport(format!("cdp attach: cannot reach {base}: {e}")))?
                    .json()
                    .await
                    .map_err(|e| {
                        Error::Transport(format!("cdp attach: {base} not a DevTools endpoint: {e}"))
                    })?;
                let ws = version
                    .get("webSocketDebuggerUrl")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        Error::Transport(format!(
                            "cdp attach: no webSocketDebuggerUrl in {base}/json/version"
                        ))
                    })?
                    .to_string();
                (base, ws)
            };

        // Verify the endpoint is actually reachable before adopting it.
        let (mut ws, _) = tokio_tungstenite::connect_async(&browser_ws)
            .await
            .map_err(|e| Error::Transport(format!("cdp attach: connect {browser_ws}: {e}")))?;
        let ver = rpc_expect(&mut ws, "Browser.getVersion", json!({})).await;
        let _ = ws.close(None).await;
        let version = match ver {
            Ok(v) => v
                .get("product")
                .and_then(|p| p.as_str())
                .unwrap_or("external")
                .to_string(),
            Err(_) => "external".to_string(),
        };
        tracing::info!("cdp: attached to external Chrome ({version})");

        let port = http_base
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(0);
        Ok(Self {
            child: None,
            port,
            browser_ws,
            attached: true,
            user_agent: std::env::var("LIGHTBROWSE_UA")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| lightbrowse_core::session::DEFAULT_UA.to_string()),
            _user_data_dir: std::path::PathBuf::new(),
        })
    }

    /// Graceful CDP `Browser.close` first (flushes cookies to the profile),
    /// then SIGKILL as a fallback. Without this, logins are lost.
    /// In attach mode the external browser is NEVER closed or killed — we
    /// simply drop our connection.
    async fn close_gracefully(mut self) {
        if self.attached {
            tracing::debug!("cdp: attached mode — not closing external Chrome");
            return;
        }
        if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(&self.browser_ws).await {
            let _ = ws
                .send(WsMessage::Text(
                    json!({"id": next_id(), "method": "Browser.close"}).to_string(),
                ))
                .await;
            // Give Chrome a moment to flush and exit.
            for _ in 0..20 {
                if let Some(child) = self.child.as_mut() {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let _ = ws.close(None).await;
        }
        tracing::warn!("cdp: Browser.close timed out — killing Chromium");
        self.kill();
    }

    /// Is the Chromium process still running? (try_wait needs &mut Child)
    /// In attach mode we can't see the external process — assume alive.
    fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_none(),
            None => true, // attached: external browser state is not ours to check
        }
    }

    fn kill(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// RAM of the whole Chromium process tree (MB). `None` when the platform
    /// cannot measure it — never a misleading 0.
    fn memory_usage_mb(&self) -> Option<usize> {
        // Attached: the external browser's memory is not ours to measure.
        let pid = self.child.as_ref().map(|c| c.id())?;
        process_tree_rss_kb(pid).map(|kb| kb / 1024)
    }
}

/// Parse `ps -eo pid=,ppid=,rss=` output into `(pid, ppid, rss_kb)` rows.
/// Works on Linux and macOS (BSD `ps` rejects the GNU-only `--ppid`, which
/// previously made macOS report Chromium's children as 0 MB).
#[cfg(any(unix, test))]
fn parse_ps_tree(text: &str) -> Vec<(u32, u32, usize)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let pid = f.next()?.parse::<u32>().ok()?;
            let ppid = f.next()?.parse::<u32>().ok()?;
            let rss = f.next()?.parse::<usize>().ok()?;
            Some((pid, ppid, rss))
        })
        .collect()
}

/// Sum RSS (KB) of `root` plus every descendant. `None` when the root is
/// absent from the snapshot (inspection failed) — unknown, not zero.
#[cfg(any(unix, test))]
fn sum_tree_rss(root: u32, rows: &[(u32, u32, usize)]) -> Option<usize> {
    if !rows.iter().any(|(pid, _, _)| *pid == root) {
        return None;
    }
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut rss_of: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (pid, ppid, rss) in rows {
        children.entry(*ppid).or_default().push(*pid);
        rss_of.insert(*pid, *rss);
    }
    let mut total = 0usize;
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        total += rss_of.get(&pid).copied().unwrap_or(0);
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    Some(total)
}

/// Total RSS (KB) of a process and its descendants via one `ps -eo` call.
/// `None` where no supported measurement exists (e.g. Windows) — callers must
/// surface that as unknown rather than 0 MB.
fn process_tree_rss_kb(pid: u32) -> Option<usize> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-eo", "pid=,ppid=,rss="])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        sum_tree_rss(pid, &parse_ps_tree(&text))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Last-resort orphan prevention. `close_gracefully` (which flushes cookies)
/// is the normal path; this only fires when a `CdpBrowser` is dropped on an
/// early return or panic. Attached browsers are never touched — they belong
/// to the user.
impl Drop for CdpBrowser {
    fn drop(&mut self) {
        if self.attached {
            return;
        }
        let Some(child) = self.child.as_mut() else {
            return;
        };
        if child.try_wait().ok().flatten().is_some() {
            return; // already exited
        }
        tracing::warn!("cdp: CdpBrowser dropped without close — killing Chromium child");
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Poll a tab until it has a document (readyState != "loading", max ~5s).
/// Used after re-creating a tab in `with_recovery` so the retried
/// read-only op sees real content instead of an about:blank mid-load page.
async fn wait_for_tab_ready(ws_url: &str) {
    for _ in 0..10 {
        let ready = evaluate_js(
            ws_url,
            "document.readyState === 'loading' ? null : document.readyState",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
        if ready.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Build a stock-Chrome UA whose major version matches the installed binary
/// (e.g. `google-chrome --version` → "Google Chrome 149.0.7827.200" →
/// Chrome/149.0.0.0). Sites like Slack reject UAs that are too old, even
/// though the real browser is recent — this keeps the advertised version in
/// lockstep with reality (and consistent with UA-CH brands).
fn chrome_version_ua(chrome: &str) -> Option<String> {
    let out = std::process::Command::new(chrome)
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    // "Google Chrome 149.0.7827.200" | "Chromium 149.0.0.0" | "Mozilla ... Chrome/149.0"
    let major = s
        .split_whitespace()
        .find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?
        .split('.')
        .next()?
        .parse::<u32>()
        .ok()?;
    if !(70..=999).contains(&major) {
        return None;
    }
    let platform = if cfg!(windows) {
        "(Windows NT 10.0; Win64; x64)"
    } else if cfg!(target_os = "macos") {
        "(Macintosh; Intel Mac OS X 10_15_7)"
    } else {
        "(X11; Linux x86_64)"
    };
    Some(format!(
        "Mozilla/5.0 {platform} AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    ))
}

fn detect_chrome() -> Option<String> {
    if let Ok(p) = std::env::var("CHROME_PATH") {
        if !p.is_empty() {
            return Some(p);
        }
    }
    // Unix: look up browser names via `which`.
    #[cfg(not(windows))]
    {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "chrome",
        ] {
            if let Ok(out) = std::process::Command::new("which").arg(name).output() {
                if out.status.success() {
                    if let Ok(s) = String::from_utf8(out.stdout) {
                        let p = s.trim().to_string();
                        if !p.is_empty() {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    // Windows: `where.exe` + well-known install paths (Chrome/Edge).
    #[cfg(windows)]
    {
        for name in ["chrome", "msedge", "chromium"] {
            if let Ok(out) = std::process::Command::new("where.exe").arg(name).output() {
                if out.status.success() {
                    if let Ok(s) = String::from_utf8(out.stdout) {
                        let p = s.lines().next().unwrap_or("").trim().to_string();
                        if !p.is_empty() {
                            return Some(p);
                        }
                    }
                }
            }
        }
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".to_string());
        let pfx86 = std::env::var("ProgramFiles(x86)")
            .unwrap_or_else(|_| "C:\\Program Files (x86)".to_string());
        for p in [
            format!("{pf}\\Google\\Chrome\\Application\\chrome.exe"),
            format!("{pfx86}\\Google\\Chrome\\Application\\chrome.exe"),
            format!("{pf}\\Microsoft\\Edge\\Application\\msedge.exe"),
            format!("{pfx86}\\Microsoft\\Edge\\Application\\msedge.exe"),
        ] {
            if std::path::Path::new(&p).exists() {
                return Some(p);
            }
        }
    }
    None
}

/// Extract `(host, port)` from an http endpoint that points at localhost —
/// spawning a managed CDP server onto a remote host makes no sense.
/// `http://127.0.0.1:9333` -> ("127.0.0.1", 9333); anything else -> None.
fn parse_local_endpoint(endpoint: &str) -> Option<(String, u16)> {
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .unwrap_or(endpoint)
        .trim_end_matches('/')
        .trim_end_matches("/devtools/browser")
        .trim_end_matches("/devtools/page");
    let (host_part, port_part) = rest.split_once(':')?;
    let port = port_part.parse::<u16>().ok()?;
    match host_part {
        "127.0.0.1" | "localhost" | "::1" | "[::1]" => Some(("127.0.0.1".to_string(), port)),
        _ => None,
    }
}

async fn pick_free_port() -> Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(Error::Io)?;
    let port = listener.local_addr().map_err(Error::Io)?.port();
    drop(listener);
    Ok(port)
}

async fn wait_for_devtools(http: &reqwest::Client, port: u16) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(resp) = http.get(&url).send().await {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(|s| s.as_str()) {
                    return Ok(ws.to_string());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(Error::Transport(format!(
        "Chrome DevTools endpoint did not come up in 20s (port {port})"
    )))
}

// ---------------------------------------------------------------------------
// CDP session: navigate + wait + render
// ---------------------------------------------------------------------------

type CdpWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Run a single browser-level CDP command (Target domain) over the browser
/// websocket, for engines lacking the DevTools HTTP endpoints `/json/new` and
/// `/json/close`. Returns the tab descriptor for `Target.createTarget` (same
/// JSON shape the HTTP endpoint returns: `id` + `webSocketDebuggerUrl`).
async fn browser_target_rpc(port: u16, method: &str, params: Value) -> Result<Value> {
    let version: Value = reqwest::get(format!("http://127.0.0.1:{port}/json/version"))
        .await
        .map_err(|e| Error::Transport(format!("cdp {method} (browser ws): {e}")))?
        .json()
        .await
        .map_err(|e| Error::Transport(format!("cdp {method} version json: {e}")))?;
    let browser_ws = version
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Transport("no browser ws url".into()))?
        .to_string();
    let (mut ws, _) = tokio_tungstenite::connect_async(&browser_ws)
        .await
        .map_err(|e| Error::Transport(format!("cdp browser connect: {e}")))?;
    let result = rpc_expect(&mut ws, method, params).await?;
    if method == "Target.createTarget" {
        let target_id = result
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Transport("Target.createTarget: no targetId".into()))?
            .to_string();
        let list: Value = reqwest::get(format!("http://127.0.0.1:{port}/json/list"))
            .await
            .map_err(|e| Error::Transport(format!("cdp list after create: {e}")))?
            .json()
            .await
            .map_err(|e| Error::Transport(format!("cdp list json: {e}")))?;
        return list
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(target_id.as_str()))
            })
            .cloned()
            .ok_or_else(|| {
                Error::Transport(format!("created target {target_id} not in /json/list"))
            });
    }
    Ok(result)
}

/// Open a websocket, navigate, wait for the load event, then serialize the
/// rendered DOM. Returns `(html, title, final_url)`.
/// Quick probe: has the frame navigated away from about:blank? `None` when
/// the engine does not answer the probe (trust the caller's load event then).
async fn frame_left_blank(ws: &mut CdpWs) -> Option<bool> {
    let v = rpc_expect(
        ws,
        "Runtime.evaluate",
        json!({ "expression": "location.href", "returnByValue": true }),
    )
    .await
    .ok()?;
    let href = v.pointer("/result/result/value").and_then(|x| x.as_str())?;
    Some(!href.is_empty() && href != "about:blank")
}

async fn navigate_and_render(
    ws_url: &str,
    url: &str,
    user_agent: &str,
    js_wait_ms: u64,
    stealth: bool,
    preload_script: Option<&std::path::Path>,
    download_dir: Option<&std::path::Path>,
) -> Result<(String, String, String)> {
    let mut ws = take_page_ws(ws_url).await?;
    let ws_result = navigate_and_render_inner(
        &mut ws,
        url,
        user_agent,
        js_wait_ms,
        stealth,
        preload_script,
        download_dir,
    )
    .await;
    match &ws_result {
        Ok(_) => keep_page_ws(ws_url, ws),
        Err(_) => drop_page_ws(ws_url),
    }
    ws_result
}

/// Body of navigate_and_render — split so the caller can keep or drop the
/// (cached) connection based on the outcome.
async fn navigate_and_render_inner(
    ws: &mut CdpWs,
    url: &str,
    user_agent: &str,
    js_wait_ms: u64,
    stealth: bool,
    preload_script: Option<&std::path::Path>,
    download_dir: Option<&std::path::Path>,
) -> Result<(String, String, String)> {
    rpc_expect(ws, "Page.enable", json!({})).await?;
    stealth_setup(ws, user_agent, stealth, preload_script).await?;

    // Allow programmatic downloads (anchor clicks / the `download` tool)
    // without Chromium's "multiple automatic downloads" gate, and route
    // them to a deterministic directory. Env: LIGHTBROWSE_DOWNLOAD_DIR.
    // NOTE: use behavior "allow", NOT "allowAndName" — on Chrome 149
    // allowAndName silently renames every file to a GUID (verified live).
    if let Some(dir) = download_dir {
        match rpc_expect(
            ws,
            "Browser.setDownloadBehavior",
            json!({ "behavior": "allow", "downloadPath": dir.display().to_string() }),
        )
        .await
        {
            Ok(v) => tracing::debug!(
                "cdp: setDownloadBehavior allow -> {} (result {v})",
                dir.display()
            ),
            Err(e) => tracing::warn!("cdp: setDownloadBehavior failed: {e}"),
        }
    } else {
        tracing::debug!("cdp: no download dir configured — downloads go to Chrome default");
    }

    // Navigate and wait for the load event (or timeout).
    let nav_id = next_id();
    ws.send(WsMessage::Text(
        json!({ "id": nav_id, "method": "Page.navigate", "params": { "url": url } }).to_string(),
    ))
    .await
    .map_err(|e| Error::Transport(format!("cdp send: {e}")))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut loaded = false;
    while Instant::now() < deadline {
        // 1s idle is normal mid-load (redirect chains, TLS, silent-auth
        // round-trips) — keep waiting; only a real close aborts. Previously
        // any 1s gap errored out as "connection closed during load" and
        // triggered a full Chromium restart on healthy sessions.
        match tokio::time::timeout(Duration::from_secs(1), ws.next()).await {
            Err(_) => continue,
            Ok(None) => {
                return Err(Error::Transport(
                    "cdp: connection closed during load".into(),
                ))
            }
            Ok(Some(Err(e))) => return Err(Error::Transport(format!("cdp recv: {e}"))),
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v.get("method").and_then(|m| m.as_str()) == Some("Page.loadEventFired") {
                    // Page.enable on a freshly created target may replay the
                    // INITIAL about:blank load event (engines materialize
                    // pages lazily and emit the blank-page lifecycle on
                    // enable). Racing Target.createTarget{url}, that stale
                    // event would make us serialize the blank document.
                    // Trust the event only once the frame left about:blank;
                    // if the engine refuses the probe, trust the event.
                    loaded = frame_left_blank(ws).await.unwrap_or(true);
                    tracing::debug!("TEMP loadEvent seen left_blank={loaded}");
                    if loaded {
                        break;
                    }
                }
            }
            Ok(Some(Ok(WsMessage::Ping(p)))) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
            }
            Ok(Some(Ok(_))) => {}
        }
    }

    tracing::debug!("TEMP navwait done loaded={loaded}");
    // Extra grace for lazy JS frameworks.
    if js_wait_ms > 0 {
        tokio::time::sleep(Duration::from_millis(js_wait_ms)).await;
    }

    // SPA settle: client-rendered frameworks (React/Vue/Next) mount their
    // DOM AFTER Page.loadEventFired, so serializing right away yields an
    // empty shell (see #27). Poll body-text length: if it grew between two
    // samples the page is still rendering — keep waiting until stable (2
    // equal reads) or the cap expires. Static pages are stable on the first
    // two samples (~0.8s extra) and skip the wait.
    let settle_cap = Duration::from_secs(12);
    let settle_start = Instant::now();
    let mut prev_len: Option<usize> = None;
    let mut stable_rounds = 0u32;
    loop {
        if settle_start.elapsed() >= settle_cap {
            break;
        }
        let len = rpc_expect(
            ws,
            "Runtime.evaluate",
            json!({
                "expression": "document.body ? document.body.innerText.length : 0",
                "returnByValue": true
            }),
        )
        .await
        .ok()
        .and_then(|r| {
            r.get("result")
                .and_then(|v| v.get("value"))
                .and_then(|v| v.as_u64())
        })
        .map(|n| n as usize)
        .unwrap_or(0);
        match prev_len {
            Some(p) if p == len => {
                stable_rounds += 1;
                if stable_rounds >= 2 {
                    break;
                }
            }
            _ => {
                stable_rounds = 0;
                prev_len = Some(len);
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    if !loaded {
        tracing::warn!("cdp: load event not fired within 30s, reading DOM anyway");
    }

    // Cloudflare / Turnstile / PerimeterX challenges self-solve after a few
    // seconds of JS execution. Poll until the title stops being a challenge
    // page (max 15s), so we read the real content instead of a captcha.
    let mut challenge_waits = 0u32;
    while challenge_waits < 15 {
        let title = rpc_expect(
            ws,
            "Runtime.evaluate",
            json!({ "expression": "document.title", "returnByValue": true }),
        )
        .await
        .ok()
        .and_then(|r| {
            r.get("result")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
        let is_challenge = title.contains("Just a moment")
            || title.contains("Attention Required")
            || title.contains("cf-chl")
            || title.contains("Checking your browser")
            || title.contains("Access Denied");
        if !is_challenge {
            break;
        }
        challenge_waits += 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if challenge_waits > 0 {
        tracing::info!("cdp: challenge page detected, waited {challenge_waits}s");
    }

    // Serialize the rendered document.
    let expr = "JSON.stringify({title: document.title, url: location.href, html: document.documentElement.outerHTML})";
    let result = rpc_expect(
        ws,
        "Runtime.evaluate",
        json!({
            "expression": expr,
            "returnByValue": true,
            "awaitPromise": true
        }),
    )
    .await?;

    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Parse("cdp evaluate: no value returned".into()))?;
    let parsed: Value = serde_json::from_str(value)
        .map_err(|e| Error::Parse(format!("cdp evaluate payload: {e}")))?;

    let html = parsed
        .get("html")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = parsed
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let final_url = parsed
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or(url)
        .to_string();

    Ok((html, title, final_url))
}

/// Hide automation fingerprints before the page runs any script:
/// - override the User-Agent (removes the `HeadlessChrome` marker)
/// - neuter `navigator.webdriver`
/// - restore `window.chrome` / `navigator.plugins` shape (headless lacks them)
async fn stealth_setup(
    ws: &mut CdpWs,
    user_agent: &str,
    stealth: bool,
    preload_script: Option<&std::path::Path>,
) -> Result<()> {
    if let Err(e) = rpc_expect(
        ws,
        "Emulation.setUserAgentOverride",
        json!({
            "userAgent": user_agent,
            "acceptLanguage": "en-US,en;q=0.9,vi;q=0.8",
            "platform": "Linux x86_64"
        }),
    )
    .await
    {
        tracing::warn!("cdp: UA override failed: {e}");
    }
    let stealth_js = format!(
        r#"(() => {{
    Object.defineProperty(navigator, 'webdriver', {{ get: () => undefined }});
    Object.defineProperty(navigator, 'userAgent', {{ get: () => {ua_json} }});
    if (!window.chrome) {{
        window.chrome = {{ runtime: {{}} }};
    }}
    Object.defineProperty(navigator, 'plugins', {{
        get: () => [1, 2, 3, 4, 5],
    }});
    Object.defineProperty(navigator, 'languages', {{
        get: () => ['en-US', 'en', 'vi'],
    }});
    Object.defineProperty(navigator, 'hardwareConcurrency', {{
        get: () => 8,
    }});
    Object.defineProperty(navigator, 'deviceMemory', {{
        get: () => 8,
    }});
}})();
"#,
        ua_json = serde_json::to_string(user_agent).map_err(|e| Error::Parse(e.to_string()))?
    );
    if stealth {
        let _ = rpc_expect(
            ws,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": stealth_js }),
        )
        .await;
    }
    // Optional user preload hook (--preload / LIGHTBROWSE_PRELOAD): runs
    // before the page's own scripts, e.g. fetch/XHR wrappers for API
    // discovery (see #31).
    if let Some(path) = preload_script {
        match std::fs::read_to_string(path) {
            Ok(source) => {
                let _ = rpc_expect(
                    ws,
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": source }),
                )
                .await;
            }
            Err(e) => {
                tracing::warn!("cdp: preload script {} unreadable: {e}", path.display());
            }
        }
    }
    Ok(())
}

/// One-shot JS evaluation on a page websocket (opens + closes its own ws).
/// Generate a plausible test value for an unmatched form field, based on its
/// type and normalized name/label/placeholder hints. Vietnamese-aware.
fn auto_value(ftype: &str, hints: &str, rnd: &str, options: &[Value]) -> String {
    match ftype {
        "email" => format!("lb.{rnd}@test.dev"),
        "password" => format!("Passw0rd!{rnd}"),
        "tel" | "phone" => {
            // digits-only suffix (rnd is alphanumeric — filter to digits)
            let digits: String = rnd.chars().filter(|c| c.is_ascii_digit()).take(8).collect();
            format!("09{digits}")
        }
        "number" => {
            if hints.contains("tuoi") || hints.contains("age") {
                "25".into()
            } else if hints.contains("so luong") || hints.contains("quantity") {
                "2".into()
            } else {
                "42".into()
            }
        }
        "date" => "2026-08-30".into(),
        "select" => options
            .first()
            .and_then(|o| o.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "1".into()),
        "checkbox" | "radio" => "true".into(),
        _ => {
            if hints.contains("email") {
                format!("lb.{rnd}@test.dev")
            } else if hints.contains("user")
                || hints.contains("tai khoan")
                || hints.contains("ten dang nhap")
            {
                format!("lbuser{rnd}")
            } else if hints.contains("pass") || hints.contains("mat khau") {
                format!("Passw0rd!{rnd}")
            } else if hints.contains("ho") || hints.contains("ten") || hints.contains("name") {
                format!("Nguyen Van {rnd}")
            } else if hints.contains("sdt")
                || hints.contains("phone")
                || hints.contains("dien thoai")
            {
                let digits: String = rnd.chars().filter(|c| c.is_ascii_digit()).take(8).collect();
                format!("09{digits}")
            } else if hints.contains("dia chi")
                || hints.contains("address")
                || hints.contains("city")
                || hints.contains("thanh pho")
            {
                "Ha Noi".into()
            } else if hints.contains("birth")
                || hints.contains("ngay sinh")
                || hints.contains("namsinh")
            {
                "1991-04-05".into()
            } else if hints.contains("gioi tinh") || hints.contains("gender") {
                "Nam".into()
            } else if ftype == "textarea" {
                "Test content generated by lightbrowse form filler.".into()
            } else {
                format!("test{rnd}")
            }
        }
    }
}

/// Short pseudo-random alphanumeric suffix for generated values
/// (time + thread-id hash — no extra crate needed).
fn rand_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut seed = t as u64 ^ std::process::id() as u64;
    let mut out = String::with_capacity(10);
    for _ in 0..10 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let c = ((seed >> 33) % 36) as u8;
        out.push(if c < 10 {
            (b'0' + c) as char
        } else {
            (b'a' + c - 10) as char
        });
    }
    out
}

async fn evaluate_js(ws_url: &str, expression: &str) -> Result<Value> {
    let mut ws = take_page_ws(ws_url).await?;
    let result = rpc_expect(
        &mut ws,
        "Runtime.evaluate",
        json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
    )
    .await;
    match &result {
        Ok(_) => keep_page_ws(ws_url, ws),
        Err(_) => drop_page_ws(ws_url),
    }
    let v = result?;
    v.get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .ok_or_else(|| Error::Parse("evaluate: no value returned".into()))
}

/// Result of an across-frames evaluation: the value plus the id of the
/// frame that produced it (`None` = main frame).
struct FrameEval {
    frame_id: Option<String>,
    value: Value,
}

/// Execute `expression` in the main frame first, then in every child frame
/// (iframe), returning the first non-null value and its frame. Lets
/// selectors reach elements inside iframes — e.g. Microsoft's
/// `fpt.live.com` login fields, invisible to the top-level document.
/// Cross-origin iframes (OOPIFs) are discovered via Target.getTargets as a
/// last resort — they never appear in Page.getFrameTree.
async fn eval_across_frames(port: u16, ws_url: &str, expression: &str) -> Result<FrameEval> {
    let mut ws = take_page_ws(ws_url).await?;
    // Every early return below keeps the connection cached: rpc failures on
    // individual frames are normal (cross-origin frames), not corruption.

    // Main frame first (no contextId = default context).
    if let Ok(v) = rpc_expect(
        &mut ws,
        "Runtime.evaluate",
        json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
    )
    .await
    {
        if let Some(val) = v.pointer("/result/value") {
            if !val.is_null() && val.as_str() != Some("undefined") {
                keep_page_ws(ws_url, ws);
                return Ok(FrameEval {
                    frame_id: None,
                    value: val.clone(),
                });
            }
        }
    }

    // Child frames via isolated worlds.
    // CDP returns { frameTree: { frame: {...}, childFrames: [...] } }.
    let tree = rpc_frame_tree(&mut ws).await?;
    let main_id = tree
        .pointer("/frameTree/frame/id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut frames: Vec<String> = Vec::new();
    fn walk_frames(node: &Value, out: &mut Vec<String>, main: &str) {
        if let Some(id) = node.pointer("/frame/id").and_then(|v| v.as_str()) {
            if id != main {
                out.push(id.to_string());
            }
        }
        if let Some(children) = node.get("childFrames").and_then(|c| c.as_array()) {
            for c in children {
                walk_frames(c, out, main);
            }
        }
    }
    if let Some(ft) = tree.get("frameTree") {
        walk_frames(ft, &mut frames, &main_id);
    }

    for fid in frames {
        // NOTE: "grantUniveralAccess" is CDP's historical spelling.
        let world = rpc_expect(
            &mut ws,
            "Page.createIsolatedWorld",
            json!({"frameId": fid, "worldName": "lb-frame", "grantUniveralAccess": true}),
        )
        .await;
        let Ok(world) = world else {
            continue;
        };
        let Some(ctx) = world.get("executionContextId").and_then(|v| v.as_u64()) else {
            continue;
        };
        if let Ok(v) = rpc_expect(
            &mut ws,
            "Runtime.evaluate",
            json!({
                "contextId": ctx,
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await
        {
            if let Some(val) = v.pointer("/result/value") {
                if !val.is_null() && val.as_str() != Some("undefined") {
                    keep_page_ws(ws_url, ws);
                    return Ok(FrameEval {
                        frame_id: Some(fid.clone()),
                        value: val.clone(),
                    });
                }
            }
        }
    }
    // OOPIF fallback: cross-site iframes are separate browser targets and
    // never show up in Page.getFrameTree — reach them directly.
    if let Some((tid, val)) = eval_oopif_targets(port, expression)
        .await
        .into_iter()
        .next()
    {
        keep_page_ws(ws_url, ws);
        return Ok(FrameEval {
            frame_id: Some(tid),
            value: val,
        });
    }
    keep_page_ws(ws_url, ws);
    Err(Error::Parse("no frame returned a value".into()))
}

/// Value-only wrapper (frame id discarded) — for callers that don't need
/// frame-aware coordinates.
async fn eval_across_frames_value(port: u16, ws_url: &str, expression: &str) -> Result<Value> {
    eval_across_frames(port, ws_url, expression)
        .await
        .map(|fe| fe.value)
}

/// Discover cross-origin iframes (OOPIFs) and evaluate `expression` in each
/// one's own session. Out-of-process frames are invisible to the embedding
/// page's `Page.getFrameTree` (verified on Chrome 149: an embedded
/// login.live.com/Me.htm iframe never appears in the tree, even after
/// `load`), so they must be reached through the browser-level target list.
/// Returns (target_id, value) for every non-null result — target_id doubles
/// as the frameId for DOM.getFrameOwner, so clicks/offset still work.
async fn eval_oopif_targets(port: u16, expression: &str) -> Vec<(String, Value)> {
    // Browser-level ws — Target.getTargets is browser-scoped.
    let Ok(version) = reqwest::get(format!("http://127.0.0.1:{port}/json/version")).await else {
        return Vec::new();
    };
    let Ok(version) = version.json::<Value>().await else {
        return Vec::new();
    };
    let Some(browser_ws) = version.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let Ok((mut ws, _)) = tokio_tungstenite::connect_async(browser_ws).await else {
        return Vec::new();
    };
    let Ok(targets) = rpc_expect(&mut ws, "Target.getTargets", json!({})).await else {
        let _ = ws.close(None).await;
        return Vec::new();
    };
    let _ = ws.close(None).await;

    let mut out = Vec::new();
    let infos = targets
        .pointer("/targetInfos")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for t in infos {
        if t.get("type").and_then(|v| v.as_str()) != Some("iframe") {
            continue;
        }
        let Some(tid) = t.get("targetId").and_then(|v| v.as_str()) else {
            continue;
        };
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if url.is_empty() || url == "about:blank" {
            continue;
        }
        let iframe_ws = format!("ws://127.0.0.1:{port}/devtools/page/{tid}");
        let Ok((mut iws, _)) = tokio_tungstenite::connect_async(&iframe_ws).await else {
            continue;
        };
        if let Ok(v) = rpc_expect(
            &mut iws,
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await
        {
            if let Some(val) = v.pointer("/result/value") {
                if !val.is_null() && val.as_str() != Some("undefined") {
                    out.push((tid.to_string(), val.clone()));
                }
            }
        }
        let _ = iws.close(None).await;
    }
    out
}

/// Top-viewport offset (x, y) of an iframe element inside its parent
/// document, via the CDP DOM domain. Used to convert frame-local element
/// coordinates (getBoundingClientRect) into page-viewport coordinates that
/// `Input.dispatchMouseEvent` understands.
async fn iframe_viewport_offset(ws: &mut CdpWs, frame_id: &str) -> Option<(f64, f64)> {
    let _ = rpc_expect(ws, "DOM.enable", json!({})).await;
    let owner = rpc_expect(ws, "DOM.getFrameOwner", json!({ "frameId": frame_id }))
        .await
        .ok()?;
    tracing::debug!("cdp: getFrameOwner -> {owner}");
    // Modern Chrome returns backendNodeId; older returns nodeId. getBoxModel
    // accepts either.
    let params = if let Some(bid) = owner.get("backendNodeId").and_then(|v| v.as_u64()) {
        json!({ "backendNodeId": bid })
    } else {
        let nid = owner.get("nodeId").and_then(|v| v.as_u64())?;
        json!({ "nodeId": nid })
    };
    let boxed = rpc_expect(ws, "DOM.getBoxModel", params).await.ok()?;
    tracing::debug!("cdp: getBoxModel -> {boxed}");
    let border = boxed.pointer("/model/border").and_then(|b| b.as_array())?;
    // Flat list: [x1, y1, x2, y2, x3, y3, x4, y4] (top-left first).
    let x = border.first()?.as_f64()?;
    let y = border.get(1)?.as_f64()?;
    Some((x, y))
}

/// Collect the rendered HTML of every child frame (iframe) of the page, so
/// snapshot extraction sees login forms and other frame-hosted content.
async fn collect_frame_htmls(port: u16, ws_url: &str) -> Vec<String> {
    let Ok(mut ws) = take_page_ws(ws_url).await else {
        return Vec::new();
    };
    let Ok(tree) = rpc_frame_tree(&mut ws).await else {
        drop_page_ws(ws_url);
        return Vec::new();
    };
    let main_id = tree
        .pointer("/frameTree/frame/id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut frames: Vec<String> = Vec::new();
    fn walk_frames(node: &Value, out: &mut Vec<String>, main: &str) {
        if let Some(id) = node.pointer("/frame/id").and_then(|v| v.as_str()) {
            if id != main {
                out.push(id.to_string());
            }
        }
        if let Some(children) = node.get("childFrames").and_then(|c| c.as_array()) {
            for c in children {
                walk_frames(c, out, main);
            }
        }
    }
    walk_frames(&tree, &mut frames, &main_id);

    if let Some(ft) = tree.get("frameTree") {
        walk_frames(ft, &mut frames, &main_id);
    }

    let mut htmls = Vec::new();
    for fid in frames {
        let Ok(world) = rpc_expect(
            &mut ws,
            "Page.createIsolatedWorld",
            json!({"frameId": fid, "worldName": "lb-frame", "grantUniveralAccess": true}),
        )
        .await
        else {
            continue;
        };
        let Some(ctx) = world.get("executionContextId").and_then(|v| v.as_u64()) else {
            continue;
        };
        if let Ok(v) = rpc_expect(
            &mut ws,
            "Runtime.evaluate",
            json!({
                "contextId": ctx,
                "expression": "document.documentElement.outerHTML",
                "returnByValue": true
            }),
        )
        .await
        {
            if let Some(h) = v.pointer("/result/value").and_then(|x| x.as_str()) {
                if !h.is_empty() {
                    htmls.push(h.to_string());
                }
            }
        }
    }
    // OOPIF fallback: cross-site iframes don't show up in the frame tree.
    for (_, val) in eval_oopif_targets(port, "document.documentElement.outerHTML").await {
        if let Some(h) = val.as_str() {
            if !h.is_empty() {
                htmls.push(h.to_string());
            }
        }
    }
    keep_page_ws(ws_url, ws);
    htmls
}

/// Send a command and wait for its response (ignoring events in between).
/// The 20s deadline is the OVERALL cap; short 1s read timeouts (a busy page
/// can stall longer between CDP messages) just keep waiting — only a real
/// websocket close or protocol error aborts the call.
async fn rpc_expect(ws: &mut CdpWs, method: &str, params: Value) -> Result<Value> {
    let id = next_id();
    ws.send(WsMessage::Text(
        json!({ "id": id, "method": method, "params": params }).to_string(),
    ))
    .await
    .map_err(|e| Error::Transport(format!("cdp send {method}: {e}")))?;

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() >= deadline {
            return Err(Error::Transport(format!("cdp: {method} timed out")));
        }
        match tokio::time::timeout(Duration::from_secs(1), ws.next()).await {
            // 1s idle — page is busy; keep waiting until the deadline.
            Err(_) => continue,
            // Real websocket close → abort ("Trying to work with closed connection").
            Ok(None) => return Err(Error::Transport(format!("cdp: {method} connection closed"))),
            Ok(Some(Err(e))) => return Err(Error::Transport(format!("cdp recv {method}: {e}"))),
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                    if let Some(err) = v.get("error") {
                        return Err(Error::Transport(format!("cdp {method} error: {err}")));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            Ok(Some(Ok(WsMessage::Ping(p)))) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// How a profile-holding process relates to a live browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileProcKind {
    /// Parented to a live lightbrowse server — leave it alone.
    LiveOwner,
    /// Parented to another browser process (renderer/zygote) — part of a
    /// running browser tree, not an orphan.
    BrowserChild,
    /// Parent is init/a subreaper/dead — an orphaned browser main.
    Orphan,
}

/// Sanitize a caller-supplied download filename so it cannot escape the
/// download directory. Returns `None` for path separators, `..`/`.`, absolute
/// paths, drive/ADS colons, and empty names.
fn safe_download_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return None;
    }
    if std::path::Path::new(name).is_absolute() {
        return None;
    }
    Some(name.to_string())
}

/// True when `cmd` carries `--user-data-dir=<needle>` as an exact argument
/// (boundary-checked), so a profile path that is merely a prefix of a longer
/// one (`/tmp/p` vs `/tmp/profile`) can never match.
fn holds_profile(cmd: &str, needle: &str) -> bool {
    let want = format!("--user-data-dir={needle}");
    let bytes = cmd.as_bytes();
    let mut from = 0;
    while let Some(rel) = cmd[from..].find(&want) {
        let start = from + rel;
        let end = start + want.len();
        let before_ok = start == 0 || bytes[start - 1] == b' ';
        let after_ok = end == bytes.len() || bytes[end] == b' ';
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Classify a profile-holding process from its parent. A process parented to
/// *this* server is the authoritative live owner (robust even if the binary was
/// renamed or wrapped); otherwise fall back to the parent's command line,
/// matched case-insensitively because macOS reports `Google Chrome` (capital C)
/// while Linux uses lowercase `chrome`.
fn classify_profile_proc(ppid: u32, parent_cmd: Option<&str>) -> ProfileProcKind {
    if ppid == std::process::id() {
        return ProfileProcKind::LiveOwner;
    }
    let parent = parent_cmd.unwrap_or("").to_ascii_lowercase();
    if parent.contains("lightbrowse") {
        ProfileProcKind::LiveOwner
    } else if ["chrome", "chromium", "msedge"]
        .iter()
        .any(|b| parent.contains(b))
    {
        ProfileProcKind::BrowserChild
    } else {
        ProfileProcKind::Orphan
    }
}

/// Parse one `ps -axo pid=,ppid=,command=` line into `(pid, ppid, command)`.
///
/// macOS right-aligns PID/PPID, so fields are separated by runs of spaces.
/// `splitn(3, char::is_whitespace)` does *not* skip repeated separators and
/// yields an empty PPID for a padded line (silently skipping the process), so
/// tokenize the two leading fields explicitly and keep the remaining command
/// text verbatim (preserving any spaces inside `--user-data-dir=...`).
#[cfg(any(target_os = "macos", test))]
fn parse_ps_line(line: &str) -> Option<(u32, u32, String)> {
    let line = line.trim_start();
    let pid_end = line.find(char::is_whitespace).unwrap_or(line.len());
    let rest = line[pid_end..].trim_start();
    if rest.is_empty() {
        return None;
    }
    let ppid_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let cmd = rest[ppid_end..].trim_start();
    let pid = line[..pid_end].parse::<u32>().ok()?;
    let ppid = rest[..ppid_end].parse::<u32>().ok()?;
    Some((pid, ppid, cmd.to_string()))
}

/// Reap orphaned Chromium processes that hold OUR profile dir and clear
/// their stale profile locks, so a fresh spawn never hangs on a
/// SingletonLock left by a hard-killed previous server.
///
/// Linux inspects `/proc`; macOS parses `ps -axo pid=,ppid=,command=` (there
/// is no /proc). A browser whose parent is NOT a live lightbrowse server and
/// NOT another browser process (i.e. it was reparented to init/a subreaper
/// after its parent died) is safe to SIGKILL; a live owner is left untouched,
/// and locks are only removed when no live owner remains.
fn clean_stale_profile_locks(user_data: &std::path::Path) {
    let needle = user_data.display().to_string();

    // Snapshot (pid, ppid, command) for every live process.
    let mut all: Vec<(u32, u32, String)> = Vec::new();
    // Whether we could actually enumerate processes on this platform. Lock
    // removal requires a successful scan — "unsupported" or "inspection
    // failed" must never be treated as "no live owner" (which would delete
    // locks a running browser still holds, e.g. on Windows).
    let mut scanned = false;

    #[cfg(target_os = "linux")]
    {
        if let Ok(rd) = std::fs::read_dir("/proc") {
            scanned = true;
            for e in rd.flatten() {
                let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let cmd = std::str::from_utf8(&cmdline)
                    .unwrap_or("")
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let ppid = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(3)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                all.push((pid, ppid, cmd));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,command="])
            .output()
        {
            scanned = true;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some((pid, ppid, cmd)) = parse_ps_line(line) {
                    all.push((pid, ppid, cmd));
                }
            }
        }
    }

    let by_pid: std::collections::HashMap<u32, &str> =
        all.iter().map(|(p, _, c)| (*p, c.as_str())).collect();

    let mut live_owner = false;
    let mut found = 0usize;
    let mut killed = 0usize;
    for (pid, ppid, cmd) in &all {
        if !holds_profile(cmd, &needle) {
            continue;
        }
        // Decide ownership: the browser MAIN process is directly parented to
        // the lightbrowse server; its children (renderers, zygotes — same
        // cmdline profile) are parented to another browser process.
        match classify_profile_proc(*ppid, by_pid.get(ppid).copied()) {
            ProfileProcKind::LiveOwner => live_owner = true,
            ProfileProcKind::BrowserChild => found += 1,
            ProfileProcKind::Orphan => {
                // Parent is init, a subreaper, or dead — an orphaned browser
                // main. Kill it; children die with it.
                killed += 1;
                tracing::warn!(
                    "cdp: killing orphaned Chromium (pid {pid}) holding profile {needle}"
                );
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
            }
        }
    }
    tracing::debug!(
        "cdp: profile-lock scan for {needle}: {found} chrome procs, {killed} orphaned killed, live_owner={live_owner}"
    );
    if scanned && !live_owner {
        for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let p = user_data.join(name);
            if p.exists() {
                tracing::info!("cdp: removing stale profile lock {}", p.display());
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// Heuristic: does this error mean the CDP websocket / browser died?
/// (e.g. "Trying to work with closed connection" from tokio-tungstenite)
fn is_connection_error(e: &Error) -> bool {
    let msg = e.to_string().to_ascii_lowercase();
    msg.contains("closed connection")
        || msg.contains("connection closed")
        || msg.contains("connection refused")
        || msg.contains("connection reset")
        || msg.contains("unexpected eof")
        || msg.contains("broken pipe")
        || msg.contains("i/o error: connection")
}

/// A CDP error worth retrying at a higher level: transport failures and
/// internal RPC timeouts (a busy renderer can stall a single call past its
/// deadline). The caller decides how many retries are worth it.
fn is_recoverable(e: &Error) -> bool {
    is_connection_error(e) || e.to_string().to_ascii_lowercase().contains("timed out")
}

/// Epoch milliseconds — timestamps for download events / network capture.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `Page.getFrameTree` with internal retry + backoff: a single stalled RPC
/// (busy renderer, page mid-navigation) used to fail the whole call with a
/// "Page.getFrameTree timed out" noise error even though the connection is
/// healthy (see #26). Retries twice with short backoff, then gives up.
async fn rpc_frame_tree(ws: &mut CdpWs) -> Result<Value> {
    let mut last = None;
    for attempt in 0..3 {
        match rpc_expect(ws, "Page.getFrameTree", json!({})).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = Some(e);
                if !is_recoverable(last.as_ref().unwrap()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300 * (attempt + 1))).await;
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::Transport("cdp: Page.getFrameTree failed".into())))
}

/// Background loop for network capture (#29/#31): holds a DevTools
/// connection to the active tab open, listens for Network events and stores
/// compact request/response/failure records into a bounded ring buffer.
/// Exits when the tab's websocket closes (tab recreated / browser reset) or
/// the caller cancels the token; always clears `capturing` on exit.
async fn network_capture_loop(
    ws_url: &str,
    log: &Arc<Mutex<VecDeque<Value>>>,
    token: &CancellationToken,
    session_id: &str,
) -> Result<()> {
    let session_id = session_id.to_string();
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| Error::Transport(format!("cdp connect: {e}")))?;
    rpc_expect(&mut ws, "Network.enable", json!({})).await?;
    loop {
        tokio::select! {
            _ = token.cancelled() => {
                let _ = ws.close(None).await;
                return Ok(());
            }
            msg = ws.next() => {
                match msg {
                    None => return Ok(()), // ws closed → tab gone; capture ends
                    Some(Err(e)) => return Err(Error::Transport(format!("cdp recv: {e}"))),
                    Some(Ok(WsMessage::Text(t))) => {
                        let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                        if let Some(m) = v.get("method").and_then(|m| m.as_str()) {
                            let entry = match m {
                                "Network.requestWillBeSent" => Some(json!({
                                    "ts": now_ms(),
                                    "kind": "request",
                                    "request_id": v.pointer("/params/requestId"),
                                    "url": v.pointer("/params/request/url").and_then(|u| u.as_str()).unwrap_or(""),
                                    "method": v.pointer("/params/request/method").and_then(|u| u.as_str()).unwrap_or(""),
                                    "type": v.pointer("/params/type"),
                                })),
                                "Network.responseReceived" => Some(json!({
                                    "ts": now_ms(),
                                    "kind": "response",
                                    "request_id": v.pointer("/params/requestId"),
                                    "url": v.pointer("/params/response/url").and_then(|u| u.as_str()).unwrap_or(""),
                                    "status": v.pointer("/params/response/status"),
                                    "mime": v.pointer("/params/response/mimeType").and_then(|u| u.as_str()).unwrap_or(""),
                                })),
                                "Network.loadingFailed" => Some(json!({
                                    "ts": now_ms(),
                                    "kind": "failed",
                                    "request_id": v.pointer("/params/requestId"),
                                    "error": v.pointer("/params/errorText"),
                                })),
                                _ => None,
                            };
                            if let Some(mut entry) = entry {
                                if let Some(obj) = entry.as_object_mut() {
                                    obj.insert(
                                        "session".into(),
                                        Value::String(session_id.clone()),
                                    );
                                }
                                let mut guard = log.lock().unwrap_or_else(|e| e.into_inner());
                                if guard.len() >= 500 {
                                    guard.pop_front();
                                }
                                guard.push_back(entry);
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// Errors a read-only op should self-heal from: a dead/restarted renderer
/// surfaces either as a ws reset (`is_connection_error`) or — when the
/// browser keeps the socket open but the renderer never answers (SIGKILL /
/// OOM-killed renderer) — as a 20s `timed out`. In both cases the tab is
/// gone and retrying on a re-created tab is the only useful outcome.
fn is_recoverable_error(e: &Error) -> bool {
    is_connection_error(e) || e.to_string().to_ascii_lowercase().contains("timed out")
}

/// Background listener on the browser-level CDP socket that logs renderer
/// crashes (`Target.targetCrashed`). A crashed renderer closes its tab's
/// DevTools socket with "Connection reset without closing handshake" — this
/// event is what tells us it was a crash (e.g. a heavy SPA like Teams
/// exceeding the V8 heap cap), not a network problem. Reconnects on socket
/// death (browser restart) and exits on backend shutdown.
fn spawn_crash_listener(browser_ws: String, shutdown: CancellationToken) {
    tokio::spawn(async move {
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            let Ok((mut ws, _)) = tokio_tungstenite::connect_async(&browser_ws).await else {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            // Snapshot targetId → URL for crash diagnostics.
            let mut urls: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            if let Ok(t) = rpc_expect(&mut ws, "Target.getTargets", json!({})).await {
                if let Some(infos) = t.pointer("/targetInfos").and_then(|v| v.as_array()) {
                    for i in infos {
                        if let (Some(tid), Some(u)) = (
                            i.get("targetId").and_then(|v| v.as_str()),
                            i.get("url").and_then(|v| v.as_str()),
                        ) {
                            urls.insert(tid.to_string(), u.to_string());
                        }
                    }
                }
            }
            loop {
                if shutdown.is_cancelled() {
                    let _ = ws.close(None).await;
                    return;
                }
                match tokio::time::timeout(Duration::from_secs(1), ws.next()).await {
                    // Idle is fine for a listener — keep waiting.
                    Err(_) => continue,
                    Ok(None) => break,
                    Ok(Some(Err(e))) => {
                        tracing::debug!("cdp: crash listener ws error: {e}");
                        break;
                    }
                    Ok(Some(Ok(WsMessage::Ping(p)))) => {
                        let _ = ws.send(WsMessage::Pong(p)).await;
                    }
                    Ok(Some(Ok(WsMessage::Text(t)))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            if v.get("method").and_then(|m| m.as_str())
                                == Some("Target.targetCrashed")
                            {
                                let tid = v
                                    .pointer("/params/targetId")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("?");
                                let status = v
                                    .pointer("/params/status")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("?");
                                let code = v
                                    .pointer("/params/errorCode")
                                    .and_then(|x| x.as_i64())
                                    .unwrap_or(-1);
                                let url = urls.get(tid).cloned().unwrap_or_else(|| "?".into());
                                tracing::warn!(
                                    "cdp: TARGET CRASHED target={tid} url={url} status={status} errorCode={code} — this tab's DevTools socket will reset (Connection reset without closing handshake)"
                                );
                            }
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                }
            }
            let _ = ws.close(None).await;
        }
    });
}

fn next_id() -> u64 {
    RPC_ID.fetch_add(1, Ordering::Relaxed)
}

fn urlencoding(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            let mut buf = [0u8; 4];
            let bytes = c.encode_utf8(&mut buf).as_bytes();
            bytes
                .iter()
                .map(|&b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{:02X}", b),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Runbook execution (replay a recorded action recipe)
// ---------------------------------------------------------------------------

/// Result of running one step.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StepOutcome {
    pub step: usize,
    pub action: String,
    pub ok: bool,
    pub detail: String,
}

/// Result of a full runbook run.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RunbookOutcome {
    pub url: String,
    pub ok: bool,
    pub steps: Vec<StepOutcome>,
    /// Final page state after the run (title + text preview) so callers can
    /// confirm the run actually achieved its goal (e.g. logged in).
    pub final_title: String,
    pub final_text_preview: String,
}

/// Substitute `{{VAR}}` placeholders in a string.
fn fill_vars(template: &str, vars: &std::collections::HashMap<String, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

/// Replay a runbook against the CDP backend.
///
/// `steps` come from `runbook/save` (recorded trail). Each element step tries
/// its primary selector, then fallbacks (id/name/placeholder), so replays
/// survive small DOM changes.
pub async fn run_runbook(
    cdp: &CdpBackend,
    url: &str,
    steps: &[RunbookStep],
    vars: &std::collections::HashMap<String, String>,
) -> Result<RunbookOutcome> {
    let mut outcomes = Vec::new();
    let mut ok_all = true;

    cdp.navigate(&Session::new(), url).await?;

    for (i, step) in steps.iter().enumerate() {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(sel) = &step.selector {
            candidates.push(fill_vars(sel, vars));
        }
        for fb in &step.fallbacks {
            candidates.push(fill_vars(fb, vars));
        }

        let outcome = match step.action.as_str() {
            "click" => {
                let mut detail = String::new();
                let mut done = false;
                for sel in &candidates {
                    match cdp.click(sel, None).await {
                        Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => {
                            detail = format!("clicked {sel}");
                            done = true;
                            break;
                        }
                        Ok(v) => {
                            detail = v
                                .get("reason")
                                .and_then(|r| r.as_str())
                                .unwrap_or("failed")
                                .to_string();
                        }
                        Err(e) => detail = e.to_string(),
                    }
                }
                StepOutcome {
                    step: i,
                    action: "click".into(),
                    ok: done,
                    detail,
                }
            }
            "type" => {
                // Secret steps get their value from a variable (e.g. PASSWORD
                // bound to `vault:<name>.password`) — the literal is never
                // stored in the runbook, only a `{{PASSWORD}}` template.
                let text = if step.secret {
                    let var = secret_var_name(step.secret_ref.as_deref());
                    match vars.get(var) {
                        Some(v) => v.clone(),
                        None => {
                            ok_all = false;
                            outcomes.push(StepOutcome {
                                step: i,
                                action: "type".into(),
                                ok: false,
                                detail: format!(
                                    "secret value missing — pass variable {var} (e.g. vault:<name>.password)"
                                ),
                            });
                            continue;
                        }
                    }
                } else {
                    fill_vars(step.text.as_deref().unwrap_or(""), vars)
                };
                let mut detail = String::new();
                let mut done = false;
                for sel in &candidates {
                    // Replay through the explicit secret path so redaction is
                    // guaranteed even if the page changes during input.
                    let typed = if step.secret {
                        cdp.type_text_secret(sel, &text, None).await
                    } else {
                        cdp.type_text(sel, &text, None).await
                    };
                    match typed {
                        Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => {
                            detail = format!("typed into {sel}");
                            done = true;
                            break;
                        }
                        Ok(v) => {
                            detail = v
                                .get("reason")
                                .and_then(|r| r.as_str())
                                .unwrap_or("failed")
                                .to_string();
                        }
                        Err(e) => detail = e.to_string(),
                    }
                }
                StepOutcome {
                    step: i,
                    action: "type".into(),
                    ok: done,
                    detail,
                }
            }
            "press" => {
                let key = fill_vars(step.key.as_deref().unwrap_or("Enter"), vars);
                match cdp.press_key(&key, None).await {
                    Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => StepOutcome {
                        step: i,
                        action: "press".into(),
                        ok: true,
                        detail: format!("pressed {key}"),
                    },
                    Ok(v) => StepOutcome {
                        step: i,
                        action: "press".into(),
                        ok: false,
                        detail: v.to_string(),
                    },
                    Err(e) => StepOutcome {
                        step: i,
                        action: "press".into(),
                        ok: false,
                        detail: e.to_string(),
                    },
                }
            }
            "wait" => {
                // Legacy blind sleep — kept for runbooks recorded before
                // wait_for existed. New recordings use wait_for instead.
                let ms = step.ms.unwrap_or(1000).min(60_000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                StepOutcome {
                    step: i,
                    action: "wait".into(),
                    ok: true,
                    detail: format!("waited {ms}ms"),
                }
            }
            "wait_for" => {
                let cond = WaitCondition {
                    selector: step.selector.as_ref().map(|s| fill_vars(s, vars)),
                    text: step.text.as_ref().map(|t| fill_vars(t, vars)),
                    url_contains: step.url_contains.as_ref().map(|u| fill_vars(u, vars)),
                    expression: step.expression.as_ref().map(|e| fill_vars(e, vars)),
                    timeout_ms: step.timeout_ms.or(step.ms).unwrap_or(10_000),
                    poll_ms: 100,
                };
                match cdp.wait_for(&cond, None).await {
                    Ok(v) => {
                        let found = v.get("found").and_then(|x| x.as_bool()) == Some(true);
                        let waited = v.get("waited_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                        StepOutcome {
                            step: i,
                            action: "wait_for".into(),
                            ok: found,
                            detail: if found {
                                format!("condition met after {waited}ms")
                            } else {
                                format!("timeout after {waited}ms (condition: {})", cond.kinds())
                            },
                        }
                    }
                    Err(e) => StepOutcome {
                        step: i,
                        action: "wait_for".into(),
                        ok: false,
                        detail: e.to_string(),
                    },
                }
            }
            "assert" => {
                let mut found = false;
                for sel in &candidates {
                    if let Ok(v) = cdp
                        .evaluate(
                            &format!(
                                "(() => !!document.querySelector({}))",
                                serde_json::to_string(sel).unwrap_or_default()
                            ),
                            None,
                        )
                        .await
                    {
                        if v.as_bool() == Some(true) {
                            found = true;
                            break;
                        }
                    }
                }
                StepOutcome {
                    step: i,
                    action: "assert".into(),
                    ok: found,
                    detail: if found {
                        format!("found {candidates:?}")
                    } else {
                        "assertion failed".into()
                    },
                }
            }
            other => StepOutcome {
                step: i,
                action: other.into(),
                ok: false,
                detail: format!("unknown action '{other}'"),
            },
        };
        if !outcome.ok {
            ok_all = false;
        }
        outcomes.push(outcome);
    }

    // Capture the final page state so callers can verify the goal.
    let (html, title, _) = cdp.current_dom(None).await.unwrap_or_default();
    let text = lightbrowse_core::extract::extract_text(&html);

    Ok(RunbookOutcome {
        url: url.to_string(),
        ok: ok_all,
        steps: outcomes,
        final_title: title,
        final_text_preview: text.text.chars().take(2000).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_local_endpoint_cases() {
        assert_eq!(
            parse_local_endpoint("http://127.0.0.1:9333"),
            Some(("127.0.0.1".into(), 9333))
        );
        assert_eq!(
            parse_local_endpoint("http://localhost:9222"),
            Some(("127.0.0.1".into(), 9222))
        );
        // ws + path suffixes: still resolvable to a local port.
        assert_eq!(
            parse_local_endpoint("http://127.0.0.1:9333/devtools/browser"),
            Some(("127.0.0.1".into(), 9333))
        );
        // Remote host: never spawn onto it.
        assert_eq!(parse_local_endpoint("http://10.0.0.5:9222"), None);
        assert_eq!(parse_local_endpoint("ws://127.0.0.1:9222"), None);
        // No port: not spawnable.
        assert_eq!(parse_local_endpoint("http://127.0.0.1"), None);
    }

    #[test]
    fn urlenc() {
        assert_eq!(
            urlencoding("https://a.com/?x=1&y=2"),
            "https%3A%2F%2Fa.com%2F%3Fx%3D1%26y%3D2"
        );
    }

    /// macOS `ps -axo pid=,ppid=,command=` right-aligns PID/PPID, so fields
    /// are separated by runs of spaces. Regression guard for a parser that
    /// used `splitn(3, char::is_whitespace)` and silently dropped every padded
    /// process, so orphaned Chromium was never reaped on macOS.
    #[test]
    fn parses_padded_macos_ps_output() {
        let line = "  4321    987 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/tmp/lb-profile --headless=new";
        let (pid, ppid, cmd) = parse_ps_line(line).expect("padded ps line must parse");
        assert_eq!(pid, 4321);
        assert_eq!(ppid, 987);
        assert!(
            cmd.contains("--user-data-dir=/tmp/lb-profile"),
            "command must retain the user-data-dir flag: {cmd}"
        );

        // Single-space lines keep working.
        assert_eq!(
            parse_ps_line("12345 67890 /usr/bin/foo"),
            Some((12345, 67890, "/usr/bin/foo".to_string()))
        );
        // Noise is rejected rather than mis-parsed.
        assert_eq!(parse_ps_line("   "), None);
        assert_eq!(parse_ps_line("not-a-pid 1 cmd"), None);
    }

    #[test]
    fn profile_match_requires_exact_argument() {
        // Exact match, alone and followed by other flags.
        assert!(holds_profile(
            "/x/chrome --user-data-dir=/tmp/p --headless=new",
            "/tmp/p"
        ));
        assert!(holds_profile("chrome --user-data-dir=/tmp/p", "/tmp/p"));
        // A longer profile path sharing our prefix must NOT match, otherwise a
        // user's own Chrome could be reaped as an "orphan".
        assert!(!holds_profile(
            "chrome --user-data-dir=/tmp/profile",
            "/tmp/p"
        ));
        assert!(!holds_profile(
            "chrome --user-data-dir=/tmp/p-old",
            "/tmp/p"
        ));
        // Paths containing spaces still match on the flag boundary.
        assert!(holds_profile(
            "chrome --user-data-dir=/tmp/my profile next",
            "/tmp/my profile"
        ));
        assert!(!holds_profile("chrome --no-profile", "/tmp/p"));
    }

    #[test]
    fn classifies_owner_and_browser_parents() {
        let not_us = 4_000_000u32; // above any realistic live PID
        assert_eq!(
            classify_profile_proc(std::process::id(), None),
            ProfileProcKind::LiveOwner
        );
        assert_eq!(
            classify_profile_proc(not_us, Some("/usr/local/bin/lightbrowse serve")),
            ProfileProcKind::LiveOwner
        );
        // macOS reports the binary as `Google Chrome` (capital C).
        assert_eq!(
            classify_profile_proc(
                not_us,
                Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
            ),
            ProfileProcKind::BrowserChild
        );
        assert_eq!(
            classify_profile_proc(not_us, Some("/usr/lib/chromium/chromium")),
            ProfileProcKind::BrowserChild
        );
        assert_eq!(
            classify_profile_proc(not_us, Some("/sbin/launchd")),
            ProfileProcKind::Orphan
        );
        assert_eq!(classify_profile_proc(not_us, None), ProfileProcKind::Orphan);
    }

    /// Trails must never carry a secret literal, and the marker must survive
    /// the trail→runbook round trip (this is exactly what `runbook/save`
    /// persists and `runbook/get` returns).
    #[test]
    fn secret_type_step_never_persists_literal_text() {
        let step = type_trail_step(
            "#pass",
            vec!["input[name=password]".into()],
            "s3cret-pw",
            true,
        );
        assert!(step.secret);
        assert_eq!(step.text, None);
        assert_eq!(step.secret_ref.as_deref(), Some("{{PASSWORD}}"));
        let json = serde_json::to_string(&step).unwrap();
        assert!(
            !json.contains("s3cret-pw"),
            "trail JSON leaked the secret: {json}"
        );

        let back: RunbookStep = serde_json::from_str(&json).unwrap();
        assert!(back.secret);
        assert_eq!(back.text, None);
        assert_eq!(secret_var_name(back.secret_ref.as_deref()), "PASSWORD");

        // Non-secret values are still recorded verbatim.
        let plain = type_trail_step("#user", vec![], "alice", false);
        assert!(!plain.secret);
        assert_eq!(plain.text.as_deref(), Some("alice"));
        assert!(plain.secret_ref.is_none());

        // Legacy runbook steps (written before `secret` existed) default to
        // non-secret and still parse.
        let legacy: RunbookStep =
            serde_json::from_str(r#"{"action":"type","selector":"input.user","text":"alice"}"#)
                .unwrap();
        assert!(!legacy.secret);
        assert_eq!(legacy.text.as_deref(), Some("alice"));
    }

    #[test]
    fn sums_process_tree_rss() {
        // `ps -eo pid=,ppid=,rss=` (KB): root 100 with two children + a grandchild.
        let rows = parse_ps_tree(
            "  100    1  1000\n  200  100  2000\n  300  100   500\n  400  200   300\n",
        );
        assert_eq!(rows.len(), 4);
        assert_eq!(sum_tree_rss(100, &rows), Some(1000 + 2000 + 500 + 300));
        assert_eq!(sum_tree_rss(200, &rows), Some(2000 + 300));
        // Missing root → unknown, not a misleading zero.
        assert_eq!(sum_tree_rss(999, &rows), None);
        assert_eq!(parse_ps_tree("garbage\n\n").len(), 0);
    }

    #[test]
    fn rejects_unsafe_download_filenames() {
        assert_eq!(
            safe_download_name("report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            safe_download_name("  name.csv  ").as_deref(),
            Some("name.csv")
        );
        for bad in [
            "../evil",
            "a/b",
            "a\\b",
            "/etc/passwd",
            "..",
            ".",
            "C:evil",
            "",
        ] {
            assert!(
                safe_download_name(bad).is_none(),
                "{bad:?} must be rejected as an unsafe download filename"
            );
        }
    }

    /// Tool results must never echo a secret back to the caller — the storage
    /// fix alone is insufficient because the response is what the LLM sees.
    #[test]
    fn secret_values_never_echoed_in_results() {
        let leaked = type_result(json!("s3cret-pw"), true);
        assert_eq!(leaked["value"], Value::Null);
        assert_eq!(leaked["secret"], true);
        assert!(!leaked.to_string().contains("s3cret-pw"));

        let plain = type_result(json!("alice"), false);
        assert_eq!(plain["value"], "alice");
        assert_eq!(plain["secret"], false);

        // fill_form field results use the same rule.
        assert!(is_secret_field("password"));
        assert!(is_secret_field("PASSWORD"));
        assert!(!is_secret_field("text"));
        assert_eq!(redact_value("password", "s3cret-pw"), Value::Null);
        assert_eq!(redact_value("text", "alice"), json!("alice"));
    }

    #[test]
    fn audit_url_strips_query_and_fragment() {
        assert_eq!(
            audit_url("https://x.test/login?token=sekrit#frag"),
            "https://x.test/login"
        );
        assert_eq!(audit_url("https://x.test/a"), "https://x.test/a");
    }

    #[test]
    fn audit_append_and_rotation() {
        let path = std::env::temp_dir().join(format!(
            "lb-audit-test-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&path);
        append_audit_line(&path, "{\"seq\":1}", 100).unwrap();
        append_audit_line(&path, "{\"seq\":2}", 100).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 2, "one JSONL line per event: {body}");
        // Over the cap: next append rotates the file to `<path>.1` first.
        std::fs::write(&path, "x".repeat(150)).unwrap();
        append_audit_line(&path, "{\"seq\":3}", 100).unwrap();
        let rotated = std::path::PathBuf::from(format!("{}.1", path.display()));
        assert!(rotated.exists(), "rotation must keep one generation");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            "{\"seq\":3}"
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);
    }

    #[test]
    fn audit_never_contains_typed_text() {
        // Sabotage guard for the audit design: record_step derives the audit
        // line from lengths + flags only, so a typed secret cannot appear
        // in the file even though the trail step for NON-secret types
        // carries text for replay. Build the exact line record_step would
        // write for a secret type and assert the literal is absent.
        let canary = "audit-canary-value-12345";
        let step = type_trail_step("#pw", vec![], canary, true);
        assert_eq!(step.text, None, "trail must withhold secret text");
        let line = json!({
            "action": step.action,
            "selector": step.selector,
            "text_len": canary.len(),
            "secret": step.secret,
        })
        .to_string();
        assert!(
            !line.contains(canary),
            "audit line leaked the planted literal: {line}"
        );
    }

    #[test]
    fn redact_secret_steps_blanks_only_secret_text() {
        let mut steps = json!([
            {"action":"type","secret":true,"text":"must-not-survive"},
            {"action":"type","secret":false,"text":"kept"},
            {"action":"wait_for","text":"sync-text-kept"},
        ]);
        redact_secret_steps(&mut steps);
        let arr = steps.as_array().unwrap();
        assert_eq!(
            arr[0]["text"],
            Value::Null,
            "secret literal must be blanked"
        );
        assert_eq!(arr[1]["text"], json!("kept"));
        assert_eq!(
            arr[2]["text"],
            json!("sync-text-kept"),
            "wait_for text is a condition, not typed input"
        );
    }

    #[test]
    fn js_truthiness_table() {
        assert!(!js_truthy(&Value::Null));
        assert!(!js_truthy(&json!(false)));
        assert!(!js_truthy(&json!(0)));
        assert!(!js_truthy(&json!("")));
        assert!(!js_truthy(&json!("undefined")));
        assert!(js_truthy(&json!(true)));
        assert!(js_truthy(&json!(1)));
        assert!(js_truthy(&json!("yes")));
    }

    #[tokio::test]
    async fn wait_for_requires_a_condition() {
        let backend = CdpBackend::new(Config::default());
        let err = backend
            .wait_for(&WaitCondition::default(), None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("requires one of"),
            "empty wait_for must be rejected before touching a tab: {err}"
        );
    }
}

/// Integration test: CDP must self-heal when the Chromium process is killed
/// mid-session (macOS report: "Trying to work with closed connection").
/// Requires a Chrome/Chromium binary + network; runs in CI via --include-ignored.
/// Uses unix-only `pkill`/`kill` — ignored on Windows.
#[tokio::test]
#[ignore = "requires Chrome + network"]
#[cfg_attr(windows, ignore = "uses pkill/kill (unix-only)")]
async fn recovers_after_chromium_killed() {
    let config = lightbrowse_core::config::Config {
        idle_timeout_secs: 300,
        ..Default::default()
    };
    let backend = std::sync::Arc::new(CdpBackend::new(config));
    let session = Session::new();

    // 1) First navigation works.
    let p1 = backend
        .navigate(&session, "https://example.com/")
        .await
        .expect("first navigate");
    assert!(!p1.html.is_empty());

    // 2) Kill the Chromium process tree (simulate silent death).
    let pid = backend
        .inner
        .lock()
        .await
        .as_ref()
        .expect("browser running")
        .child
        .as_ref()
        .expect("spawned browser")
        .id();
    // Kill ONLY this test's own browser main process. A broad
    // `pkill -f lightbrowse-chrome` could kill a concurrent LightBrowse
    // instance elsewhere on the machine, so we never use it.
    let _ = std::process::Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .status();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 3) Next navigation must recover: kill old state, spawn fresh Chromium.
    let p2 = backend
        .navigate(&session, "https://example.com/")
        .await
        .expect("navigate after kill");
    assert!(!p2.html.is_empty(), "recovered page must have content");
    assert!(
        backend.is_running().await,
        "fresh Chromium should be running"
    );
    assert!(backend.navigate_count() >= 2, "both navigations counted");

    backend.reset_browser().await;
}

/// Live proof that a tool result never echoes a secret: the password input
/// removes itself on input, so classification must happen BEFORE typing (a
/// post-input check would see nothing and persist the literal).
#[tokio::test]
#[ignore = "requires Chrome"]
#[cfg_attr(windows, ignore = "uses a file:// fixture (unix paths)")]
async fn secret_type_result_never_echoes_password() {
    const MARKER: &str = "P0-LEAK-MARKER-42";
    let dir = std::env::temp_dir().join(format!("lb-secret-type-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let page = dir.join("self-removing.html");
    std::fs::write(
        &page,
        "<html><body><input id=\"p\" type=\"password\" oninput=\"this.remove()\"></body></html>",
    )
    .unwrap();
    let url = format!("file://{}", page.display());

    let backend = CdpBackend::new(lightbrowse_core::config::Config::default());
    let session = Session::new();
    backend.navigate(&session, &url).await.expect("navigate");

    let res = backend
        .type_text("#p", MARKER, None)
        .await
        .expect("type_text");
    assert_eq!(
        res["value"],
        serde_json::Value::Null,
        "secret value must be redacted in the result"
    );
    assert_eq!(
        res["secret"], true,
        "password input must classify as secret"
    );
    assert!(!res.to_string().contains(MARKER), "result leaked: {res}");

    let trail = serde_json::to_string(&backend.trail()).unwrap();
    assert!(!trail.contains(MARKER), "trail leaked: {trail}");

    backend.reset_browser().await;
    let _ = std::fs::remove_file(&page);
}

/// Two-tab session contract: network capture is PER SESSION (one tab cannot
/// stop or read another's), while cookies are SHARED across tabs in one
/// browser process (documented in the README). Runs in CI via --include-ignored.
#[tokio::test]
#[ignore = "requires Chrome + network"]
#[cfg_attr(windows, ignore = "uses a file:// fixture (unix paths)")]
async fn two_tabs_isolate_capture_and_share_cookies() {
    // A generous budget keeps the RAM governor from evicting one of the two
    // tabs mid-test (it evicts LRU tabs once actual Chromium RAM > budget).
    let config = lightbrowse_core::config::Config {
        memory_budget_mb: 8192,
        max_tabs: 8,
        ..Default::default()
    };
    let backend = CdpBackend::new(config);
    let sa = Session::new();
    let sb = Session::new();

    backend
        .navigate(&sa, "https://example.com/?a")
        .await
        .expect("nav A");
    backend
        .navigate(&sb, "https://example.com/?b")
        .await
        .expect("nav B");
    assert_eq!(backend.tab_count().await, 2, "two tabs expected");

    // --- Per-session network capture ---
    let started = backend
        .network_capture(true, Some(sa.id.as_str()))
        .await
        .expect("start A");
    assert_eq!(started["capturing"], true);
    assert_eq!(started["session"].as_str(), Some(sa.id.as_str()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        backend.network_capturing(Some(sa.id.as_str())),
        "A should be capturing"
    );

    // Stopping B must NOT stop A (this was the process-global bug).
    let stopped_b = backend
        .network_capture(false, Some(sb.id.as_str()))
        .await
        .expect("stop B");
    assert_eq!(stopped_b["capturing"], false);
    assert!(
        backend.network_capturing(Some(sa.id.as_str())),
        "stop(B) must not stop A's capture"
    );
    assert!(!backend.network_capturing(Some(sb.id.as_str())));
    assert!(
        backend.network_log(Some(sb.id.as_str())).is_empty(),
        "B must not see A's capture buffer"
    );
    backend
        .network_capture(false, Some(sa.id.as_str()))
        .await
        .expect("stop A");

    // --- Cookies are shared (same browser context) ---
    backend
        .evaluate(
            "document.cookie = 'lbshared=1; path=/'",
            Some(sa.id.as_str()),
        )
        .await
        .expect("set cookie on A");
    let has_shared = |v: &Value| -> bool {
        v.as_array()
            .map(|a| {
                a.iter()
                    .any(|c| c.get("name").and_then(|n| n.as_str()) == Some("lbshared"))
            })
            .unwrap_or(false)
    };
    let ca = backend
        .cookies(Some(sa.id.as_str()))
        .await
        .expect("cookies A");
    let cb = backend
        .cookies(Some(sb.id.as_str()))
        .await
        .expect("cookies B");
    assert!(has_shared(&ca), "A should see the cookie it just set");
    assert!(
        has_shared(&cb),
        "tabs are expected to SHARE the browser cookie jar; if this fails, \
         per-session cookies exist and the README/contract must be updated"
    );

    backend.reset_browser().await;
}

/// A stopped/finished capture must not block a restart, and close_tab must
/// drop the session's capture entry (stale-lifecycle regression, round 10).
#[tokio::test]
#[ignore = "requires Chrome + network"]
#[cfg_attr(windows, ignore = "requires Chrome + network")]
async fn capture_restarts_after_stop_and_close() {
    let config = lightbrowse_core::config::Config {
        memory_budget_mb: 8192,
        max_tabs: 8,
        ..Default::default()
    };
    let backend = CdpBackend::new(config);
    let s = Session::new();
    backend.navigate(&s, "https://example.com/").await.unwrap();

    let started = backend
        .network_capture(true, Some(s.id.as_str()))
        .await
        .unwrap();
    assert_eq!(started["capturing"], true);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Stop retains the log for inspection but must allow a restart with a
    // fresh buffer.
    backend
        .network_capture(false, Some(s.id.as_str()))
        .await
        .unwrap();
    assert!(!backend.network_capturing(Some(s.id.as_str())));
    let again = backend
        .network_capture(true, Some(s.id.as_str()))
        .await
        .unwrap();
    assert_eq!(again["capturing"], true, "restart after stop must work");
    assert_eq!(again["events"], 0, "restart must not return stale events");
    backend
        .network_capture(false, Some(s.id.as_str()))
        .await
        .unwrap();

    // close_tab drops the capture entry → capturing false. A later start needs
    // a tab again (active_page never creates one implicitly), so re-navigate
    // the same session, then capture must restart cleanly.
    backend.close_tab(s.id.as_str()).await.unwrap();
    assert!(!backend.network_capturing(Some(s.id.as_str())));
    backend
        .navigate(&s, "https://example.com/again")
        .await
        .unwrap();
    let after_close = backend
        .network_capture(true, Some(s.id.as_str()))
        .await
        .unwrap();
    assert_eq!(
        after_close["capturing"], true,
        "restart after close_tab must work"
    );
    backend
        .network_capture(false, Some(s.id.as_str()))
        .await
        .unwrap();

    backend.reset_browser().await;
}

/// Live proof that a secret runbook step takes its value from a variable and
/// never from the stored step, and fails clearly when the variable is absent.
#[tokio::test]
#[ignore = "requires Chrome"]
#[cfg_attr(windows, ignore = "uses a file:// fixture (unix paths)")]
async fn secret_replay_uses_variable_and_never_leaks() {
    const MARKER: &str = "P0-REPLAY-MARKER-77";
    let dir = std::env::temp_dir().join(format!("lb-secret-replay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let page = dir.join("password.html");
    std::fs::write(
        &page,
        "<html><body><input id=\"p\" type=\"password\"></body></html>",
    )
    .unwrap();
    let url = format!("file://{}", page.display());

    let backend = CdpBackend::new(lightbrowse_core::config::Config::default());
    let steps: Vec<RunbookStep> = serde_json::from_value(json!([
        {"action": "type", "selector": "#p", "secret": true, "secret_ref": "{{PASSWORD}}"}
    ]))
    .unwrap();

    // Value supplied → replay succeeds and nothing leaks.
    let mut vars = std::collections::HashMap::new();
    vars.insert("PASSWORD".to_string(), MARKER.to_string());
    let out = run_runbook(&backend, &url, &steps, &vars)
        .await
        .expect("run");
    assert!(out.ok, "secret replay should succeed when PASSWORD is set");
    let js = serde_json::to_string(&out).unwrap();
    assert!(!js.contains(MARKER), "replay outcome leaked: {js}");

    // Value absent → must fail loudly, never type a stale literal.
    let out2 = run_runbook(&backend, &url, &steps, &std::collections::HashMap::new())
        .await
        .expect("run");
    assert!(!out2.ok, "secret replay without PASSWORD must fail");
    assert!(
        serde_json::to_string(&out2)
            .unwrap()
            .contains("secret value missing"),
        "failure must explain the missing variable"
    );

    backend.reset_browser().await;
    let _ = std::fs::remove_file(&page);
}
