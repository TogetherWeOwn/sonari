# Fixture load test

Dispatch the [Fixture load test](../.github/workflows/load-test.yml) workflow on
`main`. It builds the exact dispatch commit, creates a fresh workers.dev site,
runs the load, and uploads a JSON report and inventory readback. The cleanup step
runs after success or failure. The daily test-site sweep also covers interrupted
runs.

The telemetry queries use `LOAD_OBSERVABILITY_TOKEN`, an account-scoped Workers
Observability Read token in the `test-sites` GitHub environment. The runner
falls back to the deploy token when the deploy token has that permission.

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
records batch size and pacing retries, and session telemetry counts fixture
logins and KV write errors. The synthetic session is warmed before the job load.
