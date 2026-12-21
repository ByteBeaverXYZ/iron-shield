# Security Policy

Iron Shield is a self-hosted service launcher and uptime dashboard. It is
intended for a trusted home-lab or small-team network, not as an Internet-facing
access-control boundary. Operators remain responsible for network exposure,
authentication, and the protection of the services listed in its configuration.

## Supported versions

Security fixes are made against the current code on `main` and are included in
the next published container image or tagged release. This early project does
not maintain security backports for older images, tags, or source snapshots.

| Version or source | Security support |
| --- | --- |
| Current `main` and the newest published image | Supported |
| Older tags and images | Not supported; upgrade to a current version |
| Unreleased forks or locally modified builds | Best-effort only |

## Reporting a vulnerability

Please report suspected vulnerabilities privately through [GitHub's private
security advisory form](https://github.com/gavdaly/iron-shield/security/advisories/new).
Do not open a public issue, discussion, pull request, or commit containing
exploit details, secrets, or a proof of concept before a fix is available.

Include, where possible:

- a clear description of the impact and affected component or endpoint;
- the version, image tag, commit, and deployment method involved;
- exact reproduction steps or a minimal proof of concept;
- relevant configuration with credentials, private URLs, and tokens removed or
  replaced with safe placeholders;
- any suggested mitigation, and whether you plan to disclose publicly.

We will acknowledge a report, investigate it, and coordinate a fix or
mitigation through the private advisory. Response and release timing depend on
severity, reproducibility, and maintainer availability. Please give maintainers
reasonable time to address the issue before public disclosure; 90 days is a
useful default unless a shorter timeline is necessary to protect users.

## What is in scope

The following are in scope when used from the current repository or published
container image:

- the Rust server, API routes, Server-Sent Events stream, templates, and bundled
  frontend assets;
- parsing, watching, and writing JSON5 or TOML configuration;
- URL validation and server-initiated HTTP requests used for uptime probes and
  icon retrieval;
- OpenTelemetry metrics and usage-event export;
- the `Dockerfile`, release build process, and direct dependencies as they are
  consumed by this project.

Examples include unauthorized configuration changes, exposure of configured
service URLs or telemetry data, server-side request forgery, path traversal,
cross-site scripting, request smuggling, command execution, denial of service,
or dependency vulnerabilities that are exploitable through Iron Shield.

## Deployment assumptions and hardening

Iron Shield listens on `0.0.0.0` by default, unless an explicit Nebula bind
address is configured. Management endpoints require a bearer token from a
separate file; a missing or empty token disables management. The dashboard and
some other endpoints are public, and visibility groups are presentation filters,
not authorization. Treat anyone who can reach the dashboard as a trusted viewer.

Before deploying:

- keep the service on a private, trusted network; do not expose port 3000
  directly to the public Internet;
- if remote access is required, place it behind a properly configured
  authentication-aware reverse proxy, VPN, or private overlay, and restrict
  access with network policy;
- mount the configuration read-only unless management writes are needed. For
  writes, use a protected writable directory containing the configuration and
  token, because settings and service updates replace the configuration file;
- store credentials, API tokens, and sensitive endpoints in a secret manager
  or protected runtime environment, never in committed JSON5/TOML files;
- review `url` and `probe_url` entries before applying configuration changes:
  Iron Shield makes outbound requests to configured targets, so untrusted users
  must not be allowed to control them;
- send telemetry only to a trusted collector over a protected network and avoid
  embedding secrets in telemetry endpoint environment variables; and
- run current images and apply security updates promptly.

The dashboard is a convenience layer. Its access controls, where supplied by
the surrounding network, do not replace authentication and authorization on the
services it links to or monitors.

## Out of scope

The following are generally outside this policy unless a defect in Iron Shield
itself makes them exploitable:

- vulnerabilities in services that Iron Shield links to, probes, or displays;
- compromise caused by an operator exposing the unauthenticated dashboard or
  granting untrusted users access to its configuration;
- risks from intentionally configured outbound destinations or a compromised
  telemetry collector;
- social engineering, physical access, and denial of service against the
  operator's network or hosting provider; and
- unsupported, stale, or materially modified deployments.

Reports that are out of scope are still welcome when they identify a useful
hardening opportunity, but they may be handled publicly as a normal issue.

## Handling sensitive information

Security reports, diagnostic logs, configuration files, and screenshots can
contain internal hostnames, service URLs, telemetry endpoints, or credentials.
Share only what is required to reproduce the issue and redact secrets before
uploading material. If sensitive evidence is needed, ask in the private
advisory for a safe exchange method. Maintainers should likewise avoid placing
reporter-provided secrets or exploit details in public issues, commits, or
release notes.

## Coordinated disclosure

After a fix is available, maintainers may publish a GitHub Security Advisory
and release notes describing the affected versions, impact, remediation, and
any necessary operator action. Credit reporters who request it; honor requests
for anonymity. If a report does not reproduce or is determined not to affect
Iron Shield, we will explain the conclusion through the private advisory where
possible.
