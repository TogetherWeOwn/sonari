# Architecture

Durable decisions and the boundaries code must respect. `workers/api/wrangler.toml` is the source of truth for every number below; if you change a setting there, change this page in the same PR.

## One Worker, pure core

- Sonari is one Rust Cloudflare Worker (workers-rs, wasm32) built with worker-build from `workers/api`. There are no containers and no SQL database: job state lives in a Durable Object, not D1.
- `crates/core` holds every rule that does not need I/O (upstream response shapes, normalisation, credential parsing, matching, job policy, tagging), so it is tested on the host. The Worker only wires it to Cloudflare bindings.
- The product name lives only in the `APP_NAME` var. Code, crate names, payloads and tests read it from there.
- Sonari is standalone: no code, bindings or databases shared with any other project, and no routes or names specific to any caller.

## Environments and access

- Production and each preview site are separate Worker scripts with separate credential KV namespaces. Production answers only on its Workers Custom Domain; its workers.dev address and preview URLs are off. Preview sites stay on workers.dev.
- Only `/health` answers without a key. Every other path, unknown ones included, returns 401 or 403 without a valid key.
- Keys carry scopes: catalog reads need `catalog`, downloads need `download`, owner operations need the owner key. Download endpoints answer only the owner key and reviewed service keys in `KEY_POLICIES`; a service key's callers may include its operator's customers (owner decision 2026-12-05). There is no public, shareable or anonymous access.
- Authenticated requests consult a separate SQLite-backed instance of the ledger class (the key registry) so revocation is immediate. Last-used timestamps are written at most once per minute per key.
- Rate limit: 60 catalog requests per key per minute at each Cloudflare location. Each environment also shares one ledger-backed upstream pace across its keys and isolates.
- All environments use public fetch routing (`global_fetch_strictly_public`) so allowlisted job callbacks can reach Workers on the same zone.

## Upstream credentials

- An hourly trigger checks the player bundle version and stores credentials in KV. Refresh is a regex scrape, never an AI call.
- Dedicated ledger instances serialize bundle and session refreshes across isolates and share their results while KV propagates.

## Download jobs

- Jobs run on a Queue, one message per track, one consumer at a time, with a dead-letter queue for transport failures.
- A copy queue (up to 3 consumers, batches of up to 8) sees each track and cover/booklet message first. A track already retained in R2 is copied without a transfer or an account transfer slot; anything else goes on to the transfer queue.
- The job ledger is one SQLite-backed Durable Object: job state, per-key job caps, daily key-usage counters and the account-wide transfer cap (`QOBUZ_MAX_CONCURRENCY`, default 1, clamped to 2). Transfer starts are spaced by at least 2 seconds.
- Tagged files go to a private R2 bucket under `jobs/<job>/`. `audio/v1/` retains one reusable object per track and quality indefinitely. The deploy script creates the bucket and queues, sets lifecycle rules (tmp 1 d, cache 7 d, jobs 30 d, stale multipart uploads 1 d) and fails if the bucket has r2.dev or custom-domain access.

## Observability and cost

- Workers Logs keep structured request records at full sampling for request ID lookup; traces sample 5%. Query strings are redacted and invocation logs are off, to protect signed file links.
- The 01:00 UTC run of the hourly cron reports the prior day's route activity, sampled CPU, an R2 inventory snapshot and daily operation counts to Workers Logs and Analytics Engine ([cost metrics](../operations/06_cost-metrics.md)).
- A 15-minute trigger runs the smoke canary against the Worker and synthetic catalog, job and R2 fixtures ([smoke canary](../operations/05_smoke-canary.md)).
- The Worker must not ship its own TLS client; `pqc_check.py static` enforces it in CI and the deploy reports the Worker's key exchange from `/v1/ops/tls` without gating.
