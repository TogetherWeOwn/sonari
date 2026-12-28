# Architecture

Decisions and traps that the code does not explain on its own. Trust boundaries live in [SECURITY.md](../../SECURITY.md).

## Pure core

- `crates/core` holds every rule that does not need I/O (upstream response shapes, normalisation, credential parsing, matching, job policy, tagging), so it is tested on the host. The Worker only wires it to Cloudflare bindings.
- The Worker must not ship its own TLS client. Cloudflare's `fetch` negotiates the post-quantum key exchange, and `pqc_check.py static` fails CI when a TLS client enters the lockfile.

## Upstream credentials

- Dedicated ledger instances serialize bundle and session refreshes across isolates and share their results while KV propagates. KV cannot do this alone: it accepts a burst of writes to one key before it rejects any, so a rejected write never tells concurrent writers to wait.

## Direct downloads

- `GET /v1/tracks/{id}/download` and `/file` hold the account's transfer slot while they run. A caller can hang up at any point, and Cloudflare then stops the request without running its cleanup. So each slot has a `waitUntil` task that frees it when the request's abort signal fires or the slot is dropped. The 20-minute lease is only for a Worker that dies.

## Download jobs

- A new job that fits one copy batch, and the track of a new live job, start from an alarm on a new ledger object instead of waiting for queue delivery. An alarm keeps a queue consumer's time budget. Work left running after a response would be cut off and strand the track's lease. A task that has to wait, or whose start the object refused, goes to its queue.
- Creating a job, also from a start, or retrying one saves it first and queues its work second. Cloudflare stops a request when its caller hangs up, so these routes keep a `waitUntil` task open until they are done. Otherwise the saved job would wait 30 minutes for the sweep, and a repeated request would only find it again.
- A live job (`priority: "live"`, track jobs only) is for a track a player is waiting on. It does not count toward the key's job cap, except for the service in `STARTS_ONLY`, where every job that can still run counts. Its track runs in transfer slots reserved for live tracks, so it waits only for a free slot and never for a background track. The upstream account can therefore see more transfers than `QOBUZ_MAX_CONCURRENCY`. Transfer start spacing stays shared, and a live track waiting for it starts before any background track. Creating a live job for a track the key already has open promotes that job, so one track is never fetched twice.
- While a live track transfers, the consumer also writes the raw upstream bytes as pieces under `tmp/live/`, and `GET /v1/jobs/{id}/live` serves them. Pieces are indexed by absolute offset, so a resumed transfer continues the same sequence. A manifest with the total size is written before the first piece, and the route reports that size until the job is retried. Each retry has its own pieces, because it can copy stored audio and write none. A stream that waits for a piece of the run before it ends, so it never mixes the two. A player rejects a size that changes, so the route never switches to the tagged file, which has a different size.
- A caller that loses the reply to `POST /v1/jobs` cannot tell whether a job runs. `POST /v1/starts` gives it an ID first, and `DELETE /v1/starts/{id}` later settles that ID. The ledger creates the ID, because a name that the caller chose would look unused to a ledger that lost it. A missing row, for the start or for its job, is therefore never an answer.
- `closed` is final, so the ledger gives it only when nothing of the job can still run. A cancelled job reads as ended while its download still takes bytes, so the ledger looks at transfer leases and not only at the job. A consumer cuts its audio one minute before its lease expires, even when the download opened late. Artwork has no lease. A job that was stopped or retried therefore waits one full lease more. The key is checked when a request is accepted and not when the ledger saves its job, and the code sets no limit on the wait between the two. A closed connection, a revoked key or an unchanged job count is therefore no substitute for `closed`, which takes the same lock as the save. After a storage restore, only the caller's own record shows which requests can still be on their way, so the [restore procedure](../operations/03_release.md#restore-the-job-ledgers-storage) decides from that record.
- The final answer also writes a `job-ended:` row, which blocks a retry of that job. A job is kept for as long as a start that points to it. Start IDs sort by time, so the hourly cleanup reads only expired starts, and at most 4,096 of them.
