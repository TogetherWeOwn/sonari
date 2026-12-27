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
- Creating or retrying a job saves it first and queues its work second. Cloudflare stops a request when its caller hangs up, so both routes keep a `waitUntil` task open until they are done. Otherwise the saved job would wait 30 minutes for the sweep, and a repeated request would only find it again.
- A live job (`priority: "live"`, track jobs only) is for a track a player is waiting on. It does not count toward the key's job cap, and its track runs in transfer slots reserved for live tracks, so it waits only for a free slot and never for a background track. The upstream account can therefore see more transfers than `QOBUZ_MAX_CONCURRENCY`. Transfer start spacing stays shared, and a live track waiting for it starts before any background track. Creating a live job for a track the key already has open promotes that job, so one track is never fetched twice.
- While a live track transfers, the consumer also writes the raw upstream bytes as pieces under `tmp/live/`, and `GET /v1/jobs/{id}/live` serves them. Pieces are indexed by absolute offset, so a resumed transfer continues the same sequence. A manifest with the total size is written before the first piece, and the route reports that size until the job is retried. Each retry has its own pieces, because it can copy stored audio and write none. A stream that waits for a piece of the run before it ends, so it never mixes the two. A player rejects a size that changes, so the route never switches to the tagged file, which has a different size.
