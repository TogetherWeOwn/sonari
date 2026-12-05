# Fixture load test

Dispatch the [Fixture load test](../.github/workflows/load-test.yml) workflow on
`main`. It builds the exact dispatch commit, creates a fresh workers.dev site,
runs the load, and uploads a JSON report and inventory readback. The cleanup step
runs after success or failure. The hourly test-site sweep also covers interrupted
runs.

The test-sites API token needs Workers Observability Read for the telemetry
queries. A separate account-scoped token can be supplied as
`LOAD_OBSERVABILITY_TOKEN` in the same GitHub environment.

The fixture build generates synthetic catalog, session, and FLAC replies at
the Worker fetch boundary. It uses three disposable API keys with job caps of
2, 1, and 1. The fixture build allows both synthetic service keys to download
and bypasses the shared upstream pacing clock. The test exercises the existing
job admission, queue transfer pacing, request-rate binding, KV session cache and
private R2 paths with real Cloudflare bindings. The results describe synthetic
three-track albums and exclude the upstream provider's latency and capacity.

The runner seeds the synthetic session in the fresh KV namespace, sends 54
simultaneous search and match requests, and waits for the request-rate window
to clear before submitting 20 concurrent albums in its first job wave.
Across five waves it requires 20 successful albums and 60 stored tracks,
checking per-key quota responses and job lifetimes. It fires concurrent status
polls, lists the files, and issues 60 signed file HEADs. A separate hot-key burst
checks request-rate 429s. The report distinguishes Cloudflare CPU from
client-observed wall time and records queue retries, batch sizes, and session
cache write errors. The test measures concurrent load with an active session.
