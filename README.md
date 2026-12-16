# lightbrowse 🪶

**A featherweight, AI-native browser in Rust.**

lightbrowse turns the web into **structured data your LLM agent can use** —
no browser engine, no GUI, no Node.js, no API key. One small binary that
navigates, extracts, snapshots and searches, exposed through a CLI, an
HTTP/REST API, and an **MCP server** (Model Context Protocol) so any AI host
(Claude, pi, Cursor, …) can drive it as a tool.

```
┌─────────────────────────────────────────────────────────────┐
│  any LLM agent                                              │
│    │  MCP (stdio)          │  HTTP/REST                     │
│    ▼                       ▼                                │
│  ┌─────────────┐   ┌──────────────┐   ┌──────────────────┐  │
│  │  mcp server │   │  http api    │   │  cli             │  │
│  └──────┬──────┘   └──────┬───────┘   └────────┬─────────┘  │
│         └─────────────────┼────────────────────┘            │
│                           ▼                                │
│              ┌───────────────────────────┐                 │
│              │  lightbrowse-core         │                 │
│              │  session · cookies ·      │                 │
│              │  extractors · snapshot    │                 │
│              └───────────┬───────────────┘                 │
│                          ▼                                │
│              ┌───────────────────────────┐                 │
│              │  backends (pluggable)     │                 │
│              │  ▸ fetch (pure Rust, ✓)   │                 │
│              │  ▸ cdp (Chrome, planned)  │                 │
│              │  ▸ webview (GUI, planned) │                 │
│              └───────────────────────────┘                 │
└─────────────────────────────────────────────────────────────┘
```

## Why lightbrowse?

| Problem | lightbrowse |
|---|---|
| Playwright/Selenium are heavy & language-locked | one ~10 MB Rust binary, zero browser engine |
| Raw HTML is too noisy for LLMs | readability text extraction + accessibility snapshots |
| Cookies/sessions lost between tool calls | shared session with persistent cookie jar |
| Agents need structure, not pixels | `links`, `forms`, `meta`, `headings`, stable `uid` snapshot |
| API-key-gated search | built-in DuckDuckGo search (no key) |
| Token-hungry browsing | intent-aware `ask` + SQLite cache → read at a fraction of the cost |

## Token & cost savings 💰

The whole point: **read the web, not the HTML**. Measured on the same URL
(Wikipedia Rust article, JSON payload sizes — tokens ≈ bytes/4):

| Mode | Payload | ~Tokens | Best for |
|---|---|---|---|
| `fetch` (4k preview) | 4.4 KB | ~1.1 K | quick look |
| `ask` (6 hits, 300ch) | 3.3 KB | **~0.8 K** | question-driven reading |
| `snapshot` 100 nodes | 5.2 KB | ~1.3 K | interactive pages |
| `snapshot` 400 nodes | 55.9 KB | ~14 K | full-page audit (rare) |
| raw HTML of same page | ~90 KB | ~22 K | — (what a naive fetch gives you) |

**Rules of thumb for agents:**
1. Prefer `ask <url> "<question>"` over dumping pages — you get only the
   relevant blocks (13x smaller than a naive read in our test).
2. Prefer `extract --mode text|links|headings` over `snapshot` for reading.
3. Use `snapshot` with `max_nodes` (default 400; 100 is plenty for most pages).
4. Repeated URLs hit the SQLite cache — zero re-fetch tokens.

**Hybrid strategy (recommended):** use lightbrowse for read-only work —
`fetch`/`extract`/`ask`/`memory/search` — and keep a full DevTools-driven
browser (e.g. Chrome DevTools MCP) for login-heavy or complex interactive
flows. lightbrowse's own CDP tier covers the in-between (JS rendering,
runbooks, actions) when you don't want a second stack.

## RAM telemetry 📡

`GET /health` reports live resource usage — the "light" in lightbrowse is
measured, not promised:

```json
{ "self_ram_mb": 8, "cdp_ram_mb": 450, "cdp_peak_ram_mb": 472,
  "cdp_navigations": 5, "memory_budget_mb": 1024 }
```

- Fetch engine: **8-12 MB**, flat across 60+ requests (no leak)
- CDP (Chromium) only spawns when JS is needed; **idle suspension returns RAM
  to 0**; low-memory mode under 350 MB budget
- Chromium is **self-healing**: if the process dies (hang/OOM/kill), the next
  call detects it, kills leftovers, spawns fresh and retries — no stale
  connection errors (verified by integration test)

## Features

- 🪶 **Featherweight** — pure-Rust fetch backend; no Chromium, no WebKit, no GUI
- 🧠 **AI-native output** — readability text, link/form/meta/heading extractors,
  accessibility-style tree with stable `uid`s an agent can reference
- 🍪 **Real browsing state** — shared cookie jar + history per session
  (log in once, keep using it)
- 🔌 **Three interfaces, one core** — CLI, HTTP/REST, MCP (stdio)
- 🔍 **Built-in search** — DuckDuckGo lite, zero API key
- ⬇️ **Programmatic downloads** — `download`/`downloads` tools (MCP+HTTP),
  configurable dir, multiple downloads per session (no Chromium gate)
- 🔭 **Network capture** — `network/capture start|stop|flush|log` records the
  requests a SPA makes (API discovery, auth-flow analysis)
- 🧲 **Attach to your real browser** — `--cdp-url` reuses a logged-in Chrome
  via DevTools instead of a fresh temp profile
- 🪪 **Named profiles** — `profile create|list|health` + `--profile-name`:
  confine agents to a designated low-value profile by name; unknown names
  are a hard error (never a silent temp-profile fallback), and runbooks
  bind to the profile they were recorded under
- 🧾 **Operation audit** — opt-in append-only JSONL of actions
  (navigate/click/type/press/submit/click_at/evaluate/wait_for) with
  timestamps; typed text is logged as length only, exported via
  `audit export`
- ⏱️ **Explicit step-sync** — `wait_for` polls selector/text/URL/JS
  conditions with a hard timeout instead of blind sleeps; timeouts report
  `ok:false`, never a false pass
- 📜 **Self-documenting REST API** — `/docs` + `/openapi.json`
- 🧩 **Pluggable backends** — trait-based; CDP (real Chrome) and webview
  (GUI + screenshots) are on the roadmap

## Quick start

```bash
# CLI — featherweight fetch engine by default
lightbrowse fetch    https://example.com
lightbrowse extract  https://example.com --mode links
lightbrowse snapshot https://example.com
lightbrowse search   "rust async runtime"

# CLI — headless Chromium for JS-rendered sites (lazy spawn, auto-suspend)
lightbrowse fetch    https://spa.example --engine cdp
lightbrowse fetch    https://spa.example --engine auto   # auto-fallback

# CLI — token budget (default 1000 tokens/response, 0 disables)
lightbrowse extract  https://example.com --max-tokens 500
lightbrowse snapshot https://example.com --max-tokens 1000
lightbrowse fetch    https://example.com --max-tokens 0   # complete text

# HTTP API
lightbrowse serve --port 8787 --engine auto --idle-timeout 30
curl 'http://127.0.0.1:8787/v1/extract?url=https://example.com&mode=meta'

# MCP server (stdio) — wire this into your agent host
lightbrowse mcp --engine auto
```

## MCP integration

Any MCP-capable host can use lightbrowse as a tool server. Example (Claude
Desktop / pi config):

```json
{
  "mcpServers": {
    "lightbrowse": {
      "command": "/usr/local/bin/lightbrowse",
      "args": ["mcp"]
    }
  }
}
```

Available tools:

| Tool | Description |
|---|---|
| `navigate(url, engine?)` | title/status/word-count + text preview |
| `extract(url, mode, engine?)` | structured `text` \| `links` \| `forms` \| `meta` \| `headings` |
| `snapshot(url, max_nodes?, engine?)` | compact accessibility tree (nulls skipped) + CSS selectors |
| `ask(url, question, engine?)` | intent-aware: fetch/cache + scored relevant blocks (clipped) |
| `research(topic, urls[])` | multi-page: relevant blocks aggregated per page |
| `click(selector)` / `type(selector, text)` / `submit(selector)` / `press(key)` | real input events on the active CDP tab |
| `wait_for(selector?/text?/url_contains?/expression?, timeout_ms?, poll_ms?)` | step-sync: poll until every given condition holds or timeout (default 10s, max 60s); timeout returns `ok:false` |
| `screenshot(path?, full_page?)` | capture the active tab as PNG |
| `evaluate(expression)` | run JS on the active tab |
| `page/current` | read the active CDP tab after actions |
| `runbook/save` \| `run` \| `get` \| `list` | record & replay action recipes (login flows) |
| `memory/search(query)` / `memory/recent(limit?)` | BM25 search over everything read |
| `search(query, max_results?)` | DuckDuckGo results (title/url/snippet) |
| `artifact/read(id, offset?, max_chars?)` | the **complete** payload behind a reduced response |
| `artifact/ask(id, question, limit?)` | ranked passages from a stored artifact (no re-fetch) |
| `artifact/list(limit?, tool?)` | what is still expandable + store totals |
| `tool/inspect(name?)` | full JSON Schema of one tool, or the compact index of all |

**Agent interaction loop:** `navigate(url, engine="cdp")` → `snapshot()` → act
(`click`/`type`/`submit` with a snapshot `selector`) → `page/current` to see
the result. `engine="cdp"` keeps the tab open; cached pages are read-only.

`engine` is `auto` by default: fetch first, headless Chromium fallback for
JS-rendered pages.

### Token budget (on by default)

Tool output is bounded to **1000 tokens per response** so a large page cannot
blow the model's context. Responses that were shortened carry a `reduction`
object with the exact numbers and an artifact handle:

```json
"reduction": {
  "strategy": "ranked", "original_tokens": 41947, "reduced_tokens": 1062,
  "saved_tokens": 40885, "artifact": "obs_232fa4c8f2527962",
  "marker": "[reduced 41947→1062 tokens · full response: artifact/read id=obs_…]"
}
```

- `artifact/read id=obs_…` returns the exact original JSON; `artifact/ask` pulls
  passages out of it without re-fetching the page.
- Reduction is **only** applied when the complete payload has been stored, so a
  bounded answer is always recoverable. Credential and control-plane tools
  (`vault/*`, `login`, `type`, `fill_form`, `cookies`, `runbook/*`, `screenshot`)
  are never reduced or stored.
- Configure with `lightbrowse mcp --max-tokens <n>` or `$LIGHTBROWSE_MAX_TOKENS`
  (`0` disables). Artifacts live in the same SQLite file as browsing memory
  (`--memory`), expire after 24h, are evicted LRU-style past 512 MB, and never
  store a payload over 10 MB.
- **Unchanged snapshots cost ~30 tokens**: `snapshot` remembers the fingerprint
  of the last tree per URL and answers with `{"unchanged": true, "fingerprint",
  "artifact"}` instead of the tree. Pass `force: true` for the tree anyway.

### Compact tool index (on by default)

`tools/list` ships **names + one-line descriptions + arg names/types** instead of
full JSON Schema: 17,967 → 8,504 characters (**53% less context at session
start**) for all 41 tools. Nothing is lost — `tool/inspect(name)` returns the
complete schema, and `tool/inspect()` (no name) returns the compact index.

Use `lightbrowse mcp --full-tools` (or `$LIGHTBROWSE_FULL_TOOLS=1`) to send the
full schemas in `tools/list` instead.

Measured with `--max-tokens 1000` (tokens ≈ output bytes / 4):

| Tool call | Before | After | Saved |
|---|---|---|---|
| `extract` (article text) | 41,947 | 1,062 | **97%** |
| `extract --mode links` (900 links) | 11,508 | 529 | **95%** |
| `snapshot` (900 nodes) | 81,825 | 487 | **99%** |
| `navigate` | 1,078 | 929 | 13% (preview is already capped) |

### HTTP API

| Endpoint | Query params |
|---|---|
| `GET /health` | — |
| `GET /v1/page` | `url`, `engine` |
| `GET /v1/extract` | `url`, `mode`, `engine` |
| `GET /v1/snapshot` | `url`, `max_nodes`, `engine` |
| `GET /v1/search` | `q`, `max_results` |

## HTTP API

| Endpoint | Query params |
|---|---|
| `GET /health` | — |
| `GET /v1/page` | `url` |
| `GET /v1/extract` | `url`, `mode` |
| `GET /v1/snapshot` | `url`, `max_nodes` |
| `GET /v1/search` | `q`, `max_results` |

## Architecture

Cargo workspace:

```
crates/
├── lightbrowse-core/   engine-agnostic types, extractors, snapshot, session, config
├── lightbrowse-fetch/  tier-1 backend: pure-Rust reqwest (gzip/brotli, cookies)
├── lightbrowse-cdp/    tier-2 backend: headless Chromium via hand-rolled CDP client
├── lightbrowse-mcp/    MCP stdio server (JSON-RPC 2.0, zero extra deps)
├── lightbrowse-http/   axum REST API
└── lightbrowse-cli/    the `lightbrowse` binary
```

## Logging in (Gmail, brokerage accounts, ...)

lightbrowse is built to get *past* login walls, not to fight CAPTCHAs:

1. **Persistent profile** — `--profile <dir>` (or `LIGHTBROWSE_PROFILE`) keeps
   cookies + localStorage across restarts. Log in once, the session survives:
   ```bash
   lightbrowse serve --profile ~/.config/lightbrowse/gmail
   # AI logs in via CDP actions → idle → Chromium closes gracefully
   # (cookies flushed) → next run is still logged in
   ```
   Chromium is closed with CDP `Browser.close` (not SIGKILL) so cookies are
   flushed to the profile.

**SSO across sessions:** every CDP session (`?session=<id>` / `session:` arg)
shares the SAME Chromium profile — one login works everywhere. Log into
Microsoft SSO once and Outlook, Teams, SharePoint, Office apps are all
auto-authenticated in any session, e.g. an enterprise setup:

   ```bash
   # session=office365: log in via CDP actions once
   # session=outlook, session=teams, ...: already authenticated
   ```

   Caveats: (1) you MUST run with `--profile` (the default is a throwaway
   stateless temp profile — no sharing, no persistence); (2) authenticated
   sessions must use `engine=cdp` — the fetch engine has its own cookie
   jars and cannot see Chromium cookies.
2. **Stealth by default** — clean Chrome UA (no `HeadlessChrome`, no
   `lightbrowse/` marker), `navigator.webdriver` neutered, `window.chrome` /
   `plugins` / `languages` spoofed. Verified against bot.sannysoft.com.
3. **Real input events** — clicks are dispatched as mouse events at the
   element's coordinates (moved → pressed → released); typing uses CDP
   `Input.insertText` (real keyboard events, React-compatible); keys via
   `Input.dispatchKeyEvent`. Anti-bot heuristics see a human, not `el.click()`.

**Honest limits:** Google/Cloudflare may still challenge headless Chromium
with CAPTCHA — that's an arms race. For 2FA (TOTP/SMS) the agent should stop
and ask the human; lightbrowse won't (and shouldn't) bypass that. Brokerages
in VN are generally much lighter than Google.

## Named profiles — confine agents by name

`--profile <path>` is a raw directory for scripts. For agents, use a
**registered name** so they can never be pointed at the owner's main
browser profile by accident:

```bash
lightbrowse profile create agent1     # once, by the owner (0700 dir)
lightbrowse profile list
lightbrowse profile health agent1     # metadata only — no browser spawned

lightbrowse serve --profile-name agent1   # or $LIGHTBROWSE_PROFILE_NAME
```

- Registry: `~/.config/lightbrowse/profiles/profiles.json` (0600);
  profile dirs under `~/.config/lightbrowse/profiles/<name>` (0700).
  Override both with `$LIGHTBROWSE_PROFILES_DIR`.
- Names match `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`. An unknown name is a hard
  error at launch — it never falls back to a temp profile (a typo must not
  silently lose a login and start fresh).
- `--profile` and `--profile-name` together (any flag/env mix) = error.
- `health` reports existence, size, whether a Cookies store exists, and
  the SingletonLock — it does **not** claim any login is alive (that probe
  needs a browser and a per-profile check URL; deliberately not in v1).
- **Runbook binding:** `runbook/save` records the launching profile;
  `runbook/run` under a different (or no) profile is refused before step 1.
  Legacy unbound runbooks replay anywhere. Governance note: designated
  low-value agent profiles only — reuse owner-established sessions
  (`--cdp-url` / a profile the owner logged into by hand); agents should
  never handle passwords.

## Operation audit — action evidence, not just reading memory

Browsing memory records what was *read*. With an audit sink enabled, every
*action* also lands in an append-only JSONL log:

```bash
lightbrowse serve --profile-name agent1 --audit-log ~/.cache/lightbrowse/audit.jsonl
lightbrowse audit export --format json --action type        # or --session/--since/--limit
lightbrowse audit export --format jsonl > actions.jsonl
```

- One line per action — `navigate`, `click`, `click_at`, `type`, `press`,
  `submit`, `evaluate`, `wait_for` — with `seq`, `ts_ms`, `session`,
  `profile`, query-stripped `url`, `selector`, `ok`, `duration_ms`.
- **Typed text is never stored** — only `text_len` and a `secret` flag, so
  passwords and PII typed into forms cannot leak into the log. (The
  replay trail is separate and keeps its existing redaction.)
- Opt-in (`--audit-log` / `$LIGHTBROWSE_AUDIT_LOG`), off by default.
  Past 10 MB the file rotates to `<path>.1` (one generation kept).
  Audit write failures are logged and dropped — they never fail the action.
- Known v1 limits: composite `login`/`fill_form` steps are covered through
  their inner click/type/press lines (no synthetic summary event yet), and
  export is CLI-only (no MCP/HTTP read yet).

## Runbooks — stop re-discovering selectors

The first time an agent does something fiddly (logging in, filling a form),
it pokes around: snapshots, tries selectors, retries. That trial-and-error is
**recorded automatically** — every successful `click`/`type`/`press` lands in
the session trail — and can be saved as a named **runbook**:

```
# first time: agent fumbles through the login
navigate("https://accounts.example/login", engine="cdp")
type("#email", "me@example.com")   # recorded
press("Tab")                        # recorded
type("#password", "s3cret")        # recorded
press("Enter")                      # recorded
runbook/save {"name": "login-example"}

# second time: no fumbling
runbook/run {"name": "login-example"}
# -> replays all steps, tries selector fallbacks (id/name/placeholder),
#    returns the final page state so you can confirm "Logged in"
```

| Tool | What it does |
|---|---|
| `runbook/save {name}` | save the session trail as a runbook (auto-recorded actions) |
| `runbook/run {name, variables?}` | replay; `{{EMAIL}}`-style placeholders get substituted |
| `runbook/get {name}` | fetch steps — hand them to the agent as a plan |
| `runbook/list` | all saved runbooks |
| `trail/clear` | start a fresh recording |

Steps carry **selector fallbacks** (`#id`, `[name=...]`, `[placeholder=...]`,
`[aria-label=...]`) so replays survive small DOM changes. Runbooks live in
the same SQLite store as browsing memory.

### Step-sync with `wait_for` (no more blind sleeps)

The legacy `wait {ms}` runbook step sleeps blindly. New recordings use
`wait_for` instead — poll a real condition with an explicit deadline:

```
wait_for {"selector": "#result", "timeout_ms": 10000}        # MCP
POST /v1/wait_for {"text": "Done", "timeout_ms": 5000}        # HTTP
```

- Conditions (AND): `selector` = visible match in any frame, `text` =
  `body.innerText` contains, `url_contains` = `location.href` contains,
  `expression` = JS truthy. Polls every `poll_ms` (default 100, clamp
  50–2000); first check is immediate.
- Timeout is a normal `{ok:false, found:false, waited_ms, polls}` answer —
  in live sessions and in runbook replay (step fails, run continues).
  It never reports `ok:true` on timeout.
- Every `wait_for` call records a trail step, so `runbook/save` replays
  the sync point in the same place. Legacy `wait {ms}` steps still replay.
- Not yet: network-idle waiting (no trustworthy in-flight counter yet —
  a wrong network-idle is worse than none, see ROADMAP).

### Video recording — deliberately not shipped

Silent MP4 capture of a tab (as in some agent browsers) is **PARKED**, not
half-built here: screencast frames are 6–30 MB/min of loose JPEGs without
an encoder, bundling one would triple the one-small-binary promise, and
video records on-screen secrets (typed passwords, 2FA codes) by design.
Stillframes (`screenshot`, `visual_snapshot`) cover review today. Revive
gates are recorded in ROADMAP.md — a frames-only spike must prove
≤15 MB/min at 5 fps/720p, ≤100 MB extra RAM, ≤10% slowdown, single-tab
opt-in, and a clean delete path before it earns a second look.

## Credential vault 🔐

Store website credentials **encrypted at rest** (AES-256-GCM) and let the
agent use them for logins:

```bash
# CLI — pass the password on stdin so it never reaches argv/`ps`/shell history
printf '%s\n' "$PASS" | lightbrowse vault set outlook https://outlook.live.com me@corp.com --password-stdin
lightbrowse vault list                   # names + urls only — never secrets
lightbrowse vault get outlook            # password REDACTED by default
lightbrowse vault get outlook --reveal   # print the secret (opt-in)
lightbrowse vault delete outlook
```

MCP tools: `vault/set`, `vault/list`, `vault/get`, `vault/delete` — the
agent stores credentials you give it, then fetches them when a login form
appears. **Two safety levels:**

1. `vault/get` returns the entry so the agent can type it (secret passes
   through the LLM context — inherent to typed logins). The **CLI** redacts
   the password by default: `lightbrowse vault get <name>` prints a null
   password, and `--reveal` is required to print the secret.
2. **Recommended:** reference the vault from a runbook **server-side** —
   `runbook/run {"variables": {"PASSWORD": "vault:outlook.password"}}`
   resolves the secret inside lightbrowse, so the LLM never sees it.

Security model:

- Key: `~/.config/lightbrowse/vault.key` (auto-generated, `0600`) or
  `LIGHTBROWSE_VAULT_KEY` (64 hex chars). Vault file: `vault.enc`, `0600`.
- `vault/list` and the `help` catalog never expose secrets; secrets are
  redacted in every tool result unless explicitly requested
  (`include_values:true` for cookies, `--reveal` for `vault get`).
- CLI secrets never have to touch argv: `vault set` and `login` read the
  password from stdin with `--password-stdin` (the positional argument still
  works for old scripts but emits a `ps`/shell-history warning).
  redacted from logs.
- Key + secrets are `zeroize`d (wiped from RAM) on drop; tampered vault
  files fail to open (GCM auth tag).

## Browsing memory (SQLite + FTS5)

Everything the browser reads is cached and indexed at
`~/.cache/lightbrowse/memory.db` (or `--memory <path>`):

- **URL cache with TTL** — repeat fetches of the same page skip the network
- **BM25 search** — `memory/search "what did we read about X"` finds blocks
  across pages (with a substring fallback for stopword-heavy queries)
- **Recent history** — `memory/recent`
- **Intent-aware ask** — `ask <url> "question"` returns only the relevant
  blocks + scores instead of the whole page (token-efficient for agents)

No vector DB and no knowledge graph inside the browser by design: semantic
retrieval is delegated to the host's memory system (e.g. MemPalace via MCP).

## Engines & RAM strategy

lightbrowse is a **two-tier browser**, because "good web support" and "low
RAM" are opposing goals — so you only pay for what you need:

| Tier | Engine | RAM | JS | When |
|---|---|---|---|---|
| 1 | `fetch` (pure Rust) | ~5 MB | ❌ | default for readable sites |
| 2 | `cdp` (headless Chromium) | ~200 MB | ✅ | pages that render with JS |

- **Headless-first**: the UI is off by default (`ui: false`); a window is an
  opt-in feature for humans who want to watch.
- **Lazy spawn**: Chromium is only launched when a page actually needs it —
  `--engine auto` tries fetch first and falls back to Chromium for
  JS-rendered pages (empty content + `<script>` heuristic).
- **Idle suspension**: a tab that sits unused for `idle_timeout_secs`
  (default 60 s) gets its network dropped — the Chromium process is killed
  and its RAM released. A watcher polls every 5 s.
- **Memory budget**: `memory_budget_mb` (default 1024) sizes the JS heap
  (`--max-old-space-size`) and caps concurrent tabs.
- **Lazy JS wait**: `js_wait_ms` (default 800) extra grace after the load
  event for frameworks that render late.

### Config

| CLI flag / env | Default | Meaning |
|---|---|---|
| `--engine auto\|fetch\|cdp` | `auto` | engine selection (CLI/MCP/HTTP) |
| `--proxy <url>` | unset | route all traffic via proxy (see below) |
| `--max-tabs <n>` | budget/250 | max concurrent CDP tabs (LRU eviction) |
| `--idle-timeout <secs>` | `60` | suspend Chromium after idle (serve) |
| `LIGHTBROWSE_MEMORY_MB` | `1024` | RAM budget |
| `LIGHTBROWSE_IDLE_TIMEOUT` | `60` | idle timeout for one-shot modes |
| `LIGHTBROWSE_UI` | unset | set to enable GUI (roadmap) |
| `LIGHTBROWSE_PROXY` | unset | same as `--proxy` |
| `LIGHTBROWSE_MAX_TABS` | unset | same as `--max-tabs` |
| `LIGHTBROWSE_UA` | auto | User-Agent override. CDP engine derives a version-matched UA from the Chrome binary by default; set this to force a custom UA for both engines |
| `CHROME_PATH` | auto-detect | Chrome/Chromium binary |
| `--cdp-url <url>` / `LIGHTBROWSE_CDP_URL` | unset | attach to an existing Chrome DevTools endpoint (`http://host:port` or `ws://.../devtools/browser/...`) — reuse the user's logged-in browser; never closes it |
| `--profile-name <name>` / `LIGHTBROWSE_PROFILE_NAME` | unset | registered profile by name (see Named profiles); mutually exclusive with `--profile` |
| `LIGHTBROWSE_PROFILES_DIR` | `~/.config/lightbrowse/profiles` | profiles root + `profiles.json` registry |
| `--audit-log <path>` / `LIGHTBROWSE_AUDIT_LOG` | unset (off) | append-only operation-audit JSONL (10 MB rotation to `<path>.1`) |
| `--download-dir <dir>` / `LIGHTBROWSE_DOWNLOAD_DIR` | `~/Downloads` | where programmatic downloads land (`download` tool / `Browser.setDownloadBehavior`) |
| `--preload <file>` / `LIGHTBROWSE_PRELOAD` | unset | JS file injected into every page before app scripts (fetch/XHR hooks, network spies) |
| `LIGHTBROWSE_VAULT_DIR` | `~/.config/lightbrowse` | vault directory (`vault.enc` + `vault.key`) |
| `LIGHTBROWSE_VAULT_KEY` | auto | 64-hex master key (overrides key file; else auto-generated `vault.key`, 0600) |

## Sessions & isolation

Every `?session=<id>` (HTTP) names a private CDP tab: its own page/DOM state,
navigation and network capture. **Cookies are currently shared** by the
underlying browser profile across all tabs in one lightbrowse process — session
cookie jars are not isolated yet (per-session browser contexts are future
work). Concurrent agents get separate tabs, not separate logins.

```bash
# agent A
curl 'localhost:8787/v1/page?url=https://gmail.com&engine=cdp&session=alice'
curl 'localhost:8787/v1/click?selector=%23identifierId&session=alice'  # tab của alice

# agent B — tab riêng, KHÔNG đụng alice (cookie jar dùng chung giữa các tab)
curl 'localhost:8787/v1/page?url=https://outlook.com&engine=cdp&session=bob'
curl 'localhost:8787/v1/current?session=bob'
```

MCP: mỗi process là một session riêng; tools `click/type/submit/press/…`
nhận thêm `session` (optional) để nhắm đúng tab. `cookies`, `download` và
`network/capture` (start/stop/flush/log) cũng nhận `session`; khi có **nhiều
hơn 1 tab** thì `session` là **bắt buộc**, để một lệnh không thể vô tình tác
động lên tab đang active.

- `network/capture`: trạng thái capture là **per-session** — tab A không thể
  stop/read capture của tab B; mỗi event có field `session`.
- `cookies`: mặc định **che giá trị** (`value = null`) — chỉ trả về secret khi
  truyền `include_values: true`. Lưu ý: cookie jar hiện **dùng chung** giữa các
  tab (xem mục Sessions ở trên).
- `downloads`: danh sách audit **process-global**; mỗi record có `session` và
  có thể lọc bằng tham số `session`.

## Resource manager

CDP tabs are capped at `--max-tabs` (default: memory budget ÷ 250 MB,
clamped 1–8). When the limit is hit the **least-recently-used tab is
closed** (LRU eviction); when total Chromium RAM exceeds the budget, idle
tabs are evicted until it fits. All activity (navigate/click/type/…) refreshes
a tab's recency.

```bash
curl localhost:8787/v1/tabs             # → { "count": 2, "tabs": [{session, age_secs, idle_secs}] }
curl 'localhost:8787/v1/tab/close?session=alice'   # đóng thủ công, trả RAM
# MCP: tabs/list, tab/close
```

`/health` báo `tabs` và `max_tabs` hiện tại.

## Proxy / SOCKS

Route *all* traffic (both engines) through a proxy — useful for geo-bypass,
bot-detected sites (Reddit, VOZ, ...) or privacy. Supported schemes:

| Scheme | Meaning |
|---|---|
| `http://host:port` | HTTP (CONNECT) proxy |
| `https://host:port` | TLS-encrypted HTTP proxy |
| `socks5://host:port` | SOCKS5 (DNS resolved locally) |
| `socks5h://host:port` | SOCKS5 with DNS **through** the proxy — no DNS leak, recommended |

Missing port defaults: `1080` (SOCKS), `8080` (HTTP/HTTPS).

```bash
# one-shot via CLI
lightbrowse fetch https://www.reddit.com --proxy socks5h://127.0.0.1:1080

# server-wide (also: LIGHTBROWSE_PROXY env)
lightbrowse serve --port 8787 --proxy socks5h://127.0.0.1:1080

# switch at runtime (no restart) — applies to fetch AND Chromium
curl -X PUT localhost:8787/v1/proxy -d '{"proxy":"socks5h://host:1080"}'
curl localhost:8787/v1/proxy                 # → {"fetch": ..., "cdp": ...}
curl -X PUT localhost:8787/v1/proxy -d '{"proxy":null}'   # back to direct
```

Via MCP: `proxy/set` (`{ "proxy": "socks5h://..." | null }`) and `proxy/get`.
Changing the proxy restarts a running Chromium so it takes effect
immediately; fetch connections are re-pooled on the fly.

## Build

```bash
cargo build --release            # one binary: target/release/lightbrowse
cargo test --workspace           # unit tests
cargo clippy --workspace -- -D warnings
```

Requires Rust 1.75+. Binary is stripped + `opt-level=s` (size-oriented).

## Roadmap

Single source of truth: **[ROADMAP.md](ROADMAP.md)** (kept in sync with code).

Highlights:
- ✅ done — fetch/CDP engines, auto-fallback, actions, runbooks, stealth +
  profiles, memory, research, screenshots, self-healing, RAM telemetry,
  **proxy/SOCKS** (http/https/socks5/socks5h, runtime-switchable),
  **named profiles** (`profile create|list|health`, runbook binding),
  **operation audit** (`--audit-log` + `audit export`), **`wait_for`
  step-sync**, reproducible benchmarks ([docs/benchmarks.md](docs/benchmarks.md))
- 🅿️ parked — silent MP4 tab recording (see ROADMAP revive gates)
- 🔭 next — resource manager, Servo tier (blocked on
  upstream dependency chain — see [issue #7](https://github.com/maphim/lightbrowse/issues/7))

## License

MIT © maphim
