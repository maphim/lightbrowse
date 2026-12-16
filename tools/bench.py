#!/usr/bin/env python3
"""lightbrowse benchmark harness — reproducible, stdlib-only, no new deps.

Measures (all on loopback except the target URLs themselves):

1. Idle RSS of `lightbrowse serve` with NO Chromium spawned yet
   (the CDP engine is lazy — /health must report cdp_running=false).
2. Cold-vs-cold one-shot `fetch` timings per engine (fetch | cdp),
   fresh temp profile per run, first run discarded as warmup,
   median of the remaining runs.
3. Cloudflare pass/challenge/error rates per engine configuration:
   headless (serve --engine cdp, fresh profile) vs headed
   (--cdp-url attached to an already-running Chrome, only when the
   caller passes --cdp-url). Pass is a *heuristic*: HTTP 200, non-empty
   text, and no known challenge markers in title/preview. Cloudflare
   is an arms race — treat the rate as a dated measurement, not a
   guarantee.

Elon gates encoded in this script (see docs/benchmarks.md):
- a cell with cold n < 10 or CF n < 20 is labelled INCONCLUSIVE,
  never pass/fail;
- >25% median swing between the two halves of a cell is flagged
  UNSTABLE — fix the rig before trusting any number.

Usage:
    python3 tools/bench.py --bin ./target/release/lightbrowse
    python3 tools/bench.py --bin lightbrowse --runs 10 --cf-runs 20 \\
        --cdp-url http://127.0.0.1:9222
    python3 tools/bench.py --quick        # smoke: runs=3, cf-runs=3 (INCONCLUSIVE cells)

Output: a human table on stdout and a JSON report (path via --out,
default bench-results.json in the cwd).
"""

import argparse
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

# Known Cloudflare interstitial markers (title or text preview). Heuristic
# by design — see the module docstring.
CF_MARKERS = [
    "just a moment",
    "attention required",
    "checking your browser",
    "__cf_chl",
    "challenge-platform",
    "cf-turnstile",
    "enable javascript and cookies to continue",
    "please enable javascript and cookies",
]

DEFAULT_URLS = ["https://example.com/", "https://voz.vn/"]
COLD_MIN_N = 10
CF_MIN_N = 20
UNSTABLE_SWING = 0.25


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_get_json(url: str, timeout: float = 60.0):
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.status, json.loads(r.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", "replace")
        try:
            return e.code, json.loads(body)
        except Exception:
            return e.code, {"raw": body[:500]}
    except Exception as e:  # connection refused while server boots, etc.
        return None, {"error": str(e)}


def classify_page(status, payload) -> str:
    """pass | challenge | error — heuristic, documented in the report."""
    if status is None or "error" in payload and "status" not in payload:
        return "error"
    if status != 200:
        return "error"
    haystack = (
        str(payload.get("title", "")) + "\n" + str(payload.get("text_preview", ""))
    ).lower()
    if any(m in haystack for m in CF_MARKERS):
        return "challenge"
    if not str(payload.get("text_preview", "")).strip():
        return "error"
    return "pass"


class Serve:
    """A throwaway `lightbrowse serve` on 127.0.0.1 with a fresh profile."""

    def __init__(self, bin_path: str, extra_args=None):
        self.port = free_port()
        self.dir = Path(tempfile.mkdtemp(prefix="lb-bench-"))
        self.profile = self.dir / "profile"
        args = [bin_path, "serve", "--port", str(self.port),
                "--host", "127.0.0.1", "--profile", str(self.profile)]
        if extra_args:
            args += extra_args
        self.proc = subprocess.Popen(
            args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.base = f"http://127.0.0.1:{self.port}"
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            code, body = http_get_json(self.base + "/health", timeout=3)
            if code == 200 and body.get("status") == "ok":
                return
            time.sleep(0.2)
        self.close()
        raise RuntimeError(f"serve did not come up on port {self.port}")

    def get(self, path_and_query: str, timeout: float = 90.0):
        return http_get_json(self.base + path_and_query, timeout=timeout)

    def health(self):
        return http_get_json(self.base + "/health", timeout=5)

    def close(self):
        try:
            os.killpg(os.getpgid(self.proc.pid), 15)
            self.proc.wait(timeout=5)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


def median_ms(samples) -> float | None:
    if not samples:
        return None
    return round(statistics.median(samples) * 1000.0, 1)


def stability(samples) -> str:
    """UNSTABLE when the two halves' medians swing >25% (rig problem)."""
    if len(samples) < 4:
        return "n/a"
    half = len(samples) // 2
    a = statistics.median(samples[:half])
    b = statistics.median(samples[half:])
    if a == 0:
        return "n/a"
    return "UNSTABLE" if abs(b - a) / a > UNSTABLE_SWING else "stable"


def bench_idle_rss(bin_path: str, samples: int = 5) -> dict:
    serve = Serve(bin_path)
    try:
        _, health = serve.health()
        rams = []
        for _ in range(samples):
            code, h = http_get_json(serve.base + "/health", timeout=5)
            if code == 200 and isinstance(h.get("self_ram_mb"), (int, float)):
                rams.append(float(h["self_ram_mb"]))
            time.sleep(1.0)
        return {
            "self_ram_mb_median": statistics.median(rams) if rams else None,
            "self_ram_mb_samples": rams,
            "cdp_running_at_idle": health.get("cdp_running"),
            "version": health.get("version"),
        }
    finally:
        serve.close()


def cold_fetch_once(bin_path: str, url: str, engine: str) -> float:
    """One cold one-shot fetch with a fresh profile; returns seconds."""
    tmp = Path(tempfile.mkdtemp(prefix="lb-bench-cold-"))
    try:
        t0 = time.monotonic()
        p = subprocess.run(
            [bin_path, "--profile", str(tmp / "p"),
             "--memory", str(tmp / "memory.db"), "--cache-ttl", "0",
             "fetch", url, "--engine", engine, "--max-tokens", "0"],
            capture_output=True, text=True, timeout=120,
        )
        dt = time.monotonic() - t0
        if p.returncode != 0:
            raise RuntimeError(f"fetch failed rc={p.returncode}: {p.stderr[:300]}")
        return dt
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def bench_cold(bin_path: str, url: str, runs: int) -> dict:
    out = {}
    for engine in ("fetch", "cdp"):
        # Warmup run discarded (binary/OS caches), per the stated method.
        cold_fetch_once(bin_path, url, engine)
        samples = [cold_fetch_once(bin_path, url, engine) for _ in range(runs)]
        out[engine] = {
            "n": len(samples),
            "median_ms": median_ms(samples),
            "min_ms": round(min(samples) * 1000.0, 1) if samples else None,
            "max_ms": round(max(samples) * 1000.0, 1) if samples else None,
            "stability": stability(samples),
            "verdict": "OK" if len(samples) >= COLD_MIN_N else "INCONCLUSIVE (<10 samples)",
        }
    return out


def bench_cf(bin_path: str, urls, cf_runs: int, cdp_url: str | None) -> dict:
    cells = {}

    def run_cell(name: str, serve_args):
        serve = Serve(bin_path, serve_args)
        try:
            per_url = {}
            for url in urls:
                counts = {"pass": 0, "challenge": 0, "error": 0}
                q = urllib.parse.urlencode({"url": url, "engine": "cdp"})
                for _ in range(cf_runs):
                    status, payload = serve.get(f"/v1/page?{q}")
                    counts[classify_page(status, payload)] += 1
                n = sum(counts.values())
                per_url[url] = {
                    **counts,
                    "n": n,
                    "pass_rate": round(counts["pass"] / n, 3) if n else None,
                    "verdict": "OK" if n >= CF_MIN_N else "INCONCLUSIVE (<20 samples)",
                }
            cells[name] = per_url
        finally:
            serve.close()

    run_cell("headless", ["--engine", "cdp"])
    if cdp_url:
        run_cell("headed-cdp-url", ["--engine", "cdp", "--cdp-url", cdp_url])
    else:
        reason = "INCONCLUSIVE (no --cdp-url provided; headed rig not measured)"
        cells["headed-cdp-url"] = {u: {"verdict": reason, "n": 0} for u in urls}
    return cells


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--bin", default="lightbrowse", help="lightbrowse binary path")
    ap.add_argument("--url", default="https://example.com/",
                    help="URL for cold-fetch timing (default example.com)")
    ap.add_argument("--cf-urls", default=",".join(DEFAULT_URLS),
                    help="comma-separated URLs for the CF pass-rate cell")
    ap.add_argument("--runs", type=int, default=COLD_MIN_N,
                    help="measured cold runs per engine (after 1 discarded warmup)")
    ap.add_argument("--cf-runs", type=int, default=CF_MIN_N,
                    help="fetches per URL in the CF cell")
    ap.add_argument("--cdp-url", default=None,
                    help="headed rig: attach to this Chrome DevTools endpoint")
    ap.add_argument("--skip-cf", action="store_true", help="skip the CF cell")
    ap.add_argument("--skip-cold", action="store_true", help="skip cold timing")
    ap.add_argument("--quick", action="store_true",
                    help="runs=3, cf-runs=3 (cells will be INCONCLUSIVE)")
    ap.add_argument("--out", default="bench-results.json", help="JSON report path")
    args = ap.parse_args()

    if args.quick:
        args.runs, args.cf_runs = 3, 3
    cf_urls = [u.strip() for u in args.cf_urls.split(",") if u.strip()]

    bin_path = shutil.which(args.bin) or args.bin
    ver = subprocess.run([bin_path, "--version"], capture_output=True, text=True)
    version = (ver.stdout or ver.stderr).strip()

    report = {
        "binary": version,
        "bin_path": bin_path,
        "machine": {
            "platform": sys.platform,
            "cpu_count": os.cpu_count(),
        },
        "method": (
            "fresh temp profile per cold run, first run discarded, median reported; "
            "CF pass = HTTP 200 + non-empty text + no known challenge markers "
            "(heuristic, see CF_MARKERS in tools/bench.py)"
        ),
        "markers": CF_MARKERS,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
    }

    print(f"== lightbrowse bench — {version}")
    print("== idle RSS (serve, no Chromium spawned)")
    report["idle_rss"] = bench_idle_rss(bin_path)
    print(json.dumps(report["idle_rss"], indent=2))

    if not args.skip_cold:
        print(f"== cold fetch ({args.url}), runs={args.runs} + 1 warmup discarded")
        report["cold_fetch"] = bench_cold(bin_path, args.url, args.runs)
        for eng, c in report["cold_fetch"].items():
            print(f"  {eng:6s} median {c['median_ms']} ms  "
                  f"[{c['min_ms']}..{c['max_ms']}] n={c['n']} {c['stability']} {c['verdict']}")

    if not args.skip_cf:
        print(f"== Cloudflare cell, cf-runs={args.cf_runs} per URL")
        report["cloudflare"] = bench_cf(bin_path, cf_urls, args.cf_runs, args.cdp_url)
        for name, per_url in report["cloudflare"].items():
            for url, c in per_url.items():
                if "pass_rate" in c:
                    print(f"  {name:14s} {url:28s} pass {c['pass']}/{c['n']} "
                          f"challenge {c['challenge']} error {c['error']} {c['verdict']}")
                else:
                    print(f"  {name:14s} {url:28s} {c['verdict']}")

    Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(f"== report written to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
