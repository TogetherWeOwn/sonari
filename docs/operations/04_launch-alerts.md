# Production launch alerts

A systemd user timer on the operations host reads Cloudflare every five minutes.
It uses only Cloudflare telemetry APIs. Production runs use the Worker hostname
and queue names in the reviewed Wrangler configuration.

| Signal | Source | Breach threshold |
| --- | --- | --- |
| HTTP 5xx | Zone GraphQL edge status counts for the production hostname, including Cloudflare-generated 5xx. | At least 3 responses and at least 5% of all requests in the window. |
| Dead-letter depth | Queues REST point-in-time backlog count. | At least 1 message. |
| Oldest queued message | Queues REST oldest message timestamp, the oldest of the jobs queue and the copy and two live queues in front of it. | At least 600 seconds. |
| Store sign-in rejected | Workers Logs entries whose `error` is `session_expired`: the hourly keep-alive, a request or a track transfer. | At least 1 entry. |
| Per-key HTTP 429 | Workers Logs status 429 grouped by configured key label. | At least 20 for any one key in the window. |

HTTP metrics use a 15-minute window ending two minutes before the check to give
telemetry time to arrive. Edge analytics are adaptive counts covering direct
requests, Worker fetches and Cloudflare-to-Cloudflare requests to the hostname.
The minimum
5xx count filters isolated failures during quiet periods. Ten minutes leaves
room for paced queue transfers while surfacing a stalled backlog. Twenty 429s
for a single key flags repeated throttling beyond a small burst. Thresholds
are inclusive and defined in [the checker](../../ops/launch-alerts/check.py).

## Read and alert

The current production record is
`progress/evidence/son-launch-alerts/status.json` in the same operations
evidence tree as the [smoke canary](05_smoke-canary.md). From n8n it is
`/home/node/progress/evidence/son-launch-alerts/status.json`. The timer writes
the same JSON as one journal line. Use `event = launch_alerts` and
`scheduled_at_ms` to identify the record, `version` to identify the checker
commit and `ok` for overall status. A record older than 15 minutes indicates a
stale check. An empty HTTP window has a null rate. An empty jobs queue has an
oldest age of zero. An unavailable measurement is null and has a reason in
`errors`, so a collection failure cannot pass as a clean run.

The checker appends one open entry per hostname to `progress/sonari.blockers.md`
when a measurement breaches. The existing n8n Lead tick reads that entry and
wakes the lead under its normal cooldown. Known breaches still alert when a
different measurement is unavailable. A clean run resolves the entry and re-arms
the alert, including when a lead has already acknowledged it. A collection
failure alone writes status and returns exit code 2 for the journal. Configured
key labels are the only key identifiers in the report.

## Install or roll back

On the operations host, extract `ops/launch-alerts` and
`workers/api/wrangler.toml` from the exact reviewed commit to a versioned
directory under `~/.local/share/catalog-launch-alerts/`. Point the
`current` symlink at that directory. Create
`~/t3-handoff/progress/evidence/son-launch-alerts/` and set these values in
`~/.config/catalog-launch-alerts.env`.

| Variable | Value |
| --- | --- |
| `CATALOG_ALERT_ACCOUNT_ID` | Cloudflare account ID. |
| `CATALOG_ALERT_ZONE_ID` | Cloudflare zone ID for the production custom domain. |
| `CATALOG_ALERT_ANALYTICS_FILE` | Absolute path to a token file with Zone Analytics Read and Queues Read on the target zone and account. |
| `CATALOG_ALERT_LOGS_FILE` | Absolute path to a Workers Observability Read token file for the account. |
| `CATALOG_ALERT_REVISION` | Full commit SHA of the installed checker. |

Each token file stores `CLOUDFLARE_API_TOKEN` and should be readable only by
the operations user. Install the two unit files in `~/.config/systemd/user/`,
run `systemctl --user daemon-reload` and
`systemctl --user enable --now catalog-launch-alerts.timer`. Check the next
timer run in `journalctl --user -u catalog-launch-alerts.service`. Disable
the timer with `systemctl --user disable --now catalog-launch-alerts.timer`
to stop collection. To restore an earlier checker, restore its `current`
symlink, revision and unit files before re-enabling the timer.

For isolated proof, pass `--test-site` with the full keyed workers.dev
hostname and use a separate output filename. Workers Logs supplies the HTTP
status totals on workers.dev. Publish one synthetic message directly to the
disposable dead-letter queue, run the checker and verify the Lead tick
entry and wake. Clear the synthetic message, verify recovery and delete the
test site through the standard sweep.
