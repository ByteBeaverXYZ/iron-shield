# Development and container builds

Install the Rust toolchain specified in `rust-toolchain.toml` and run `just run`. The Topcoat browser runtime is embedded from the locked crate by `build.rs`. Cargo also embeds the CSS and favicon from `frontend/src`. The dashboard needs WebSocket upgrades on the same host. The [benchmark guide](../benchmarks/README.md) lists the optional browser test dependencies.

Build the image with `docker build -t iron-shield .`. Supply a JSON5 configuration file at runtime, for example:

```sh
docker run --rm -p 3000:3000 -v "$PWD/config.json5:/app/config.json5" iron-shield
```

The configuration mount must be writable if the dashboard settings editor is used. The application listens on port 3000 by default.

## Continuous delivery

GitHub Actions runs the fast Rust checks and a container smoke test for every pull request and push. Successful pushes publish a multi-tagged image to the GitHub Container Registry:

- `ghcr.io/gavdaly/iron-shield:edge` for `main`
- `ghcr.io/gavdaly/iron-shield:X.Y.Z`, `X.Y`, and `X` for a matching `vX.Y.Z` Git tag
- `ghcr.io/gavdaly/iron-shield:latest` for a version tag

Pull a published release with:

```sh
docker pull ghcr.io/gavdaly/iron-shield:latest
docker run --rm -p 3000:3000 -v "$PWD/config.json5:/app/config.json5" ghcr.io/gavdaly/iron-shield:latest
```

For the first publication, ensure the repository's Actions settings allow workflows to create and write packages. Public images can be pulled anonymously; private images require `docker login ghcr.io` with a token granted `read:packages`.
