# Production cost baseline · 2026-12-05

Recorded ahead of the 18:00 UTC launch. The route window runs from the
[production metering cutover](https://github.com/TogetherWeOwn/sonari/actions/runs/47452869540)
at 00:16:39 UTC to 05:10:00 UTC on Dec 5. It includes production release checks,
canaries and owner traffic across several Worker versions. This is a pre-launch
reference, with the full tuning pass scheduled for Dec 10.

## Traffic and CPU

| UTC period | Worker invocations | Total Worker CPU (ms) | Trace CPU p50 / p95 (ms) | Metered upstream attempts |
|---|---:|---:|---:|---|
| Dec 3 | 629 | 9,318 | — (0 samples) | Unavailable |
| Dec 4 | 1,686 | 19,631 | 2 / 52 (67 samples) | Unavailable |
| Dec 5 route window | 793 | 8,608 | 2 / 34 (48 samples) | 168 |

Workers Analytics supplies invocation and total CPU figures. Workers Logs
supplies route counters from 798 completed activity records in the same Dec 5
window. The trace sample rate is 5%. Route CPU uses matching path or handler
traces, which can include rejected requests and scheduled canaries.

The Dec 5 logs recorded 150 fetch attempts from Qobuz API routes and nine from
hourly Qobuz maintenance. Four queue attempts combine Qobuz and media/CDN fetches
in one counter, and five other attempts were TLS diagnostics. That puts metered
Qobuz fetches at **159–163 in 4 h 53 min**, equivalent to **781–800 per 24 h**
at the same pace. The count includes retries. The first Analytics Engine report
has an empty route set because Dec 4 ended before metering went live. Earlier
full-day upstream totals are unavailable.

Catalog Cache API hits were **27/130 (20.8%)**. Queue cache entries refer to
audio and cover lookups. A dash in the hit column means zero lookups. A dash
in the CPU column means no samples or no route attribution for unmatched paths.
Percentiles from a few samples are descriptive only.

| Route or handler | Activity records | Cache hits / lookups | External fetch attempts | Trace CPU p50 / p95 (ms) | CPU samples |
|---|---:|---:|---:|---:|---:|
| `/health` | 427 | — | 0 | 6 / 16 | 16 |
| `/v1/albums/:id` | 5 | 1/5 (20.0%) | 4 | — | 0 |
| `/v1/artists/:id` | 5 | 1/5 (20.0%) | 4 | — | 0 |
| `/v1/artists/:id/page` | 5 | 1/5 (20.0%) | 4 | 80 / 80 | 1 |
| `/v1/artists/:id/similar` | 5 | 1/5 (20.0%) | 4 | — | 0 |
| `/v1/discover` | 5 | 0/5 (0.0%) | 5 | — | 0 |
| `/v1/discover/featured` | 5 | 0/5 (0.0%) | 5 | — | 0 |
| `/v1/featured/types` | 5 | 0/5 (0.0%) | 5 | 27 / 27 | 1 |
| `/v1/jobs` | 22 | — | 5 | — | 0 |
| `/v1/jobs/:id` | 19 | — | 0 | 1 / 1 | 1 |
| `/v1/jobs/:id/files/:name` | 5 | — | 0 | 2 / 2 | 1 |
| `/v1/keys/self` | 21 | — | 0 | — | 0 |
| `/v1/keys/usage` | 5 | — | 0 | 2 / 2 | 1 |
| `/v1/labels` | 5 | 1/5 (20.0%) | 4 | — | 0 |
| `/v1/match` | 49 | 14/37 (37.8%) | 33 | 13 / 34 | 4 |
| `/v1/me` | 15 | — | 7 | 13 / 13 | 1 |
| `/v1/me/favorites` | 5 | — | 5 | — | 0 |
| `/v1/me/favorites/ids` | 5 | — | 5 | — | 0 |
| `/v1/me/playlists` | 5 | — | 5 | 8 / 8 | 1 |
| `/v1/me/purchases` | 5 | — | 5 | — | 0 |
| `/v1/ops/smoke-canary` | 3 | — | 0 | — | 0 |
| `/v1/ops/tls` | 5 | — | 5 | — | 0 |
| `/v1/playlists/featured` | 5 | 0/5 (0.0%) | 5 | — | 0 |
| `/v1/playlists/tags` | 5 | 0/5 (0.0%) | 5 | — | 0 |
| `/v1/search` | 53 | 7/33 (21.2%) | 26 | 4 / 78 | 4 |
| `/v1/search/count` | 5 | 0/5 (0.0%) | 5 | — | 0 |
| `/v1/session/status` | 15 | — | 5 | — | 0 |
| `/v1/tracks/:id` | 5 | 1/5 (20.0%) | 4 | — | 0 |
| `/v1/usage` | 41 | — | 0 | — | 0 |
| `queue` | 3 | 1/3 (33.3%) | 4 | — | 0 |
| `scheduled` | 6 | — | 9 | 19 / 29 | 2 |
| `unmatched` | 29 | — | 0 | — | — |

## R2 and monthly cost

| UTC usage day | Daily inventory bytes (objects) | Ledger bytes written | Ledger Class A / B | Provider Class A / B |
|---|---:|---:|---:|---:|
| Dec 3 | 48,632,596 (2) | 48,632,596 | 13 / 1 | 16 / 8 |
| Dec 4 | 250,551,974 (12) | 201,919,378 | 51 / 17 | 63 / 36 |
| Dec 5 through 05:10 | Pending | Pending | Pending | 34 / 42 |

Daily inventory is taken after the usage day closes. Cloudflare R2 Analytics
also showed a Dec 5 partial-day peak sample of **250,551,981 bytes (13 objects)**.
The Dec 5 route window recorded **77,601,560 bytes written and 21 Class A /
5 Class B** in queue activity. The provider totals cover the whole bucket and
include management calls and inventory reads. The Dec 4 ledger and inventory
matched across `r2_daily_usage`, `daily_cost` and Analytics Engine readback.

At Dec 4's rates, a 30-day month would use about **50,580 Worker invocations,
589,000 CPU ms, 0.251 GB-month of R2 Standard storage** at a constant inventory,
and **1,890 Class A / 1,080 Class B operations**. Applying published per-unit
rates before allowances and R2 rounding gives **about $0.04/month** in Workers
and R2 usage. If the shared account has that much allowance left, the projected
incremental Workers and R2 charge is **$0/month**. The Workers Paid base is
**$5/month per account**. This estimate covers production Workers and R2 only
and excludes storage growth, shared services and launch traffic.
[Workers pricing](https://developers.cloudflare.com/workers/platform/pricing/) ·
[R2 pricing](https://developers.cloudflare.com/r2/pricing/)

The measured traffic does not support a TTL change before launch. The largest
cache samples were 37 lookups for match and 33 for search, and the window includes
several release checks. The counters provide hit and miss counts without
identifying misses due to expiration. The Dec 10 pass can use full-day reports
with launch traffic and compare match and search first.

Source and reproduction details are in [Daily cost metrics](06_cost-metrics.md).
For the partial window, use the same `cost.*` aggregation by route and the
`cpu_time_ms` trace percentiles over the stated timestamps. Provider totals are
from the production script in `workersInvocationsAdaptive` and the production
bucket in `r2OperationsAdaptiveGroups` and `r2StorageAdaptiveGroups`.
