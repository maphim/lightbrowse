//! lightbrowse — a featherweight, AI-native browser in Rust.
//!
//! ```text
//! lightbrowse fetch    https://example.com
//! lightbrowse fetch    https://spa.example --engine cdp      # JS-rendered sites
//! lightbrowse extract  https://example.com --mode links
//! lightbrowse snapshot https://example.com
//! lightbrowse search   "rust async runtime"
//! lightbrowse ask      https://example.com "what is this page about"
//! lightbrowse memory-search "tokio async"
//! lightbrowse serve    --port 8787 --engine auto
//! lightbrowse mcp
//! ```

use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand};
use lightbrowse_cdp::CdpBackend;
use lightbrowse_core::backend::BrowserBackend;
use lightbrowse_core::config::{Config, Engine};
use lightbrowse_core::extract::{self, ExtractMode, ExtractOutput};
use lightbrowse_core::reduce::{
    prune_snapshot, reduce_text, ObservationKind, PruneStats, ReduceConfig, Reduction,
};
use lightbrowse_core::snapshot::{self, SnapshotOptions};
use lightbrowse_fetch::FetchBackend;
use lightbrowse_memory::{navigate_cached, MemoryStore};
use serde_json::{json, Value};

#[derive(Parser)]
#[command(
    name = "lightbrowse",
    version,
    about = "A featherweight, AI-native browser in Rust (headless-first)"
)]
struct Cli {
    /// Browsing-memory database path (default: ~/.cache/lightbrowse/memory.db).
    /// Read pages are cached + indexed here; `ask` and `memory-*` use it.
    #[arg(long, global = true)]
    memory: Option<std::path::PathBuf>,
    /// Cache TTL in seconds for repeated fetches (default 300).
    #[arg(long, global = true, default_value_t = 300)]
    cache_ttl: i64,
    /// Persistent Chrome profile directory. Set this to keep logins
    /// (cookies, localStorage) alive across runs — e.g. for Gmail or
    /// brokerage accounts. Default: temp profile (stateless).
    /// Mutually exclusive with --profile-name.
    #[arg(long, global = true, conflicts_with = "profile_name")]
    profile: Option<std::path::PathBuf>,
    /// Registered profile NAME (see `profile create`) — resolves to its
    /// directory under ~/.config/lightbrowse/profiles/<name>. Unknown
    /// names are a hard error (never a silent temp-profile fallback), so
    /// agents can be confined to a designated low-value profile.
    /// Also settable via LIGHTBROWSE_PROFILE_NAME.
    #[arg(long, global = true)]
    profile_name: Option<String>,
    /// Append-only operation-audit JSONL log (navigate/click/type/press/
    /// submit/click_at/evaluate/wait_for with ts+session+profile+target;
    /// typed text is recorded as length only, never the literal).
    /// Default: off. Also settable via LIGHTBROWSE_AUDIT_LOG.
    #[arg(long, global = true)]
    audit_log: Option<std::path::PathBuf>,
    /// Route all traffic through a proxy — http://host:port,
    /// https://host:port, socks5://host:port or socks5h://host:port
    /// (SOCKS5 with DNS via proxy, recommended for geo-bypass).
    /// Also settable via LIGHTBROWSE_PROXY.
    #[arg(long, global = true)]
    proxy: Option<String>,
    /// Max concurrent CDP tabs (per-session). Beyond this, the least
    /// recently used tab is evicted. Also settable via LIGHTBROWSE_MAX_TABS.
    #[arg(long, global = true)]
    max_tabs: Option<usize>,
    /// Attach to an EXISTING Chrome/Chromium DevTools endpoint instead of
    /// spawning a fresh headless instance — reuse the user's logged-in
    /// browser. Accepts http://host:port or ws://.../devtools/browser/...
    /// Also settable via LIGHTBROWSE_CDP_URL.
    #[arg(long, global = true)]
    cdp_url: Option<String>,
    /// CDP server binary to MANAGE when --cdp-url is unreachable: spawned as
    /// `<bin> serve --host 127.0.0.1 --port <port>` (obscura also gets
    /// --stealth) and killed on idle like our own Chrome. Lets
    /// `--cdp-binary obscura` work with zero manual server setup.
    /// Also settable via LIGHTBROWSE_CDP_BINARY.
    #[arg(long, global = true)]
    cdp_binary: Option<String>,
    /// Directory for browser downloads (programmatic `download` tool).
    /// Also settable via LIGHTBROWSE_DOWNLOAD_DIR. Default: ~/Downloads.
    #[arg(long, global = true)]
    download_dir: Option<std::path::PathBuf>,
    /// Path to a JS file injected into EVERY page before app scripts run
    /// (fetch/XHR hooks, network spies). Also settable via LIGHTBROWSE_PRELOAD.
    #[arg(long, global = true)]
    preload: Option<std::path::PathBuf>,
    /// Disable fingerprint-masking (navigator.webdriver, hardwareConcurrency,
    /// languages, chrome, …). On by default; disable if a site misbehaves.
    #[arg(long, global = true)]
    no_stealth: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum VaultCmd {
    /// Store (or update) credentials for a website.
    Set {
        name: String,
        url: String,
        username: String,
        /// Password. Omit and pipe it on stdin (recommended) — a command-line
        /// argument is visible to other processes (`ps`) and shell history.
        password: Option<String>,
        /// Read the password from stdin (recommended). Takes precedence over
        /// the positional password.
        #[arg(long)]
        password_stdin: bool,
    },
    /// List entry names + urls (never secrets).
    List,
    /// Print an entry. The password is REDACTED unless `--reveal` is passed.
    Get {
        name: String,
        /// Print the stored password. Off by default so secrets cannot leak
        /// into logs or CI transcripts.
        #[arg(long)]
        reveal: bool,
    },
    /// Delete an entry.
    Delete { name: String },
}

#[derive(Subcommand)]
enum ProfileCmd {
    /// Create a named profile (dir + registry entry). Idempotent.
    Create {
        /// Profile name: ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$
        name: String,
    },
    /// List registered profiles (name, path, last-used, exists).
    List,
    /// Metadata health for one profile — no browser is spawned and no
    /// login state is claimed (existence/size/cookies-file/lock only).
    Health { name: String },
}

#[derive(Subcommand)]
enum AuditCmd {
    /// Export the operation-audit JSONL log: parse-validate every line,
    /// apply filters, print JSON (default) or raw JSONL (`--format jsonl`).
    Export {
        /// Audit file to read. Default: --audit-log / $LIGHTBROWSE_AUDIT_LOG.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Output format: json | jsonl.
        #[arg(long, default_value = "json")]
        format: String,
        /// Keep only events for this session id.
        #[arg(long)]
        session: Option<String>,
        /// Keep only events with this action (e.g. click, navigate).
        #[arg(long)]
        action: Option<String>,
        /// Keep only events with ts_ms >= this value.
        #[arg(long)]
        since: Option<i64>,
        /// Maximum events to emit (after filtering, file order).
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch a URL and print a page summary (title, status, text preview).
    Fetch {
        url: String,
        /// Print the raw HTML body instead of the summary.
        #[arg(long)]
        raw: bool,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        /// Token budget for the text preview (0 disables reduction).
        #[arg(long, default_value_t = DEFAULT_PAGE_BUDGET)]
        max_tokens: usize,
    },
    /// Extract structured data from a page.
    Extract {
        url: String,
        /// text | links | forms | meta | headings
        #[arg(long, default_value = "text")]
        mode: String,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        /// Token budget for `--mode text` output (0 disables reduction).
        #[arg(long, default_value_t = DEFAULT_PAGE_BUDGET)]
        max_tokens: usize,
    },
    /// Produce an accessibility-style snapshot tree for agents.
    Snapshot {
        url: String,
        #[arg(long)]
        max_nodes: Option<usize>,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        /// Token budget for the tree (0 disables pruning).
        #[arg(long, default_value_t = DEFAULT_PAGE_BUDGET)]
        max_tokens: usize,
    },
    /// Human-like look: screenshot the ACTIVE tab with numbered SoM frames
    /// over interactive elements + a number→uid map. Vision LLMs pick numbers;
    /// non-vision LLMs can still act from the map JSON.
    VisualSnapshot {
        /// Optional URL — when given, navigates first (engine=cdp). When
        /// omitted, looks at the current active tab.
        url: Option<String>,
        #[arg(long, default_value_t = 40)]
        max_marks: usize,
        #[arg(long, default_value_t = 400)]
        max_nodes: usize,
        #[arg(long, default_value = "visual-snapshot.png")]
        output: String,
        /// Settle wait (ms) after navigate before looking — lets bot
        /// challenges / heavy JS finish. Default 3000.
        #[arg(long, default_value_t = 3000)]
        settle_ms: u64,
    },
    /// Click at raw viewport coordinates (CSS px) — pairs with visual-snapshot.
    ClickAt {
        x: f64,
        y: f64,
        #[arg(long)]
        session: Option<String>,
    },
    /// One-call login: navigate to URL, auto-detect username+password
    /// fields, fill both, submit. Auto-saves to the vault on detected success.
    Login {
        url: String,
        username: String,
        /// Password. Omit and pipe it on stdin (recommended) — a command-line
        /// argument is visible to other processes (`ps`) and shell history.
        password: Option<String>,
        /// Read the password from stdin (recommended). Takes precedence over
        /// the positional password.
        #[arg(long)]
        password_stdin: bool,
        /// Settle wait (ms) after navigate (bot challenges / heavy JS).
        #[arg(long, default_value_t = 3000)]
        settle_ms: u64,
        /// Disable auto-save to the encrypted vault.
        #[arg(long)]
        no_save: bool,
        /// Vault entry name (default: hostname).
        #[arg(long)]
        vault_name: Option<String>,
    },
    /// One-call form/survey fill: navigate, fill fields like a human
    /// (values by label/name + auto test data), optionally submit.
    FillForm {
        url: String,
        /// JSON map of field label/name -> value, e.g. '{"email":"a@b.com"}'
        #[arg(long)]
        values: Option<String>,
        /// Fill unmatched fields with generated test data (default true).
        #[arg(long)]
        no_auto: bool,
        /// Click the submit/register button after filling.
        #[arg(long)]
        submit: bool,
        /// Settle wait (ms) after navigate.
        #[arg(long, default_value_t = 3000)]
        settle_ms: u64,
    },
    /// LLM-less extractive summary of a page (top sentences, no API key).
    Summarize {
        url: String,
        #[arg(long, default_value_t = 5)]
        max_sentences: usize,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
    },
    /// Diff two pages (or the same URL twice) line-by-line — what changed?
    Diff {
        url_a: String,
        url_b: String,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        /// Context lines around each change (0 = only changes).
        #[arg(long, default_value_t = 2)]
        context: usize,
    },
    /// Web search via DuckDuckGo (no API key).
    Search {
        query: String,
        #[arg(long)]
        max_results: Option<usize>,
    },
    /// Start the HTTP/REST API.
    Serve {
        #[arg(long, default_value_t = 8787)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        #[arg(long)]
        idle_timeout: Option<u64>,
    },
    /// Manage the encrypted credential vault.
    Vault {
        #[command(subcommand)]
        cmd: VaultCmd,
    },
    /// Serve the MCP (Model Context Protocol) server over stdio.
    Mcp {
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
        /// Token budget for tool output (0 disables). Default 1000, or
        /// $LIGHTBROWSE_MAX_TOKENS when the flag is not given.
        #[arg(long)]
        max_tokens: Option<usize>,
        /// Send the full JSON Schema in tools/list instead of the compact
        /// index (also $LIGHTBROWSE_FULL_TOOLS=1).
        #[arg(long)]
        full_tools: bool,
    },
    /// Ask a question about a page — fetch (or reuse cache), then return the
    /// most relevant text blocks with scores (intent-aware reading).
    Ask {
        url: String,
        question: String,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
    },
    /// Search everything this browser has read (BM25 over page blocks).
    MemorySearch {
        query: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// List the most recently read pages.
    MemoryRecent {
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Browsing-memory stats.
    MemoryStats,
    /// Multi-page research: read several URLs about one topic and aggregate
    /// the most relevant blocks from each (pairs with the memory cache).
    Research {
        topic: String,
        /// One or more URLs to read.
        urls: Vec<String>,
        #[arg(long, default_value_t = 4)]
        per_page: usize,
        #[arg(long, default_value = "auto", value_parser = parse_engine)]
        engine: Engine,
    },
    /// Manage named browser profiles (create/list/health).
    Profile {
        #[command(subcommand)]
        cmd: ProfileCmd,
    },
    /// Read back the operation-audit log (`audit export`).
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
}

#[tokio::main]
async fn main() -> lightbrowse_core::Result<()> {
    init_tracing();
    let cli = Cli::parse();

    // Management commands are file-only: they must not resolve
    // --profile-name, touch last-used, or create the memory DB/backends.
    if let Cmd::Profile { cmd } = &cli.cmd {
        return run_profile_cmd(cmd);
    }
    if let Cmd::Audit { cmd } = &cli.cmd {
        return run_audit_cmd(&cli, cmd);
    }

    let mut config = Config::default();
    // Headless-first: UI stays off unless explicitly requested (no GUI yet).
    if std::env::var("LIGHTBROWSE_UI").is_ok() {
        config.ui = true;
    }
    if let Ok(v) = std::env::var("LIGHTBROWSE_MEMORY_MB") {
        config.memory_budget_mb = v.parse().unwrap_or(1024);
    }
    if let Ok(v) = std::env::var("LIGHTBROWSE_IDLE_TIMEOUT") {
        config.idle_timeout_secs = v.parse().unwrap_or(60);
    }
    if let Ok(v) = std::env::var("LIGHTBROWSE_JS_WAIT_MS") {
        config.js_wait_ms = v.parse().unwrap_or(800);
    }
    if let Ok(v) = std::env::var("LIGHTBROWSE_ENGINE") {
        if let Some(e) = Engine::parse(&v) {
            config.engine = e;
        }
    }
    // Profile resolution: a raw path (--profile / $LIGHTBROWSE_PROFILE) and
    // a registered name (--profile-name / $LIGHTBROWSE_PROFILE_NAME) are
    // mutually exclusive — both set (in any flag/env combination) is a hard
    // error, never an implicit priority. An unknown name is likewise a hard
    // error: silently falling back to a temp profile would lose logins.
    let profile_path = cli.profile.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_PROFILE")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
    });
    let profile_name = cli.profile_name.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_PROFILE_NAME")
            .ok()
            .filter(|s| !s.is_empty())
    });
    if profile_path.is_some() && profile_name.is_some() {
        return Err(lightbrowse_core::Error::Parse(
            "both a profile path (--profile / LIGHTBROWSE_PROFILE) and a profile name \
             (--profile-name / LIGHTBROWSE_PROFILE_NAME) were given — choose exactly one"
                .into(),
        ));
    }
    if let Some(name) = &profile_name {
        let registry = lightbrowse_core::profiles::ProfileRegistry::open_default()
            .map_err(lightbrowse_core::Error::Parse)?;
        let dir = registry
            .resolve(name)
            .map_err(lightbrowse_core::Error::Parse)?;
        registry
            .touch(name)
            .map_err(lightbrowse_core::Error::Parse)?;
        config.profile_dir = Some(dir);
        config.profile_name = Some(name.clone());
    } else {
        config.profile_dir = profile_path;
    }
    config.audit_log = cli.audit_log.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_AUDIT_LOG")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
    });
    // Attach to an external Chrome (--cdp-url / LIGHTBROWSE_CDP_URL) instead
    // of spawning our own headless instance.
    config.cdp_url = cli.cdp_url.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_CDP_URL")
            .ok()
            .filter(|s| !s.is_empty())
    });
    // Managed CDP server binary (obscura serve, ...) for when --cdp-url is
    // unreachable — spawned + idle-killed by us, unlike plain attach.
    config.cdp_binary = cli.cdp_binary.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_CDP_BINARY")
            .ok()
            .filter(|s| !s.is_empty())
    });
    // Download directory (programmatic `download` tool + setDownloadBehavior).
    config.download_dir = cli.download_dir.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_DOWNLOAD_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
    });
    // Per-page preload hook script.
    config.preload_script = cli.preload.clone().or_else(|| {
        std::env::var("LIGHTBROWSE_PRELOAD")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
    });
    if cli.no_stealth {
        config.stealth = false;
    }
    // Proxy: CLI flag wins over the environment; validate early so a typo
    // fails before any request is made.
    config.proxy = cli
        .proxy
        .clone()
        .or_else(|| std::env::var("LIGHTBROWSE_PROXY").ok());
    if let Some(p) = &config.proxy {
        lightbrowse_core::parse_proxy(p)?;
    }
    // Per-tab budget: explicit flag > env > default (derived from memory
    // budget, ~250 MB per headless tab).
    config.max_tabs = cli
        .max_tabs
        .or_else(|| {
            std::env::var("LIGHTBROWSE_MAX_TABS")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or_else(|| config.max_tabs_for_budget());
    // Per-command overrides must land in config BEFORE backends are built.
    if let Cmd::Serve {
        idle_timeout: Some(t),
        ..
    } = &cli.cmd
    {
        config.idle_timeout_secs = *t;
    }
    // Note: an explicit --idle-timeout or LIGHTBROWSE_IDLE_TIMEOUT is honored
    // as-is for serve/MCP too; the 60s default lives in Config::default().

    let fetch: Arc<dyn BrowserBackend> =
        Arc::new(FetchBackend::with_proxy(config.proxy.as_deref())?);
    let cdp = Arc::new(CdpBackend::new(config.clone()));
    cdp.spawn_idle_watcher();
    let cdp_trait: Arc<dyn BrowserBackend> = cdp.clone();

    let session = FetchBackend::new_session(Default::default());
    let memory = open_memory(cli.memory.as_deref());
    let ttl = cli.cache_ttl;

    match cli.cmd {
        Cmd::Fetch {
            url,
            raw,
            engine,
            max_tokens,
        } => {
            let (page, cached) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                engine,
                ttl,
            )
            .await?;
            if raw {
                print!("{}", page.html);
                return Ok(());
            }
            let t = extract::extract_text(&page.html);
            let cfg = ReduceConfig::with_max_tokens(max_tokens);
            let reduction = reduce_text(&t.text, ObservationKind::PageText, &cfg);
            let mut out = json!({
                "url": page.url,
                "title": t.title,
                "status": page.status,
                "engine": engine_name(engine),
                "cached": cached,
                "mime": page.mime,
                "body_bytes": page.body_len(),
                "truncated": page.truncated,
                "word_count": t.word_count,
                "reading_time_secs": t.reading_time_secs,
                "text_preview": reduction.text,
            });
            attach_reduction(&mut out, &reduction, false);
            print_json(&out);
        }
        Cmd::Extract {
            url,
            mode,
            engine,
            max_tokens,
        } => {
            let (page, _) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                engine,
                ttl,
            )
            .await?;
            let mode = parse_mode(&mode)?;
            let mut data = extract::extract(&page.html, &page.url, mode);
            let mut blocks_omitted = false;
            let reduction = if let ExtractOutput::Text(text) = &mut data {
                let cfg = ReduceConfig::with_max_tokens(max_tokens);
                let reduction = reduce_text(&text.text, ObservationKind::PageText, &cfg);
                if reduction.truncated {
                    // Keep only the blocks whose text survived the projection.
                    let kept = reduction.text.clone();
                    text.blocks.retain(|block| kept.contains(block.text.trim()));
                    // `data` carries the same text twice (blocks + text). If the
                    // block array alone exceeds the budget, drop it rather than
                    // blow the budget with a duplicate — `--max-tokens 0` still
                    // returns everything.
                    let block_tokens = lightbrowse_core::reduce::estimate_tokens(
                        &serde_json::to_string(&text.blocks).unwrap_or_default(),
                    );
                    if block_tokens > cfg.max_tokens {
                        text.blocks.clear();
                        blocks_omitted = true;
                    }
                    text.text = kept;
                }
                Some(reduction)
            } else {
                None
            };
            let mut out = json!({
                "url": page.url,
                "engine": engine_name(engine),
                "mode": mode_str(mode),
                "data": data
            });
            if let Some(reduction) = &reduction {
                attach_reduction(&mut out, reduction, blocks_omitted);
            }
            print_json(&out);
        }
        Cmd::Snapshot {
            url,
            max_nodes,
            engine,
            max_tokens,
        } => {
            let (page, _) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                engine,
                ttl,
            )
            .await?;
            let opts = SnapshotOptions {
                max_nodes: max_nodes.unwrap_or(400).clamp(10, 2000),
                ..SnapshotOptions::default()
            };
            let tree = snapshot::snapshot(&page.html, &page.url, &opts);
            print_snapshot(tree, max_tokens);
        }
        Cmd::VisualSnapshot {
            url,
            max_marks,
            max_nodes,
            output,
            settle_ms,
        } => {
            if let Some(u) = url {
                // Live tab needed — bypass the memory cache so the CDP
                // backend actually registers the tab.
                lightbrowse_core::service::navigate(
                    &*fetch,
                    Some(&*cdp_trait),
                    &session,
                    &u,
                    Engine::Cdp,
                )
                .await?;
                if settle_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(settle_ms)).await;
                }
            }
            let (html, title, url) = cdp.current_dom(None).await?;
            let opts = SnapshotOptions {
                max_nodes: max_nodes.clamp(10, 2000),
                max_depth: 12,
                ..SnapshotOptions::default()
            };
            let mut tree = snapshot::snapshot(&html, &url, &opts);
            let sels = snapshot::collect_selectors(&tree);
            let rects = cdp.element_rects(&sels, None).await?;
            snapshot::attach_rects(&mut tree, &rects);

            let shot = std::env::temp_dir().join(format!("lb-shot-{}.png", std::process::id()));
            let shot_path = cdp.screenshot(&shot, false, None).await?;
            let png = std::fs::read(&shot_path)?;
            let marks = lightbrowse_core::vision::select_marks(&tree, max_marks.clamp(1, 200));
            let som_marks: Vec<lightbrowse_core::vision::Mark> = marks
                .iter()
                .map(|(label, _, _, b)| lightbrowse_core::vision::Mark {
                    label: *label,
                    bbox: *b,
                })
                .collect();
            let overlaid = lightbrowse_core::vision::overlay(&png, &som_marks)?;
            std::fs::write(&output, &overlaid)?;

            let mut map = serde_json::Map::new();
            for (label, uid, text, bbox) in &marks {
                map.insert(
                    label.to_string(),
                    json!({
                        "uid": uid,
                        "text": text,
                        "bbox": [bbox.x, bbox.y, bbox.w, bbox.h]
                    }),
                );
            }
            print_json(&json!({
                "url": url,
                "title": title,
                "count": marks.len(),
                "overlay": output,
                "map": map,
                "note": "Open the overlay image, pick the number that matches your goal, then: lightbrowse click-at <x> <y>"
            }));
        }
        Cmd::ClickAt { x, y, session } => {
            let res = cdp.click_at(x, y, session.as_deref()).await?;
            print_json(&res);
        }
        Cmd::Login {
            url,
            username,
            password,
            password_stdin,
            settle_ms,
            no_save,
            vault_name,
        } => {
            let password = resolve_password(password, password_stdin, "password")?;
            lightbrowse_core::service::navigate(
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                Engine::Cdp,
            )
            .await?;
            if settle_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(settle_ms)).await;
            }
            let res = cdp.fill_login(&username, &password, None).await?;
            if res.get("ok").and_then(|v| v.as_bool()) == Some(true) && !no_save {
                tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
                let probe = cdp.login_success_probe(None).await?;
                if probe
                    .get("detected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    let cur_url = probe.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    let name = vault_name.clone().unwrap_or_else(|| {
                        url::Url::parse(cur_url)
                            .ok()
                            .and_then(|u| u.host_str().map(|h| h.to_string()))
                            .unwrap_or_else(|| "saved-login".into())
                    });
                    let vault = lightbrowse_core::vault::Vault::open(Default::default())
                        .map_err(lightbrowse_core::Error::Parse)?;
                    vault
                        .set(
                            &name,
                            lightbrowse_core::vault::VaultEntry {
                                url: cur_url.to_string(),
                                username: username.clone(),
                                password: password.clone(),
                                extra: json!({"source": "login-auto-save"}),
                                updated_at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0),
                            },
                        )
                        .map_err(lightbrowse_core::Error::Parse)?;
                    // Auto-save a replayable runbook of the login steps.
                    let mut runbook_saved = serde_json::Value::Null;
                    let trail = cdp.trail();
                    if !trail.is_empty() {
                        let steps_json = serde_json::to_string(&trail).map_err(|e| {
                            lightbrowse_core::Error::Parse(format!("runbook serialize: {e}"))
                        })?;
                        let rb_name = format!("login-{name}");
                        if memory
                            .save_runbook(
                                &rb_name,
                                cur_url,
                                &steps_json,
                                config.profile_name.as_deref(),
                            )
                            .is_ok()
                        {
                            runbook_saved = json!(rb_name);
                        }
                    }
                    print_json(&json!({
                        "login": res,
                        "probe": probe,
                        "vault_saved": name,
                        "runbook_saved": runbook_saved,
                    }));
                    return Ok(());
                }
            }
            print_json(&json!({ "login": res }));
        }
        Cmd::FillForm {
            url,
            values,
            no_auto,
            submit,
            settle_ms,
        } => {
            lightbrowse_core::service::navigate(
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                Engine::Cdp,
            )
            .await?;
            if settle_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(settle_ms)).await;
            }
            let values: serde_json::Map<String, Value> = match &values {
                Some(raw) => serde_json::from_str(raw).map_err(|e| {
                    lightbrowse_core::Error::Unsupported(format!("values JSON: {e}"))
                })?,
                None => serde_json::Map::new(),
            };
            let res = cdp.fill_form(&values, !no_auto, submit, None).await?;
            print_json(&res);
        }
        Cmd::Summarize {
            url,
            max_sentences,
            engine,
        } => {
            let (page, _) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                engine,
                ttl,
            )
            .await?;
            let s = lightbrowse_core::summarize::summarize(&page.html, max_sentences.clamp(1, 20));
            print_json(&json!({
                "url": page.url,
                "title": s.title,
                "total_sentences": s.total_sentences,
                "summary": s.sentences,
            }));
        }
        Cmd::Diff {
            url_a,
            url_b,
            engine,
            context,
        } => {
            let (pa, _) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url_a,
                engine,
                ttl,
            )
            .await?;
            let (pb, _) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url_b,
                engine,
                ttl,
            )
            .await?;
            let ta = extract::extract_text(&pa.html).text;
            let tb = extract::extract_text(&pb.html).text;
            let full = lightbrowse_core::diff::diff_texts(&ta, &tb);
            let compacted = lightbrowse_core::diff::compact(full.clone(), context);
            let (same, added, removed) = lightbrowse_core::diff::diff_stats(&full);
            let lines: Vec<Value> = compacted
                .iter()
                .map(|l| {
                    json!({
                        "kind": match l.kind {
                            lightbrowse_core::diff::DiffKind::Same => "same",
                            lightbrowse_core::diff::DiffKind::Added => "added",
                            lightbrowse_core::diff::DiffKind::Removed => "removed",
                        },
                        "text": l.text,
                    })
                })
                .collect();
            print_json(&json!({
                "url_a": pa.url,
                "url_b": pb.url,
                "stats": { "same": same, "added": added, "removed": removed },
                "lines": lines,
            }));
        }
        Cmd::Search { query, max_results } => {
            let ddg = format!(
                "https://html.duckduckgo.com/html/?q={}",
                urlencoding(&query)
            );
            let page = fetch.navigate(&session, &ddg).await?;
            let mut results = extract::extract_search_results(&page.html);
            results.truncate(max_results.unwrap_or(8).clamp(1, 20));
            print_json(&json!({ "query": query, "results": results }));
        }
        Cmd::Ask {
            url,
            question,
            engine,
        } => {
            let (page, cached) = nav_cached(
                &memory,
                &*fetch,
                Some(&*cdp_trait),
                &session,
                &url,
                engine,
                ttl,
            )
            .await?;
            memory.store_page(&page).ok();
            let mut hits: Vec<serde_json::Value> = memory
                .search(&question, 6, None)
                .unwrap_or_default()
                .into_iter()
                .map(|h| {
                    let mut v = serde_json::to_value(h).unwrap_or(serde_json::Value::Null);
                    if let Some(obj) = v.as_object_mut() {
                        if let Some(text) = obj.get("text").and_then(|t| t.as_str()) {
                            let clipped: String = text.chars().take(300).collect();
                            obj.insert("text".into(), serde_json::Value::String(clipped));
                        }
                    }
                    v
                })
                .collect();
            let _ = &mut hits;
            let meta = extract::extract_meta(&page.html);
            print_json(&json!({
                "url": page.url,
                "title": meta.title,
                "cached": cached,
                "question": question,
                "hits": hits,
            }));
        }
        Cmd::MemorySearch { query, limit } => {
            let hits = memory.search(&query, limit, None)?;
            print_json(&json!({ "query": query, "hits": hits }));
        }
        Cmd::MemoryRecent { limit } => {
            let pages = memory.recent(limit)?;
            print_json(&json!({ "pages": pages }));
        }
        Cmd::MemoryStats => {
            print_json(&json!({
                "pages": memory.page_count().unwrap_or(0),
                "memory_db": memory_db_path(cli.memory.as_deref()).display().to_string(),
            }));
        }
        Cmd::Research {
            topic,
            urls,
            per_page,
            engine,
        } => {
            let mut results = Vec::new();
            for url in &urls {
                let (page, _) = nav_cached(
                    &memory,
                    &*fetch,
                    Some(&*cdp_trait),
                    &session,
                    url,
                    engine,
                    ttl,
                )
                .await?;
                memory.store_page(&page).ok();
                let hits = memory
                    .search(&topic, per_page, Some(&page.url))
                    .unwrap_or_default();
                let title = extract::extract_meta(&page.html).title;
                results.push(json!({
                    "url": page.url,
                    "title": title,
                    "hits": hits,
                }));
            }
            print_json(&json!({ "topic": topic, "pages": results.len(), "results": results }));
        }
        // Handled before backend construction (file-only commands).
        Cmd::Profile { .. } | Cmd::Audit { .. } => {
            unreachable!("profile/audit commands return early in main()")
        }
        Cmd::Serve {
            port,
            host,
            engine,
            idle_timeout: _,
        } => {
            let session = Arc::new(Mutex::new(FetchBackend::new_session(Default::default())));
            let state = lightbrowse_http::AppState {
                backend: fetch,
                cdp: Some(cdp),
                session,
                sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
                engine,
                config: Arc::new(config),
                memory: Arc::new(memory),
                vault: lightbrowse_core::vault::Vault::open(Default::default())
                    .ok()
                    .map(Arc::new),
            };
            lightbrowse_http::serve(&format!("{host}:{port}"), state).await?;
        }
        Cmd::Vault { cmd } => {
            use lightbrowse_core::vault::{Vault as VaultStore, VaultEntry};
            let vault =
                VaultStore::open(Default::default()).map_err(lightbrowse_core::Error::Parse)?;
            match cmd {
                VaultCmd::Set {
                    name,
                    url,
                    username,
                    password,
                    password_stdin,
                } => {
                    let password = resolve_password(password, password_stdin, "password")?;
                    vault
                        .set(
                            &name,
                            VaultEntry {
                                url,
                                username,
                                password,
                                extra: Default::default(),
                                updated_at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0),
                            },
                        )
                        .map_err(lightbrowse_core::Error::Parse)?;
                    print_json(&json!({"ok": true, "name": name}));
                }
                VaultCmd::List => {
                    let items: Vec<Value> = vault
                        .list()
                        .into_iter()
                        .map(|(n, url, updated)| json!({"name": n, "url": url, "updated_at": updated}))
                        .collect();
                    print_json(&json!({"count": items.len(), "entries": items}));
                }
                VaultCmd::Get { name, reveal } => {
                    let e = vault.get(&name).ok_or_else(|| {
                        lightbrowse_core::Error::Parse(format!("vault entry '{name}' not found"))
                    })?;
                    print_json(&json!({
                        "name": name,
                        "url": e.url,
                        "username": e.username,
                        "password": if reveal { json!(e.password) } else { Value::Null },
                        "password_redacted": !reveal,
                    }));
                }
                VaultCmd::Delete { name } => {
                    if !vault
                        .delete(&name)
                        .map_err(lightbrowse_core::Error::Parse)?
                    {
                        return Err(lightbrowse_core::Error::NotInitialized(format!(
                            "vault entry '{name}' not found"
                        )));
                    }
                    print_json(&json!({"ok": true, "name": name}));
                }
            }
        }
        Cmd::Mcp {
            engine,
            max_tokens,
            full_tools,
        } => {
            let session = Arc::new(Mutex::new(FetchBackend::new_session(Default::default())));
            // Encrypted credential vault (auto-creates key + vault file).
            let vault = match lightbrowse_core::vault::Vault::open(Default::default()) {
                Ok(v) => {
                    tracing::info!("vault: unlocked ({} entries)", v.list().len());
                    Some(Arc::new(v))
                }
                Err(e) => {
                    tracing::warn!("vault: unavailable — {e}");
                    None
                }
            };
            // Per-response token budget: --max-tokens wins over the env var.
            let max_tokens = max_tokens
                .or_else(|| {
                    std::env::var("LIGHTBROWSE_MAX_TOKENS")
                        .ok()
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(lightbrowse_mcp::DEFAULT_MAX_TOKENS);
            // Raw-artifact store (same SQLite file as browsing memory). Without
            // it the server never reduces output — a bounded response must stay
            // expandable via artifact/read.
            let artifacts = match lightbrowse_memory::ArtifactStore::open(
                &memory_db_path(cli.memory.as_deref()),
                lightbrowse_memory::ArtifactConfig::default(),
            ) {
                Ok(store) => {
                    if let Ok((count, bytes)) = store.stats() {
                        tracing::info!(
                            "artifacts: {count} stored ({bytes} bytes), ttl {}s",
                            store.config().ttl_secs
                        );
                    }
                    Some(Arc::new(store))
                }
                Err(e) => {
                    tracing::warn!("artifacts: unavailable — {e}");
                    None
                }
            };
            let full_tools = full_tools
                || matches!(
                    std::env::var("LIGHTBROWSE_FULL_TOOLS").as_deref(),
                    Ok("1") | Ok("true")
                );
            tracing::info!(
                "tool output budget: {max_tokens} tokens (0 = unlimited); tools/list schemas: {}",
                if full_tools { "full" } else { "compact" }
            );
            let mut server = lightbrowse_mcp::McpServer::new(
                fetch,
                Some(cdp_trait),
                session,
                engine,
                Some(Arc::new(memory)),
                vault,
            )
            .with_budget(max_tokens)
            .with_lazy_tools(!full_tools);
            if let Some(artifacts) = artifacts {
                server = server.with_artifacts(artifacts);
            }
            server.run().await?;
        }
    }
    Ok(())
}

/// `profile create|list|health` — registry-only, no browser involved.
fn run_profile_cmd(cmd: &ProfileCmd) -> lightbrowse_core::Result<()> {
    use lightbrowse_core::profiles::ProfileRegistry;
    let registry = ProfileRegistry::open_default().map_err(lightbrowse_core::Error::Parse)?;
    match cmd {
        ProfileCmd::Create { name } => {
            let (meta, existed) = registry
                .create(name)
                .map_err(lightbrowse_core::Error::Parse)?;
            print_json(&json!({
                "name": meta.name,
                "path": meta.path.display().to_string(),
                "created_at": meta.created_at,
                "last_used_at": meta.last_used_at,
                "existed": existed,
            }));
        }
        ProfileCmd::List => {
            let profiles: Vec<Value> = registry
                .list()
                .map_err(lightbrowse_core::Error::Parse)?
                .into_iter()
                .map(|m| {
                    json!({
                        "name": m.name,
                        "path": m.path.display().to_string(),
                        "created_at": m.created_at,
                        "last_used_at": m.last_used_at,
                        "exists": m.exists,
                    })
                })
                .collect();
            print_json(&json!({"count": profiles.len(), "profiles": profiles}));
        }
        ProfileCmd::Health { name } => {
            let h = registry
                .health(name)
                .map_err(lightbrowse_core::Error::Parse)?;
            print_json(&json!({
                "name": h.name,
                "path": h.path.display().to_string(),
                "exists": h.exists,
                "created_at": h.created_at,
                "last_used_at": h.last_used_at,
                "size_bytes": h.size_bytes,
                "has_cookies": h.has_cookies,
                "singleton_lock": h.singleton_lock,
                "note": "metadata only — does not prove any login is alive",
            }));
        }
    }
    Ok(())
}

/// `audit export` — read the append-only JSONL log, validate every line,
/// filter, and emit JSON or JSONL. Corrupt lines are counted and skipped,
/// never silently dropped from the count.
fn run_audit_cmd(cli: &Cli, cmd: &AuditCmd) -> lightbrowse_core::Result<()> {
    match cmd {
        AuditCmd::Export {
            file,
            format,
            session,
            action,
            since,
            limit,
        } => {
            let path: std::path::PathBuf =
                match file.clone().or_else(|| cli.audit_log.clone()).or_else(|| {
                    std::env::var("LIGHTBROWSE_AUDIT_LOG")
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(std::path::PathBuf::from)
                }) {
                    Some(p) => p,
                    None => {
                        return Err(lightbrowse_core::Error::Parse(
                            "no audit file: pass `audit export --file <path>` or enable \
                         logging with --audit-log / LIGHTBROWSE_AUDIT_LOG on the \
                         serve/mcp process that performed the actions"
                                .into(),
                        ));
                    }
                };
            if format != "json" && format != "jsonl" {
                return Err(lightbrowse_core::Error::Parse(format!(
                    "audit export: unknown --format '{format}' (expected json|jsonl)"
                )));
            }
            let text = std::fs::read_to_string(&path).map_err(|e| {
                lightbrowse_core::Error::Parse(format!("reading audit log {}: {e}", path.display()))
            })?;
            let mut entries: Vec<Value> = Vec::new();
            let mut raw_lines: Vec<String> = Vec::new();
            let mut skipped: usize = 0;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let v: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => {
                        skipped += 1;
                        continue;
                    }
                };
                if let Some(want_session) = session {
                    if v.get("session").and_then(|s| s.as_str()) != Some(want_session.as_str()) {
                        continue;
                    }
                }
                if let Some(want_action) = action {
                    if v.get("action").and_then(|s| s.as_str()) != Some(want_action.as_str()) {
                        continue;
                    }
                }
                if let Some(since_ms) = since {
                    let ts = v.get("ts_ms").and_then(|t| t.as_i64()).unwrap_or(0);
                    if ts < *since_ms {
                        continue;
                    }
                }
                if let Some(max) = limit {
                    if entries.len() >= *max {
                        break;
                    }
                }
                entries.push(v);
                raw_lines.push(line.to_string());
            }
            if format == "jsonl" {
                for l in &raw_lines {
                    println!("{l}");
                }
            } else {
                print_json(&json!({
                    "file": path.display().to_string(),
                    "count": entries.len(),
                    "skipped_lines": skipped,
                    "entries": entries,
                }));
            }
        }
    }
    Ok(())
}

/// Open the browsing-memory store (file-backed by default).
fn open_memory(path: Option<&std::path::Path>) -> MemoryStore {
    let p = memory_db_path(path);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    MemoryStore::open(Some(p.to_str().unwrap_or(":memory:")))
        .unwrap_or_else(|_| MemoryStore::open(None).expect("in-memory store"))
}

fn memory_db_path(path: Option<&std::path::Path>) -> std::path::PathBuf {
    match path {
        Some(p) => p.to_path_buf(),
        None => {
            let base = std::env::var("XDG_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| {
                    std::env::var("HOME")
                        .map(|h| std::path::PathBuf::from(h).join(".cache"))
                        .unwrap_or_else(|_| std::env::temp_dir())
                });
            base.join("lightbrowse").join("memory.db")
        }
    }
}

/// navigate with memory cache; store failures degrade to direct fetch.
async fn nav_cached(
    memory: &MemoryStore,
    fetch: &dyn BrowserBackend,
    cdp: Option<&dyn BrowserBackend>,
    session: &lightbrowse_core::session::Session,
    url: &str,
    engine: Engine,
    ttl: i64,
) -> lightbrowse_core::Result<(lightbrowse_core::Page, bool)> {
    match navigate_cached(memory, fetch, cdp, session, url, engine, ttl).await {
        Ok(v) => Ok(v),
        Err(e) => {
            tracing::warn!("memory store degraded, direct fetch: {e}");
            let page =
                lightbrowse_core::service::navigate(fetch, cdp, session, url, engine).await?;
            Ok((page, false))
        }
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,reqwest=warn,hyper=warn"));
    // Logs go to stderr — stdout is reserved for data (MCP JSON-RPC, raw HTML).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn parse_engine(s: &str) -> Result<Engine, String> {
    Engine::parse(s).ok_or_else(|| format!("invalid engine '{s}' (expected auto|fetch|cdp)"))
}

fn engine_name(e: Engine) -> &'static str {
    match e {
        Engine::Auto => "auto",
        Engine::Fetch => "fetch",
        Engine::Cdp => "cdp",
    }
}

fn parse_mode(m: &str) -> lightbrowse_core::Result<ExtractMode> {
    match m {
        "text" => Ok(ExtractMode::Text),
        "links" => Ok(ExtractMode::Links),
        "forms" => Ok(ExtractMode::Forms),
        "meta" => Ok(ExtractMode::Meta),
        "headings" => Ok(ExtractMode::Headings),
        _ => Err(lightbrowse_core::Error::Unsupported(format!(
            "unknown mode '{m}' (expected text|links|forms|meta|headings)"
        ))),
    }
}

fn mode_str(m: ExtractMode) -> &'static str {
    match m {
        ExtractMode::Text => "text",
        ExtractMode::Links => "links",
        ExtractMode::Forms => "forms",
        ExtractMode::Meta => "meta",
        ExtractMode::Headings => "headings",
    }
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap());
}

/// Default per-response token budget for page-level CLI output. Kept close to
/// the historical 4000-character preview (~1000 tokens) so existing consumers
/// see no growth, while heavy `extract`/`snapshot` output is bounded.
const DEFAULT_PAGE_BUDGET: usize = 1000;

/// Attach reduction metadata when a projection actually dropped content, so a
/// caller can tell a bounded answer from a complete one.
fn attach_reduction(out: &mut Value, reduction: &Reduction, blocks_omitted: bool) {
    if !reduction.truncated {
        return;
    }
    if let Some(map) = out.as_object_mut() {
        let mut metadata = reduction_json(reduction);
        if blocks_omitted {
            if let Some(obj) = metadata.as_object_mut() {
                obj.insert("blocks_omitted".to_string(), json!(true));
            }
        }
        map.insert("reduction".to_string(), metadata);
    }
}

fn reduction_json(reduction: &Reduction) -> Value {
    json!({
        "strategy": reduction.strategy,
        "original_tokens": reduction.original_tokens,
        "reduced_tokens": reduction.reduced_tokens,
        "saved_tokens": reduction.saved_tokens(),
        "truncated": reduction.truncated,
        "id": reduction.id,
        "marker": reduction.marker(),
    })
}

fn prune_stats_json(stats: &PruneStats) -> Value {
    json!({
        "strategy": stats.strategy,
        "original_nodes": stats.original_nodes,
        "kept_nodes": stats.kept_nodes,
        "removed_nodes": stats.removed_nodes,
        "original_tokens": stats.original_tokens,
        "reduced_tokens": stats.reduced_tokens,
        "saved_tokens": stats.original_tokens.saturating_sub(stats.reduced_tokens),
        "truncated": stats.truncated,
    })
}

/// Print a snapshot tree, pruning it to the token budget first. The tree keeps
/// its structure and `uid`/`selector` values; only low-signal nodes are dropped
/// (never the ancestors of a kept node).
fn print_snapshot(mut tree: snapshot::SnapshotTree, max_tokens: usize) {
    let cfg = ReduceConfig::with_max_tokens(max_tokens);
    // Measure exactly what the caller receives (`print_json` prints pretty
    // JSON): per-node estimates add up to more than the serialized payload, and
    // the reported savings must match the bytes on the wire.
    let before = lightbrowse_core::reduce::estimate_tokens(
        &serde_json::to_string_pretty(&tree).unwrap_or_default(),
    );
    let stats = prune_snapshot(&mut tree, &cfg);
    let mut out = serde_json::to_value(&tree).unwrap();
    if stats.truncated {
        let mut metadata = prune_stats_json(&stats);
        let after = lightbrowse_core::reduce::estimate_tokens(
            &serde_json::to_string_pretty(&tree).unwrap_or_default(),
        );
        if let Some(map) = metadata.as_object_mut() {
            map.insert("original_tokens".to_string(), json!(before));
            map.insert("reduced_tokens".to_string(), json!(after));
            map.insert(
                "saved_tokens".to_string(),
                json!(before.saturating_sub(after)),
            );
        }
        if let Some(map) = out.as_object_mut() {
            map.insert("reduction".to_string(), metadata);
        }
    }
    print_json(&out);
}

/// Resolve a password that may arrive on argv (visible in `ps` / shell history)
/// or on stdin. Stdin is preferred; argv keeps old scripts working but emits a
/// warning so callers migrate.
fn resolve_password(
    arg: Option<String>,
    from_stdin: bool,
    label: &str,
) -> lightbrowse_core::Result<String> {
    if from_stdin {
        return read_secret_stdin(label);
    }
    match arg {
        Some(p) => {
            eprintln!(
                "warning: {label} passed as a command-line argument is visible to \
                 other processes (ps) and shell history — prefer --password-stdin"
            );
            Ok(p)
        }
        None => read_secret_stdin(label),
    }
}

/// Read a secret from stdin (first line, trailing CR/LF stripped). Prompts on
/// stderr when stdin is a terminal. Note: the terminal still echoes the input —
/// use a pipe (`printf '%s' "$PASS" | lightbrowse ... --password-stdin`) when
/// scrolling/shoulder-surfing matters.
fn read_secret_stdin(label: &str) -> lightbrowse_core::Result<String> {
    use std::io::{IsTerminal, Write};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("{label}: ");
        let _ = std::io::stderr().flush();
    }
    read_secret_line(stdin.lock(), label)
}

/// Read the first line from `reader`, stripping a trailing CR/LF. Separated
/// from the terminal plumbing so it can be unit-tested with a byte slice.
fn read_secret_line<R: std::io::BufRead>(
    mut reader: R,
    label: &str,
) -> lightbrowse_core::Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let value = line.trim_end_matches(['\n', '\r']).to_string();
    if value.is_empty() {
        return Err(lightbrowse_core::Error::Parse(format!(
            "no {label} provided — pipe it on stdin, e.g. \
             `printf '%s\\n' \"$PASS\" | lightbrowse ... --password-stdin`"
        )));
    }
    Ok(value)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_password_strips_trailing_newline() {
        assert_eq!(
            read_secret_line(b"hunter2\n".as_slice(), "password").unwrap(),
            "hunter2"
        );
    }

    #[test]
    fn stdin_password_strips_crlf_and_keeps_inner_spaces() {
        assert_eq!(
            read_secret_line(b"pa ss word\r\nrest\n".as_slice(), "password").unwrap(),
            "pa ss word"
        );
    }

    #[test]
    fn stdin_password_rejects_empty() {
        assert!(read_secret_line(b"\n".as_slice(), "password").is_err());
        assert!(read_secret_line(b"".as_slice(), "password").is_err());
    }

    #[test]
    fn argv_password_is_still_accepted() {
        // Backward compatibility: old scripts keep working (a warning goes to
        // stderr, which we cannot assert on here).
        assert_eq!(
            resolve_password(Some("old-script".into()), false, "password").unwrap(),
            "old-script"
        );
    }
}
