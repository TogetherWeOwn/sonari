---
name: test-api
description: Verify a Sonari change end to end, on the host and then on a disposable test site. Use after changing crates/core, workers/api or the deploy scripts.
---

# Test the API

1. On the host: `cargo test -p <crate> <name>` for the test that covers the change, then `cargo build -p catalog-api-worker --release --target wasm32-unknown-unknown --locked`. For tagging changes also run `python3 .github/scripts/tag_conformance.py`.
2. Live behaviour (upstream calls, KV, R2, Queues, the ledger) only exists on Cloudflare. When the owner asks, push the branch and dispatch `test-site-sweep.yml` on `main` with the full head SHA and a `key` ([test sites](../../../docs/operations/00_development.md#test-sites)). Call the site with the staging owner key, read `X-Request-Id` from each response, then dispatch again with `delete=true`.

Never deploy to staging or production. Report which checks ran, their output, the request IDs, and anything you could not run.
