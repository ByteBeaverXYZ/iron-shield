# Iron Shield

Iron Shield is a lightweight, self-hosted service launcher with live uptime
monitoring, intended for home labs and small businesses. It gives a small team
or household a fast start page for internal and external services, with the
most recent availability visible at a glance. It is not intended as an
enterprise monitoring or incident-response platform.

This branch benchmarks a Topcoat dashboard on the existing Axum server.
Cargo embeds the CSS, favicon and Topcoat browser runtime in the binary.
The only custom JavaScript is an inline shortcut that opens and focuses search
when you press `/`. There is no frontend build step. Live updates require
JavaScript enabled in the browser and WebSocket upgrades through the proxy.
See [why we chose Topcoat](docs/20-29%20Maintain%20Iron%20Shield/21%20Architecture%20decisions/21.05%20ADR%200005%20-%20Build%20a%20live%20dashboard%20with%20Topcoat.md) and the
[benchmark results](docs/20-29%20Maintain%20Iron%20Shield/22%20Performance/22.01%20Compare%20dashboard%20costs.md) for measurements and limits.

Iron Shield watches the JSON5 configuration file for changes while it runs.

## What it does today

- Displays configured service links, grouped by section and searchable by name, alias or tag.
- Probes enabled services and retains a short in-memory uptime history.
- Pushes availability to the dashboard over WebSockets and keeps `/uptime` available for SSE clients.
- Offers Search & filter at bottom left and a Dark, System or Light switch at bottom right. The browser remembers the theme in a cookie.
- Provides an icon endpoint and best-effort OpenTelemetry uptime metrics and
  usage-event export.
- Runs as a local process or a container on port `3000` by default.

## Quick start

Install the Rust toolchain named in `rust-toolchain.toml` and
[`just`](https://github.com/casey/just). Then create a local configuration and
start the dashboard:

```sh
cp config.example.json5 config.json5
just run
```

Open <http://localhost:3000>. The optional positional arguments are the port
and the configuration path:

```sh
cargo run -- 8080 path/to/config.json5
```

Do not commit `config.json5`; it may contain internal service URLs.

## Configuration

`config.example.json5` is the supported starting point. Each service has:

- `id` — a unique, permanent identifier for the service. Use letters, numbers,
  hyphens or underscores (up to 64 characters); keep it unchanged when editing
  the name or URL.
- `name` and `url` — the visible link.
- `probe_url` — optional HTTP or HTTPS address to check; when omitted, the launch URL is checked.
  Probes use GET, follow redirects (up to 10), and treat a final 2xx response as up.
  Response bodies are not read. Requests time out after 10 seconds, including redirects.
  Each completed probe is logged at the default `info` level with its site ID, final HTTP status or failure category, and successful response time; URLs are not included in these log entries.
- `icon_path` — optional local PNG, JPEG, GIF, WebP or ICO file; overrides discovery.
- `icon_url` — optional HTTP(S) icon URL on the same origin as `url`, tried before `/favicon.ico`. DNS names resolve only to public IPv4 destinations. Explicitly configured IP literals may use private addresses, except link-local and other non-unicast addresses; redirects are rejected.
- `launcher_only` — set to `true` for a link without monitoring or a status badge.
- `section`, `pinned`, `order`, `short_label`, and `aliases` — optional launcher grouping, ordering, display, and search settings. Pinned entries appear first within each section; lower `order` values appear first.
- `category` and `tags` — optional grouping and filtering metadata.
- `monitor_interval_secs` — how often to check the service; the default is
  900 seconds (15 minutes) and the minimum is 11 seconds. Checks time out after
  10 seconds. Existing values below 11 seconds are clamped to 11 seconds by
  the monitor; update them in the configuration before saving settings.
- `disabled` — skips uptime monitoring while retaining the launcher link.

The dashboard watches its configuration file for changes. To save changes through
`POST /api/config`, mount the configuration file with write access.

Configuration can also be supplied as TOML by passing a `.toml` file as the
second command-line argument. The configuration API saves in the original format.

Icon lookups run in the background and return the bundled shield until complete. Set
`IRON_SHIELD_ICON_CACHE_DIR` to a writable directory to persist successful lookups and
misses for 24 hours. Both the in-memory and persistent caches hold at most 128 entries; use a dedicated cache directory.

The footer shows the package version and build revision. For Docker builds, pass
`--build-arg IRON_SHIELD_GIT_SHA=$(git rev-parse --short=12 HEAD)` to include the
revision; builds without Git metadata or this argument show `unknown`.

## OpenTelemetry

Set `opentelemetry_endpoint` in the configuration or settings to the full
OTLP/HTTP metrics URL, such as `http://localhost:4318/v1/metrics`. This setting
previously sent application-specific JSON; it now sends OTLP protobuf metrics,
so update any existing destination. The gauges `iron_shield.uptime` (1 for up,
0 for down) and `iron_shield.probe.duration` (milliseconds for successful
checks) carry dashboard and site names and service IDs, never service URLs. Disabled and
not-yet-completed checks are omitted. Timestamps describe when the snapshot was
exported, rather than the original probe time.

The exporter uses a single worker and a bounded update channel; slow or failed
exports do not block probes, and intermediate updates may be coalesced or lost.
The cumulative `iron_shield.uptime.updates_coalesced` counter reports update
signals skipped or combined into a newer snapshot; it resets at restart and is
exported after the collector recovers. It does not count failed HTTP requests.
Requests have a five-second timeout. Metrics are best effort and no retry or
authentication headers are configured; use a local collector or proxy if needed.
The click API remains available, although this dashboard does not submit click events. It uses the separate OTLP logs exporter configured through
`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` (full URL) or `OTEL_EXPORTER_OTLP_ENDPOINT`
(base URL), with optional `OTEL_EXPORTER_OTLP_LOGS_HEADERS`.

## Development

| Command | Purpose |
| --- | --- |
| `just run` | Compile and serve the app locally. |
| `just build` | Compile the application. |
| `just test` | Run Rust tests. |
| `just check` | Format, lint, and test everything, including browser-test dependencies. |
| `just ci` | Fast, hermetic CI gate: formatting check, fast linting, and fast tests. |
| `just test-browser` | Run the optional Playwright browser test lane. |

For container development:

```sh
docker build -t iron-shield .
docker run --rm -p 3000:3000 \
  -v "$PWD/config.json5:/app/config.json5" \
  iron-shield
```

## Project docs

- [00.00 JDex — find a guide by task](docs/00%20System%20Management/00%20JDex/00.00%20JDex.md)
- [11.01 Build and run the dashboard](docs/10-19%20Run%20Iron%20Shield/11%20Build%20and%20deploy/11.01%20Build%20and%20run%20the%20dashboard.md)
- [11.02 Prepare a deployment](docs/10-19%20Run%20Iron%20Shield/11%20Build%20and%20deploy/11.02%20Prepare%20a%20deployment.md)
- [21.05 Understand the Topcoat decision](docs/20-29%20Maintain%20Iron%20Shield/21%20Architecture%20decisions/21.05%20ADR%200005%20-%20Build%20a%20live%20dashboard%20with%20Topcoat.md)
- [22.01 Compare dashboard costs](docs/20-29%20Maintain%20Iron%20Shield/22%20Performance/22.01%20Compare%20dashboard%20costs.md)
- [23.01 Plan the next release](docs/20-29%20Maintain%20Iron%20Shield/23%20Planning/23.01%20Plan%20the%20next%20release.md)
- [Current terminology](CONTEXT.md)
- [Near-term work](TODO.md)

## Monitoring results

A service is **Unknown** until its first completed check. Its result becomes
**Stale** when it is older than twice the configured check interval plus the
10-second probe timeout (30 minutes and 10 seconds with the default interval).
Failures are classified as timeout, connection, HTTP status, or other, without
storing raw error messages. Each sample records its completion time. In-memory
history retains at most 50 entries and seven days; it resets when the server
restarts. Uptime percentages use retained completed checks only.

## Direction

Iron Shield deliberately keeps monitoring state in memory and delegates
long-term observability retention to an OpenTelemetry Collector. The planned
work adds bounded monitoring, TOML parity, safer favicon handling, and optional
Managed Nebula tag-based visibility. See the implementation roadmap for phase
acceptance criteria and release gates.

## Security notes

Treat the dashboard configuration as sensitive operational data. Keep secrets
in the deployment secret manager, not in JSON5/TOML files or Git. Do not
expose the configuration API publicly. Planned network visibility features are
defence in depth; access to the underlying services must remain enforced by
Nebula and each service itself.


### Managed Nebula inventory (experimental)

To enable the read-only inventory worker, set `IRON_NEBULA_NETWORK_ID` to the
Managed Nebula network ID, `IRON_NEBULA_API_TOKEN` to a token with only the
`hosts:list` scope, and `IRON_NEBULA_BIND_IP` to this server's actual Nebula
interface address. The server binds only that address when enabled; make sure
routing and firewall rules preserve the original overlay peer address. A
reverse proxy or source NAT cannot currently provide trusted caller identity.
The token belongs in your deployment's secret store, not the config file.

The worker refreshes every five minutes. `IRON_NEBULA_FRESHNESS_SECS` controls
how long a successful snapshot remains usable (default 900 seconds). Inventory
starts unavailable; incomplete refreshes retain the last successful snapshot,
which eventually becomes stale. Blocked hosts and unknown addresses do not
resolve. Defined Networking inventory data is exposed internally for the future
visibility policy; this feature does **not** yet restrict dashboard routes,
streams, icons, or the settings API. Forwarding headers are not used to derive
identity.
