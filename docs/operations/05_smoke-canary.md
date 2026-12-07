# Production smoke canary

The Worker runs the canary at minutes 07, 22, 37 and 52 UTC. It checks the health response, rejection of a generated bad key, catalog search parsing and normalization with a fixed response, a completed job read from the ledger, and signature verification followed by an R2 HEAD for a synthetic object. The probes run inside the Worker and use its KV, Durable Object and R2 bindings. The protected deploy separately checks the public health endpoint.

The protected deploy calls the owner-only `POST /v1/ops/smoke-canary` on staging and production. On first use it seeds the fixture job, the seven-byte `canary/probe.txt` object and a randomly generated dedicated key. Later calls check what is already stored. The fixture job has a reserved ID outside the public job-ID format and no pending work. The key stays in the credentials KV entry `smoke_canary_key` and has no API scopes. The canary probes never call the upstream catalog or submit jobs.

## Read and alert

Query Cloudflare Workers Logs for the production script in [wrangler.toml](../../workers/api/wrangler.toml) and the structured field `event = smoke_canary`. Use `scheduled_at_ms` to identify distinct scheduled runs. A null value identifies a deployment check. Each entry contains the deployed `version`, overall `ok` and `duration_ms`, and the same result and latency for each check. Local checks can round to zero milliseconds.

Use the same filter in the reconcile or n8n watcher. Alert on `ok = false` for any scheduled run, or on a gap of more than 30 minutes since the last scheduled run. Failed runs also log at error level. The first three distinct scheduled slots on a release should all report `ok = true`. Fixture checks, production ingress and deploy health are reported by the protected release job.

## Revoke or rotate the key

Set `smoke_canary_key` to `revoked` in the production credentials KV namespace. Once the value propagates, the next run reports `canary_key_unavailable`. The provisioner preserves that value and the canary release check fails until a fresh key is installed. To rotate the key or restore a missing fixture, delete the KV entry through the release gate and run the protected deployment. The owner-only provisioner installs a fresh random key and re-seeds the fixed fixtures.
