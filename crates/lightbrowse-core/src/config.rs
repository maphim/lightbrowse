//! Runtime configuration — headless-first, RAM-budgeted.

use serde::{Deserialize, Serialize};

/// Browsing engine to use for a navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Try the featherweight fetch backend first; fall back to the CDP
    /// (Chromium) backend when a page looks JavaScript-rendered.
    #[default]
    Auto,
    /// Pure-Rust fetch only. ~5 MB RAM, no JS.
    Fetch,
    /// Drive a real headless Chromium via the DevTools Protocol.
    /// ~200 MB RAM per tab; spawned lazily, suspended when idle.
    Cdp,
}

impl Engine {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "fetch" => Some(Self::Fetch),
            "cdp" | "chrome" | "chromium" => Some(Self::Cdp),
            _ => None,
        }
    }
}

/// Global lightbrowse configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Render a GUI window. **Default: false** — lightbrowse is headless-first;
    /// the UI is an opt-in feature for humans who want to watch.
    pub ui: bool,
    /// Engine selection policy.
    pub engine: Engine,
    /// Hard memory budget in MB. Used to size the JS heap, cap concurrent
    /// tabs, and decide when to suspend engines.
    pub memory_budget_mb: usize,
    /// Seconds a tab can sit unused before its engine is suspended
    /// (network dropped, Chromium process killed).
    pub idle_timeout_secs: u64,
    /// Maximum concurrently active tabs.
    pub max_tabs: usize,
    /// Path to the Chrome/Chromium binary (auto-detected when `None`).
    pub chrome_path: Option<String>,
    /// Proxy for all traffic — `http://host:port`, `https://host:port`,
    /// `socks5://host:port` or `socks5h://host:port` (DNS via proxy).
    /// Applied to both the fetch backend (reqwest) and Chromium
    /// (`--proxy-server`) when set.
    pub proxy: Option<String>,
    /// Persistent Chrome profile directory. When set, cookies/localStorage
    /// (i.e. logins) survive restarts. When `None`, a fresh temp profile is
    /// used per Chromium instance (stateless).
    pub profile_dir: Option<std::path::PathBuf>,
    /// Name of the registered profile `profile_dir` was resolved from
    /// (`--profile-name`), when applicable. Used to bind runbooks to the
    /// profile they were recorded under.
    pub profile_name: Option<String>,
    /// Append-only operation-audit JSONL file (`--audit-log`). `None`
    /// disables auditing (the default — auditing is opt-in because the log
    /// records which pages/selectors an agent acted on).
    pub audit_log: Option<std::path::PathBuf>,
    /// Extra wait after the load event, for lazy-JS pages (milliseconds).
    pub js_wait_ms: u64,
    /// Attach to an EXISTING Chrome/Chromium DevTools endpoint instead of
    /// spawning a fresh headless instance — e.g. the user's real browser
    /// started with `--remote-debugging-port`, already logged in. Accepts
    /// `http://host:port` or `ws://.../devtools/browser/...`.
    pub cdp_url: Option<String>,
    /// CDP server binary to MANAGE when `cdp_url` is unreachable: spawned as
    /// `<bin> serve --host 127.0.0.1 --port <port>` (obscura also gets
    /// `--stealth`) and killed on idle like our own Chrome — unlike plain
    /// attach mode, where the external browser is never ours to close.
    /// Enables `--cdp-binary obscura --cdp-url http://127.0.0.1:9333` with
    /// zero manual server setup. Env: LIGHTBROWSE_CDP_BINARY.
    pub cdp_binary: Option<String>,
    /// Directory for browser downloads (programmatic `download` tool and
    /// `Browser.setDownloadBehavior`). Default: the system Downloads dir.
    pub download_dir: Option<std::path::PathBuf>,
    /// Path to a JS file injected into EVERY page before app scripts run
    /// (via `Page.addScriptToEvaluateOnNewDocument`) — for fetch/XHR hooks,
    /// globals, network spies. Env: LIGHTBROWSE_PRELOAD.
    pub preload_script: Option<std::path::PathBuf>,
    /// Fingerprint-masking injection (navigator.webdriver, UA, chrome,
    /// plugins, languages, hardwareConcurrency, deviceMemory). Default true;
    /// disable with `--no-stealth` when a site misbehaves.
    pub stealth: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui: false,
            engine: Engine::Auto,
            memory_budget_mb: 1024,
            idle_timeout_secs: 60,
            max_tabs: 4,
            chrome_path: None,
            proxy: None,
            profile_dir: None,
            profile_name: None,
            audit_log: None,
            js_wait_ms: 800,
            cdp_url: None,
            cdp_binary: None,
            download_dir: None,
            preload_script: None,
            stealth: true,
        }
    }
}

impl Config {
    /// Rough estimate: how many Chromium tabs fit in the budget?
    pub fn max_tabs_for_budget(&self) -> usize {
        // Headless Chromium ≈ 190-250 MB per tab in practice.
        (self.memory_budget_mb / 250).clamp(1, 8)
    }
}
