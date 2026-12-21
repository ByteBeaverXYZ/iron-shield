# Iron Shield management API

## Breaking change: versioned URLs

The former unversioned `/api/...` endpoints have been removed. Update clients to use the corresponding `/api/v1/...` URLs, including the documentation, OpenAPI, configuration, services, settings, inventory refresh, and telemetry routes. The former `/uptime` stream is now `/api/v1/uptime`. The old URLs do not redirect. `/health` and `/ready` remain public and unversioned.

Visibility filtering is a presentation feature, not an authorization boundary. Unknown or blocked peers, and peers whose inventory is unavailable or stale, see all services. Other routes are not comprehensively protected by access groups. Do not rely on access groups to restrict access to services or their metadata.

Documentation is public. All management reads and writes require `Authorization: Bearer <token>`; `/api/v1/telemetry/click` is not a management endpoint. The token file defaults to `settings-token` beside the main configuration file; `IRON_SETTINGS_TOKEN_FILE` overrides its path. Trimmed file contents are used on each request, so file edits and atomic replacements take effect immediately. Missing, unreadable, or empty files disable management; configure restrictive filesystem permissions and do not commit the token. A legacy `settings_token` in the main config is ignored: move its value into the token file. The dashboard warning can be hidden with `IRON_HIDE_SETTINGS_TOKEN_WARNING=true`.

## Operations

- `GET /health`: process liveness; `GET /ready`: server is ready with a loaded configuration. These endpoints are public.
- `GET /api/v1/nebula/inventory`: inventory freshness, running state, and last attempt and success timestamps in Unix seconds. The most recent failure is a sanitized error category. The state is in memory.
- `GET /api/v1/nebula/hosts/{id}/visibility`: preview the current visibility policy for a host in a fresh inventory, including blocked hosts. Returns 404 for an unknown host and 503 when inventory is unavailable or stale.
- `GET /api/v1/services/{id}/status`: current monitoring status and retained history.
- `POST /api/v1/services/{id}/check`: queue an immediate check; returns 202, 404 if absent, 409 for disabled or launcher-only services, or 503 when monitoring is unavailable or shutting down. Requests while a check is queued or running are coalesced. Acceptance is best effort, not a completion guarantee; inspect service status for results. A queued check uses the configuration available when scheduled and is discarded if the service is absent, disabled, or launcher-only. A running result is discarded if the service is removed, disabled, made launcher-only, or retargeted. Shutdown discards queued work and stops running checks; requests are not resumed after restart.
- `POST /api/v1/validate/config`: validate a complete configuration without saving.
- `POST /api/v1/validate/services`: validate a service creation without saving; an existing service ID returns 409.
- `POST /api/v1/validate/services/{id}`: validate a partial update against the current service without saving. Validation results include a `valid` flag and field errors; other errors, such as an unknown service, may use a different response body.
- `GET /api/v1/settings`: global settings (`site_name`, `opentelemetry_endpoint`).
- `PATCH /api/v1/settings`: modify supplied global fields.
- `GET /api/v1/services`: list services.
- `POST /api/v1/services`: create a service; `name`, `url`, and `tags` are required. `id` may be supplied or generated.
- `GET /api/v1/services/{id}`: read one service.
- `PATCH /api/v1/services/{id}`: modify supplied fields; `id` cannot be changed.
- `DELETE /api/v1/services/{id}`: delete a service.
- `POST /api/v1/config`: legacy whole-configuration replacement; this is also token protected. See the `LegacyConfigUpdate` schema in `/api/v1/openapi.json`.
- `POST /api/v1/nebula/inventory/refresh`: queue an immediate Defined Networking host inventory refresh. Returns 202 when queued or already pending, 401 without valid management credentials, and 503 if the integration is disabled or its worker is unavailable. The refresh runs asynchronously; 202 does not report its outcome. Requests may be coalesced, and a failed refresh retains the last successful inventory until it expires. The normal five-minute refresh continues.

Service fields are `id`, `name`, `url`, `tags`, `access_groups`, `icon_path`, `icon_url`, `probe_url`, `launcher_only`, `section`, `pinned`, `order`, `short_label`, `aliases`, `category`, `monitor_interval_secs`, and `disabled`. Optional string fields can be cleared with `null`. Omitted fields remain unchanged on PATCH; unknown fields are rejected. JSON fields and defaults are specified in `/api/v1/openapi.json`.

For example (supply the token in the environment, not in shell history):

```sh
curl -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" http://localhost:3000/api/v1/services
curl -X POST -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" -H 'Content-Type: application/json' -d '{"id":"google","name":"Google","url":"https://google.com","tags":[],"access_groups":["search"]}' http://localhost:3000/api/v1/services
curl -X PATCH -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" -H 'Content-Type: application/json' -d '{"short_label":"Search"}' http://localhost:3000/api/v1/services/google
```

Creation returns 201, reads and updates 200, and deletion 204. Error responses can be JSON, plain text, or empty depending on the endpoint; callers should use the HTTP status rather than assuming a JSON body. Successful changes persist in the original JSON5 or TOML format and apply immediately; comments and formatting may be rewritten. Simultaneous API and external file edits are last-write-wins. The application keeps the last valid configuration if a watched file fails to reload.

Validation reflects the current configuration without saving. A later write can still fail if configuration changes in between or persistence fails.
