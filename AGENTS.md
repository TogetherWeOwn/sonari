# Engineering Guidelines

## Production facts

> Ground truth for measuring, optimizing or changing infra in this repo. Read this before any climb, cost/perf work or deploy change. Each fact cites the file and line on `main` it comes from; `t3-prodfacts` (server, hourly + before every climb/codepass) fails when a cited snippet no longer matches. If you change a cited config, update the fact in the same PR.

- **Hosting/runtime:** one Rust Cloudflare Worker (workers-rs, wasm32) built with worker-build. [`workers/api/wrangler.toml:2`] `main = "build/worker/shim.mjs"` [`workers/api/wrangler.toml:15`] `command = "worker-build --release"`
- **No containers, no SQL database yet:** pure Workers only. [`workers/api/wrangler.toml`] !`containers` [`workers/api/wrangler.toml`] !`d1_databases`
- **Branding:** the product name lives only in the APP_NAME var. [`workers/api/wrangler.toml:12`] `APP_NAME = "Sonari"`
- **Environments:** a single workers.dev deployment for now; preview URLs off; no custom domain. [`workers/api/wrangler.toml:4`] `workers_dev = true` [`workers/api/wrangler.toml:5`] `preview_urls = false`
- **Observability:** Workers Logs on at full sampling. [`workers/api/wrangler.toml:8`] `enabled = true`
- **Deploy path:** CI runs fmt, clippy, tests and the wasm32 build on PRs and main pushes; no deploy job yet. [`.github/workflows/ci.yml:6`] `branches: [main]`

## What this project is
A private Rust Worker API over a music store's catalog: search, album/track/artist/playlist/label/genre metadata with normalised credits, ISRC/UPC, quality info and cover URLs. Later rows add the owner's personal download side (signed file URLs, tagged downloads, R2 album jobs). Design and rows: `/home/ubuntu/t3-handoff/progress/sonari.design.md` and `progress/sonari.queue.md`.

## Rules
- **Rename-proof:** never hardcode the product name in crate names, identifiers, code, payloads or tests; read it from `APP_NAME`. Deployment identifiers stay in wrangler config only.
- **Clean implementation:** never reference or copy third-party downloader projects or their code in code, comments, docs, commits or PRs.
- **Standalone:** no code, bindings or databases shared with any other project. Other projects may only ever call it as ordinary API clients.
- **Personal use:** download endpoints answer only the owner key. No integration with any other product or paid-customer feature.
- **Never commit secrets** (app secrets, user tokens, API keys, account credentials). They live in Worker secrets / KV only.
- **No README.md.**
- Deterministic first: credential refresh is a regex scrape, never an AI call.

## Engineering discipline
- Follow `/home/ubuntu/t3-handoff/T3-WORKING-MODEL.md` for task execution, reviews and the release gate.
- Run `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` and the wasm32 build locally before pushing. Keep CI lean with concurrency cancellation.
