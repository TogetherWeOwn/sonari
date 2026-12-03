# Engineering Guidelines

## Production facts

> Ground truth for measuring, optimizing or changing infra in this repo. Read this before any climb, cost/perf work or deploy change. Each fact cites the file and line on `main` it comes from; `t3-prodfacts` (server, hourly + before every climb/codepass) fails when a cited snippet no longer matches. If you change a cited config, update the fact in the same PR.

- **Hosting/runtime:** one Rust Cloudflare Worker (workers-rs, wasm32) built with worker-build. [`workers/api/wrangler.toml:2`] `main = "build/index.js"` [`workers/api/wrangler.toml:16`] `command = "worker-build --release"`
- **No containers, no SQL database yet:** pure Workers only. [`workers/api/wrangler.toml`] !`containers` [`workers/api/wrangler.toml`] !`d1_databases`
- **Branding:** the product name lives only in the APP_NAME var. [`workers/api/wrangler.toml:13`] `APP_NAME = "Sonari"`
- **Environments:** production and staging are separate Worker scripts with separate credential KV namespaces. Production answers only on the Workers Custom Domain `catalog-api.pyr8zdl.com` (a subdomain of the owner's existing zone); its workers.dev address is off. Staging stays on workers.dev. Preview URLs are off. Only `/health` answers without a key; every other path, including unknown ones, returns 401/403. [`workers/api/wrangler.toml:4`] `workers_dev = false` [`workers/api/wrangler.toml:5`] `preview_urls = false` [`workers/api/wrangler.toml:6`] `custom_domain = true` [`workers/api/wrangler.toml:29`] `[env.staging]` [`workers/api/wrangler.toml:31`] `workers_dev = true`
- **Observability:** Workers Logs on at full sampling. [`workers/api/wrangler.toml:9`] `enabled = true` [`workers/api/wrangler.toml:10`] `head_sampling_rate = 1`
- **Credential refresh:** the production Worker checks the player bundle version hourly and stores credentials in one KV namespace. Each isolate coalesces its own refreshes. Isolates can fetch concurrently before KV propagates a new bundle. [`workers/api/wrangler.toml:19`] `binding = "CREDENTIALS"` [`workers/api/wrangler.toml:27`] `crons = ["0 * * * *"]`
- **Rate limit:** 60 catalog requests per key per minute at each Cloudflare location. [`workers/api/wrangler.toml:24`] `simple = { limit = 60, period = 60 }`
- **Deploy path:** CI runs fmt, Clippy, tests and the wasm32 build on PRs and main pushes. Main pushes stage the Worker and smoke-test its catalog and auth. Production deploys the resulting artifact from the reviewed main commit after release approval, then smoke-tests `/health` (commit SHA), owner search, anonymous 401s and that its workers.dev address is off. [`.github/workflows/ci.yml:6`] `branches: [main]` [`.github/workflows/ci.yml:64`] `name: Stage and smoke-test Worker` [`.github/workflows/ci.yml:97`] `name: Deploy reviewed Worker to production`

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
