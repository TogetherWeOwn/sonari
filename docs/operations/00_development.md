# Development

## First checkout

Install rustup (stable, with the `wasm32-unknown-unknown` target; `rust-toolchain.toml` pins it), Python 3, Node.js 24 and worker-build 0.9.0:

```sh
cargo install worker-build --version 0.9.0 --locked
make setup
```

`make setup` fetches the locked dependencies and turns on the pre-commit hook (`.githooks/pre-commit`, which runs `make staged`).

## Checks

CI runs the same commands (`.github/workflows/ci.yml`):

| Command | What it checks |
| --- | --- |
| `make fmt-check` | `cargo fmt --all --check` |
| `make lint` | Clippy on the whole workspace with `-D warnings` |
| `make typecheck` / `make test` | `cargo check` / `cargo test` on the workspace |
| `make deny` | advisories, bans, licenses and sources (`deny.toml`) |
| `cargo build -p catalog-api-worker --release --target wasm32-unknown-unknown --locked` | the Worker builds for wasm32 |
| `python3 -m unittest discover -s .github/scripts/tests` | the deploy and test-site scripts |
| `node --test .github/scripts/tests/test_job_contract_receiver.mjs` | the job callback receiver |
| `python3 .github/scripts/pqc_check.py static` | the Worker ships no TLS client of its own |
| `python3 .github/scripts/tag_conformance.py` | streamed audio tags read back in standard readers (needs `ffmpeg`, `flac` and `python3-mutagen`) |

Do not use `--all-features`: the `load-fixtures` feature swaps the Worker's outbound calls for fixtures and exists only for the [fixture load test](./09_load-test.md).

## Running the Worker locally

Put local settings in `workers/api/.dev.vars` (ignored by git; see `.env.example` for the names), then `cd workers/api && npx --yes wrangler@4.170.0 dev`. Package the release build with `worker-build --release . -- --locked` in `workers/api`; `deploy-production.yml` packages and deploys it on every merge to `main`.

## Test sites

To try a change against Cloudflare before merging, label the pull request `preview`. `deploy-preview.yml` builds the PR head without secrets, then deploys it with the deploy scripts from `main` to a disposable site keyed `pr<number>` and redeploys it on every push. The run reports the site URL, deployed commit and smoke results. Use the test-site owner key for requests. Each site permits one queued job transfer at a time, plus the slots reserved for live tracks. Sites share the upstream account, so transfers can overlap across sites.

Run the job contract against a fresh site dedicated to the check with `python3 .github/scripts/deploy-worker.py test-site-contract <key>`. Supply the same `TEST_SITE_SHA`, `WORKERS_DEV_SUBDOMAIN`, `OWNER_API_KEY`, and Cloudflare account and token as the site deploy. The check installs and revokes its own service key and prints request IDs.

Removing the `preview` label or closing the pull request runs `preview-cleanup.yml`, which deletes the site and checks that no resources remain. The daily sweep retries a failed teardown and removes abandoned sites after 24 hours, or sooner if their keyed PR closes or disappears. A dispatch with no inputs inventories test resources and lists Worker secret names; `apply=true` runs a live sweep after the dry run. If a test Worker has a custom domain or route, the sweep stops before making changes: resolve the routing violation before retrying.

The `test-sites` Actions environment accepts deployments from `main` and pull request merge refs. It holds the test-site Worker secret values and an account token for Workers Scripts, Workers KV Storage, Workers R2 Storage, Queues and Account Settings Read.
