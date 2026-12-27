# Development

## First checkout

Install rustup (`rust-toolchain.toml` pins the toolchain and `wasm32-unknown-unknown` target), Python 3, Node.js 24 and worker-build 0.9.0:

```sh
cargo install worker-build --version 0.9.0 --locked
make setup
```

`make setup` fetches the locked dependencies and turns on the pre-commit hook (`.githooks/pre-commit`, which runs `make staged`).

## Checks

CI runs the checks in `.github/workflows/ci.yml`. Its `run:` steps work locally too, and `make check` runs the Rust ones.

Do not use `--all-features`: the `load-fixtures` feature swaps the Worker's outbound calls for fixtures and exists only for the [fixture load test](./09_load-test.md).

## Sharing a target directory

Cargo decides whether a crate changed from the modification times of its files. `.cargo/config.toml` therefore gives each checkout path its own intermediate build files under `target/cache`. Checkouts that share `CARGO_TARGET_DIR` or link `target` to one directory do not reuse each other's results. The last build still overwrites the finished files in a shared target directory, so build again before you use one.

Two source archives extracted over the same path still share intermediate files. Extract with `tar -xm`, which sets each file's modification time to now. Without `-m`, Cargo can report the previous source's result.

## Running the Worker locally

Put local settings in `workers/api/.dev.vars` (ignored by git; see `.env.example` for the names), then `cd workers/api && npx --yes wrangler@4.170.0 dev`. Package the release build with `worker-build --release . -- --locked` in `workers/api`; `deploy-production.yml` packages and deploys it when a maintainer starts a [release](03_release.md).

## Test sites

To try a change against Cloudflare before merging, label the pull request `preview`. `deploy-preview.yml` builds the PR head without secrets, then deploys it with the deploy scripts from `main` to a disposable site keyed `pr<number>` and redeploys it on every push. The run reports the site URL, deployed commit and smoke results. Use the test-site owner key for requests. Each site permits one queued job transfer at a time, plus the slots reserved for live tracks. Sites share the upstream account, so transfers can overlap across sites.

Run the job contract against a fresh site dedicated to the check with `python3 .github/scripts/deploy-worker.py test-site-contract <key>`. Supply the same `TEST_SITE_SHA`, `WORKERS_DEV_SUBDOMAIN`, `OWNER_API_KEY`, and Cloudflare account and token as the site deploy. The check installs and revokes its own service key and prints request IDs.

Removing the `preview` label or closing the pull request runs `preview-cleanup.yml`, which deletes the site and checks that no resources remain. The daily sweep retries a failed teardown and removes abandoned sites after 24 hours, or sooner if their keyed PR closes or disappears. A dispatch with no inputs inventories test resources and lists Worker secret names; `apply=true` runs a live sweep after the dry run. If a test Worker has a custom domain or route, the sweep stops before making changes: resolve the routing violation before retrying.

The `test-sites` Actions environment accepts deployments from `main` and pull request merge refs. It holds the test-site Worker secret values and an account token for Workers Scripts, Workers KV Storage, Workers R2 Storage, Queues and Account Settings Read.
