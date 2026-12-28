# Glossary

- **Owner key**: the key in `OWNER_API_KEY`. The only key allowed on owner routes (`x-access: owner` in `openapi.json`).
- **Service key**: a reviewed key in `KEY_POLICIES` with its own scopes, job caps and principal. Revocable at once through the key registry.
- **Scope**: what a service key may call: `catalog` or `download`. Each route's `x-access` names the scope, the owner key, any key or no key.
- **Key registry**: the SQLite-backed ledger instance that records revocations and last use.
- **Ledger**: the `JobLedger` Durable Object class. Separate instances hold job state, the key registry, refresh coordination, cover fills and the start of a new job's work.
- **Job**: a track, album or playlist download request (`POST /v1/jobs`), split into one task per track.
- **Transfer**: fetching a track from upstream, limited by the account-wide transfer cap. A **copy** reuses retained audio from R2 instead.
- **Start**: an ID from `POST /v1/starts` that can create one job. `DELETE /v1/starts/{id}` settles whether that job can still run, also after a lost reply.
- **Live job**: a track job created with `priority: "live"`, for a track a player is waiting for. It has its own job limit and transfer slot, and `GET /v1/jobs/{id}/live` streams the raw bytes of its one transfer while it runs.
- **Retained audio**: tagged audio shared across jobs in R2 by track ID, requested quality and normalized ISRC. Album copies carry the tags verbatim, so `audio/v3/` also identifies the release (UPC or catalog ID), disc and track number. If the edition changes the planned album title, the key includes a SHA-256 hash of the printed title. Plain albums keep their existing keys. Other jobs use `audio/v2/`. Tracks without a usable ISRC use temporary storage scoped to one job with the same album naming rule. Older objects stay in place.
- **Test site**: a disposable workers.dev deployment of one commit, keyed `pr<N>` or a row slug, swept after 24 hours.
- **Smoke canary**: the 15-minute self-check against synthetic fixtures.
- **Request ID**: the `X-Request-Id` / `error.request_id` value used to find a request in Workers Logs.
