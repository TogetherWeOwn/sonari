# Fixture load test

## Credential refresh contract

From the repository root, build the normal Worker and run the contract with
Node.js 22 or later. Miniflare uses the pinned workerd binary to run separate
Worker isolates against one ledger and KV namespace. The test substitutes
synthetic upstream responses and counts bundle fetches and session logins
after concurrent HTTP 401s. It forces two failed session KV writes and verifies
that the coordinator serves the refreshed session and later publishes it without
another login. It also restarts the coordinator with an older KV bundle and
verifies that it defers a duplicate refresh and reuses the expired session result.

```sh
(cd workers/api && RUSTUP_TOOLCHAIN=stable worker-build --release . -- --locked)
fixture_deps=$(mktemp -d)
npm install --prefix "$fixture_deps" --no-audit --no-fund miniflare@4.20260730.0 workerd@1.20261201.1
MINIFLARE_WORKERD_PATH="$fixture_deps/node_modules/.bin/workerd" \
MINIFLARE_MODULE="$fixture_deps/node_modules/miniflare/dist/src/index.js" \
  node --test workers/api/refresh-contract.mjs
```

## Cloudflare load test

Dispatch the [Fixture load test](../../.github/workflows/load-test.yml) workflow on
`main`. It builds the exact dispatch commit, creates a fresh workers.dev site,
runs the load, and uploads a JSON report and inventory readback. The cleanup step
runs after success or failure. The daily test-site sweep also covers interrupted
runs.

The telemetry queries use `LOAD_OBSERVABILITY_TOKEN`, an account-scoped Workers
Observability Read token in the `test-sites` GitHub environment. If it is unset,
the runner uses the deploy token, which then needs Workers Observability Read.

The fixture build generates synthetic catalog, session, and FLAC replies at
the Worker fetch boundary. It uses three disposable API keys with job caps of
2, 1, and 1. The fixture build allows both synthetic service keys to download
and bypasses the shared upstream pacing clock. The test exercises the existing
job admission, queue transfer pacing, request-rate binding, KV session cache and
private R2 paths with real Cloudflare bindings. The results describe synthetic
three-track albums and exclude the upstream provider's latency and capacity.

The runner first sends a bounded series of hot-key requests over one HTTPS
connection. It checks for a request-rate 429 with `Retry-After: 60`, then checks
that a second key gets a 200 on the same connection. It records the Cloudflare
location counts so the rate result can be interpreted in the context of that
edge's approximate limit.

After the rate window clears, the runner seeds the synthetic session in the
fresh KV namespace, sends 54 simultaneous search and match requests, and waits
for that rate window to clear before submitting 20 concurrent album requests.
Across five waves it requires 20 successful albums and 60 stored tracks,
checking per-key quota responses and job lifetimes. It fires concurrent status
polls, lists the files, and issues 60 signed file HEADs. The job quota checks
require exact admission caps and a distinct `jobs_in_flight_limit` 429.

The telemetry report gives Cloudflare CPU for public HTTP requests and queue
invocations. Client wall time includes network and queue waits. Queue telemetry
records batch size, transfer timing, and pacing retries. A run can drain the
backlog serially without pacing retries when Cloudflare spaces the deliveries.
Session telemetry counts fixture logins and KV write errors. The synthetic session
is warmed before the job load.
The overall runner duration includes the rate probe and three 61-second waits
for rate windows to clear.

## Playback session rehearsal

Qobuz documents that two devices using the same login can block streaming.
The response codes for the file-URL API and CDN used by download jobs still
need live confirmation. The rehearsal uses explicit synthetic conflict and
revocation replies at both boundaries. Plain CDN authorization failures retain
their ordinary file-error handling. A CDN revocation triggers a delayed retry
with a new signed URL. Only a token rejection on the signing API can trigger
session renewal. An explicit playback conflict also defers other transfers on
the account for the retry interval.
[Qobuz support](https://help.qobuz.com/en/articles/10187-can-duo-family-members-listen-to-music-at-the-same-time)

In `workers/api`, build the artifact with
`RUSTUP_TOOLCHAIN=stable worker-build --release . -- --features load-fixtures --locked`.
Set `TEST_SITE_SHA` to its full commit SHA and use the test-site Cloudflare
credentials and `WORKERS_DEV_SUBDOMAIN`. From the repository root, run
`python3 .github/scripts/deploy-worker.py test-site-coexistence coexist1` with
a fresh `coexist` key. The script deploys with generated credentials, exercises
the queue and private R2, and verifies cleanup after the rehearsal.

## December 5, 2026 measurements

The original Actions run and its unchanged retry both completed the album
workload and failed to observe a request-rate 429 on fresh connections. The
retest used the same fixture Worker package and the updated client. Cloudflare
applies the request limit per location and synchronizes counts in the
background. [Original run](https://github.com/TogetherWeOwn/sonari/actions/runs/47482161756) · [Unchanged retry](https://github.com/TogetherWeOwn/sonari/actions/runs/47483513254) · [Rate limit behavior](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/#accuracy)

The corrected workflow passed on main at
`59bd303f7df673049ebc7ceb03260f68da8f2e01`. The first attempt completed the
workload and received HTTP 403 when reading Workers Observability. The second
attempt collected telemetry and finished the workload in 354.90 seconds,
including the cooldowns. Both attempts removed their Worker, credential KV
namespace, both queues and private R2 bucket. Each cleanup inventory reported
zero resources remaining. [First attempt](https://github.com/TogetherWeOwn/sonari/actions/runs/47486885809/attempts/1) · [Passing attempt and artifacts](https://github.com/TogetherWeOwn/sonari/actions/runs/47486885809/attempts/2)

| Workload | Result | Wall time p50 / p95 |
| --- | --- | ---: |
| 54 simultaneous catalog requests, 27 search and 27 match | 54 HTTP 200 | 120.25 / 173.43 ms |
| Album jobs across five waves | 20 complete, 60 tracks stored | 20.90 / 30.60 s |
| 60 simultaneous signed file HEADs | 60 HTTP 200, cross-key HEAD HTTP 403 | 134.41 / 192.62 ms |

The first wave submitted 20 album requests simultaneously. Four were admitted
and 16 returned `jobs_in_flight_limit` 429s. Across all five waves, 48
submissions produced 20 admissions and 28 job-cap 429s.

| Key | Peak active jobs | Accepted albums | Job-cap 429s |
| --- | ---: | ---: | ---: |
| `owner` | 2 | 10 | 12 |
| `load-a` | 1 | 5 | 8 |
| `load-b` | 1 | 5 | 8 |

Over one connection at IAD, the hot key received 61 HTTP 200s and then
`rate_limit_exceeded` with `Retry-After: 60`. The control key received HTTP 200
on the same connection.

The first status burst returned 18 queued snapshots. The single consumer
received 162 single-message batches. The transfer pacing check deferred work
102 times before all 60 tracks completed. The minimum estimated gap between
transfer starts was 2.008 seconds, with zero observed overlaps. The active
session produced one synthetic login and zero session-cache write errors.

| Cloudflare CPU sample | Samples | p50 | p95 |
| --- | ---: | ---: | ---: |
| Public HTTP fetch | 296 | 2 ms | 24 ms |
| Queue invocation, including pacing retries | 162 | 1 ms | 8 ms |

### KV write limit

A scratch workers.dev Worker with a fresh KV namespace wrote distinct values to
the same key through the runtime binding. Twelve successive calls took 690 ms.
Eleven writes succeeded and the twelfth threw a KV 429. In the same deployment,
one invocation completed an initial write and eight parallel overwrites to
another key in 56 ms. A control key write and a write after a two-second gap also
succeeded. Cloudflare documents one write per second to the same key. The
accepted bursts show that rejection alone cannot serialize concurrent writes.
Cleanup reported zero remaining resources for the scratch site and namespace.
[Workers KV write limits](https://developers.cloudflare.com/kv/api/write-key-value-pairs/#limits-to-kv-writes-to-the-same-key)
