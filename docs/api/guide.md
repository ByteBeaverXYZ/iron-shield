# Iron Shield management API

Documentation is public. All management reads and writes require `Authorization: Bearer <token>`; `/api/telemetry/click` is not a management endpoint. The token file defaults to `settings-token` beside the main configuration file; `IRON_SETTINGS_TOKEN_FILE` overrides its path. Trimmed file contents are used on each request, so file edits and atomic replacements take effect immediately. Missing, unreadable, or empty files disable management; configure restrictive filesystem permissions and do not commit the token. A legacy `settings_token` in the main config is ignored: move its value into the token file. The dashboard warning can be hidden with `IRON_HIDE_SETTINGS_TOKEN_WARNING=true`.

## Operations

- `GET /api/settings`: global settings (`site_name`, `opentelemetry_endpoint`).
- `PATCH /api/settings`: modify supplied global fields.
- `GET /api/services`: list services.
- `POST /api/services`: create a service; `name`, `url`, and `tags` are required. `id` may be supplied or generated.
- `GET /api/services/{id}`: read one service.
- `PATCH /api/services/{id}`: modify supplied fields; `id` cannot be changed.
- `DELETE /api/services/{id}`: delete a service.
- `POST /api/config`: legacy whole-configuration replacement; this is also token protected. See the `LegacyConfigUpdate` schema in `/openapi.json`.
- `POST /api/nebula/inventory/refresh`: queue an immediate Defined Networking host inventory refresh. Returns 202 when queued or already pending, 401 without valid management credentials, and 503 if the integration is disabled or its worker is unavailable. The refresh runs asynchronously; 202 does not report its outcome. Requests may be coalesced, and a failed refresh retains the last successful inventory until it expires. The normal five-minute refresh continues.

Service fields are `id`, `name`, `url`, `tags`, `access_groups`, `icon_path`, `icon_url`, `probe_url`, `launcher_only`, `section`, `pinned`, `order`, `short_label`, `aliases`, `category`, `monitor_interval_secs`, and `disabled`. Optional string fields can be cleared with `null`. Omitted fields remain unchanged on PATCH; unknown fields are rejected. JSON fields and defaults are specified in `/openapi.json`.

For example (supply the token in the environment, not in shell history):

```sh
curl -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" http://localhost:3000/api/services
curl -X POST -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" -H 'Content-Type: application/json' -d '{"id":"google","name":"Google","url":"https://google.com","tags":[],"access_groups":["search"]}' http://localhost:3000/api/services
curl -X PATCH -H "Authorization: Bearer $IRON_SETTINGS_TOKEN" -H 'Content-Type: application/json' -d '{"short_label":"Search"}' http://localhost:3000/api/services/google
```

Creation returns 201, reads and updates 200, and deletion 204. Errors use `{"error":"..."}` and status 400, 401, 404, 409, or 500. Successful changes persist in the original JSON5 or TOML format and apply immediately; comments and formatting may be rewritten. Simultaneous API and external file edits are last-write-wins. The application keeps the last valid configuration if a watched file fails to reload.
