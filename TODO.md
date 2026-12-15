# Iron Shield — remaining work

This is the working checklist for Iron Shield, a browser landing page for a
home lab or small business, typically monitoring around a dozen services.
Completed items describe the current worktree, including uncommitted changes.
See the implementation roadmap for phase details and acceptance criteria.

## Complete

- [x] Delivery foundation: fast CI, pinned Rust toolchain, embedded assets, and
  container smoke coverage.
- [x] Current JSON5 launcher, in-memory uptime history, WebSocket updates and SSE API, settings
  editing, and basic usage telemetry.

- [x] Add stable, validated service IDs across configuration, monitoring,
  settings, browser updates, and metrics.
- [x] Distinguish the launch URL from an optional probe target while preserving
  the disabled setting.
- [x] Run probing as a single boot-time service independently of browser
  connections (covered by a lifecycle test).
- [x] Model `Unknown`, `Stale`, timestamped results, and bounded failure
  categories; trim histories by both age and sample count.
- [x] Reuse an HTTP client, cap probe concurrency at 10, and set a 10-second
  request deadline.
- [x] Schedule probes independently, default to a 15-minute interval, and
  prevent per-service overlap.
- [x] Cover unknown/stale states and history age/count retention.
- [x] Test scheduling with about a dozen services, including the concurrency
  cap and eventual completion of queued checks. Jitter is not planned at this
  scale; see [the scheduling decision](docs/20-29%20Maintain%20Iron%20Shield/21%20Architecture%20decisions/21.04%20ADR%200004%20-%20Schedule%20service%20checks.md).
- [x] Replace the legacy uptime JSON export with bounded, non-blocking
  OTLP/HTTP metrics and verify its protobuf collector contract. Site-open events
  use the separate OTLP logs exporter. A cumulative counter tracks update
  signals coalesced or overwritten while exporting.
- [x] Test separate probe targets, fallback behavior, and disabled settings.
- [x] Test the probe timeout and failure categories with deterministic local cases.

## Then: launcher and live updates

- [ ] Load TOML through the same validated domain model, retaining JSON5
  compatibility.
- [ ] Add sections, pinning/order, short labels, and searchable aliases.
- [ ] Render launcher-only entries without probes or status badges.
- [ ] Send bounded snapshot/delta events and verify reconnect convergence and
  slow-client behavior.

## Then: favicon safety

- [ ] Add per-service local overrides and the authorized `/icons/:site_id`
  route.
- [ ] Implement deduplicated, bounded discovery with a persistent cache for
  hits and misses.
- [ ] Enforce redirect, scheme, destination, size, and concurrency limits.
- [ ] Verify no browser request reaches a private service origin for icons.

## Then: Managed Nebula visibility

- [ ] Confirm inventory fields using a non-production host.
- [ ] Add a read-only inventory adapter and one fail-closed visibility policy.
- [ ] Apply visibility consistently to HTML, snapshots, SSE, and icon routes.
- [ ] Test authorized, unauthorized, stale, and revoked-device cases.

## Operator and release decisions

- [ ] Choose the deployment target, service manager, and direct-Nebula versus
  trusted-proxy access model.
- [x] Set initial monitoring defaults: 15-minute interval, 10-second deadline,
  10 concurrent probes, 50 samples or seven days of history, and a stale
  threshold of twice the interval plus 10 seconds.
- [ ] Revisit resource budgets if the intended deployment size changes.
- [ ] Provision a non-production OTLP Collector and define the retention,
  dashboard, alerting, and ownership model.
- [ ] Supply safe monitored, launcher-only, and failing-service fixtures.
- [ ] Confirm icon-cache location/budget and allowed internal origins.
- [ ] Create narrowly scoped Managed Nebula inventory credentials and test
  devices, if visibility work proceeds.
- [ ] Grant package-publishing permissions, store deployment secrets outside
  Git, document rollback, and name a post-deploy smoke-test owner.

## Definition of done for each phase

- [ ] `just ci` passes.
- [ ] Phase-specific integration tests pass; run `just test-browser` once its
  local fixture replaces the external dependency.
- [ ] Container smoke test uses a safe fixture configuration.
- [ ] Document deployment, rollback, and manual verification changes.

