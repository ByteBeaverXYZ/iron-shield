# Iron Shield runtime comparison

This experiment compares the existing Axum + Askama + SSE dashboard at
`aa244b3` with Topcoat 0.12.1 views and its connected WebSocket runtime.
Both applications use the same Axum listener, Tokio monitor, probe scheduler,
icon handler and external SSE endpoint. The Topcoat app uses Tower to mount
its pages. It rebuilds the service list for each tab after a 50 ms window
that combines concurrent completions. The baseline sends JSON to the browser
and builds the bars there. This measures the cost of those two dashboard
implementations together with their transports.

## Results on Apple Silicon, macOS arm64

Release profile, Rust 1.100.0, Python 3.12, Chromium via Playwright 1.58.
These are medians from [18 individual runs](results.jsonl). CPU ms includes
startup. Steady % excludes the first four seconds.

| Workload | Build | Runs | CPU ms | Steady % of core | RSS MiB | GET p95 ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| browser | iron-baseline | 3 | 69.14 | 0.333 | 15.42 | — |
| browser | iron-topcoat | 3 | 108.94 | 0.511 | 19.48 | — |
| idle | iron-baseline | 3 | 21.16 | 0.083 | 12.95 | — |
| idle | iron-topcoat | 3 | 31.63 | 0.123 | 13.14 | — |
| render | iron-baseline | 3 | 191.29 | — | 13.7 | 0.236 |
| render | iron-topcoat | 3 | 318.34 | — | 15.12 | 0.37 |

With ten tabs Topcoat used **4.06 MiB more RSS** and **0.178 percentage
points more of one core** after startup. This is roughly 53% more server CPU
in relative terms. All 30 tabs per build received the outage. The Topcoat
runs opened ten WebSockets each. With zero tabs, the absolute difference
was 0.19 MiB and 0.040 percentage points. These tiny idle readings varied
between trials. The page-load test used about 66% more total server CPU on
Topcoat and added 0.134 ms at p95.

The release executables were 11,646,048 bytes for baseline and 12,936,816
bytes for Topcoat. Only the latter includes the browser runtime, CSS and icon.
The three-round experiment preceded a settings POST redirect fix, Rust 2024
formatting and equivalent let-chain rewrites. The final Topcoat binary is
12,936,208 bytes. The single-tab check below uses that final build.

### One dashboard left open

A [single 40-second run per build](single.jsonl) with one Chromium tab
and four rounds of 24 checks used 13.67 MiB RSS and 0.124% of one core
on the baseline, compared with 15.06 MiB and 0.160% on Topcoat. That adds
1.39 MiB and 0.036 percentage points, or 13.11 ms of server CPU across
the final 36 seconds. Treat this as a spot check.

For a server-cost decision, keep the baseline for now. The next comparison
should isolate per-card updates and measure full histories with staggered
checks before considering a rollout.

## Reproduce

Run from the repository root on macOS or Linux on an isolated development
machine. The test fixture uses loopback. Both applications bind a temporary
port on all interfaces as in production. Only synthetic configuration is used.
The older build requires npm. The new one only needs Cargo. Python Playwright
and Chromium are for the benchmark only.

```sh
mkdir -p target/bench-source target/bench-dist
git archive aa244b3 | tar -x -C target/bench-source
(
    cd target/bench-source
    npm --prefix frontend ci
    npm --prefix frontend run build
    cargo build --release --locked
)
cp target/bench-source/target/release/iron_shield target/iron-baseline
cp -R target/bench-source/frontend/dist/. target/bench-dist/
cargo build --release --locked
cp target/release/iron_shield target/iron-topcoat
python3 -m venv target/bench-env
target/bench-env/bin/python -m pip install playwright==1.58.0
target/bench-env/bin/python -m playwright install chromium
target/bench-env/bin/python benchmarks/runtime.py target/iron-baseline target/iron-topcoat \
    --rounds 3 --modes browser idle render > target/runtime.jsonl
python3 benchmarks/summary.py < target/runtime.jsonl
target/bench-env/bin/python benchmarks/runtime.py target/iron-baseline target/release/iron_shield \
    --rounds 1 --clients 1 --seconds 40 --modes browser > target/single.jsonl
```

Each workload starts a new server, reversing build order in alternate rounds.
The fixture answers HTTP HEAD on 24 local service paths. The first check
succeeds everywhere. One service returns HTTP 503 from the next check onward.

- **browser** opens ten isolated Chromium contexts, verifies green history
  on each, then checks that every card for the failing service shows Down
  and has a red bar. Each context loads its own static assets. Remote fonts
  are blocked. WebSocket count is recorded. No browser CPU or RAM is included.
- **idle** runs the same monitor without viewers.
- **render** makes 2,000 sequential GET requests for HTML on fresh loopback
  connections. Each latency includes connection setup and reading the body.
  It excludes subresources, WebSocket handshakes and SSE.
- **sse** optionally exercises the unchanged JSON stream on both binaries.
  This is a control workload. It does not exercise Topcoat connected rendering.

The default 14-second window includes two rounds of 24 checks, 11 seconds
apart. CPU time sums user and kernel time for the server PID. Total CPU comes
from wait4. Steady CPU starts four seconds after launch and ends after the
final checks, using macOS process counters or Linux procfs. 100% is one core.
RSS is the median of ps samples every 250 ms during that window, or one
post-load sample for render. Each table entry is the median across runs.
RSS includes shared pages. It is not a per-connection allocation measurement.

Change `--clients`, `--sites`, `--rounds`, `--seconds` or `--requests` to
vary the load. A longer run such as `--seconds 620 --modes browser` can
exercise the 50-entry history cap. The short runs here measure fresh
dashboards, with synchronized checks and no TLS, reverse proxy, external
telemetry or remote network delays. They cannot predict long-running memory
growth, full-history render cost or the cost of staggered updates.

## Branch scope

This is an experimental migration. The dashboard uses Topcoat's supplied
JavaScript runtime with Rust application code. The previous settings modal
is replaced by a JSON5 editor. Search is case-sensitive. Desktop notifications,
the theme selector, keyboard shortcuts and automatic click reporting are
absent. The configuration and click APIs remain available. Feature differences
affect the page-load comparison. Do not infer a framework-only speedup or
slowdown.
