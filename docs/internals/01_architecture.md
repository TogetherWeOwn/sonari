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
- A new job that fits one copy batch does not wait for queue delivery, which took up to 10 s: its messages run from an alarm on a new ledger object of its own. An alarm keeps the consumer's time budget, where work left running after a response would be cut off and strand a track's lease. A message that has to wait goes to its queue, and a start the object refused is queued as before.
- The job ledger is one SQLite-backed Durable Object: job state, per-key job caps, daily key-usage counters and the account-wide transfer cap (`QOBUZ_MAX_CONCURRENCY`, default 1, clamped to 2). Transfer starts are spaced by at least 2 seconds.
- A live job (`priority: "live"`, track jobs only) is the exception to both limits, so the upstream account sees at most two transfers more than the cap. It does not count toward the key's job cap (a key may hold four open live jobs) and its track runs in one of two extra transfer slots reserved for live tracks, which the ledger's leases enforce. A new live job's track always starts from an alarm this way, one alarm per track. A track that has to wait, or whose start the object refused, goes to the live queues (`JOBS_LIVE` and `JOBS_LIVE_2`, one consumer and one message at a time each). The ledger puts each open live job in the less loaded of the two lanes. Two lanes rather than one queue with two consumers, because the platform starts a queue's second consumer too slowly for a live track to wait on it (measured: a second live track began only after the first ended). So a live track waits only for a free slot, never for a background track. The start spacing stays shared, and a live track waiting for it starts before any background track. Creating a live job for a track the key already has open promotes that job, so one track is never fetched twice.
- While a live track transfers, the consumer also writes the raw upstream bytes as 1 MiB pieces under `tmp/live/` (the tmp lifecycle removes them), and `GET /v1/jobs/{id}/live` serves them. Pieces are indexed by absolute offset, so the 6 MiB-aligned resume of an interrupted transfer continues the same sequence. A manifest holding the total size is written before the first piece, and the route reports that total for the life of the job: a player rejects a size that changes, so it never switches to the tagged file, which has a different size. A track served from retained audio has no pieces and is served from its finished file.
- Tagged files go to a private R2 bucket under `jobs/<job>/`. `audio/v1/` retains one reusable object per track and quality indefinitely. The deploy script creates the bucket and queues, sets lifecycle rules (tmp 1 d, cache 7 d, jobs 30 d, stale multipart uploads 1 d) and fails if the bucket has r2.dev or custom-domain access.

## Observability and cost

- Workers Logs keep structured request records at full sampling for request ID lookup; traces sample 5%. Query strings are redacted and invocation logs are off, to protect signed file links.
- The 01:00 UTC run of the hourly cron reports the prior day's route activity, sampled CPU, an R2 inventory snapshot and daily operation counts to Workers Logs and Analytics Engine ([cost metrics](../operations/06_cost-metrics.md)).
- A 15-minute trigger runs the smoke canary against the Worker and synthetic catalog, job and R2 fixtures ([smoke canary](../operations/05_smoke-canary.md)).
- The Worker must not ship its own TLS client; `pqc_check.py static` enforces it in CI and the deploy reports the Worker's key exchange from `/v1/ops/tls` without gating.
