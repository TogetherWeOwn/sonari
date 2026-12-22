# Daily cost metrics

The Worker emits a single `daily_cost` record at 01:00 UTC and writes a summary
and one point per observed route to Analytics Engine. The report covers the
preceding UTC day. Inventory is a snapshot taken during the report. The first
report after deployment can cover a partial day of request activity.

Run `python3 scripts/cost-readback.py --days 7` with
`CLOUDFLARE_ACCOUNT_ID` and an account-scoped `CLOUDFLARE_API_TOKEN` with
**Account Analytics Read**. The script prints one JSON record per completed
UTC day, with explicit missing days. It selects the latest report for a day
when the cron is retried.

| Metric | Measurement |
|---|---|
| Invocations and upstream calls | Completed route, queue, and scheduled activity records. Calls count Worker-initiated external fetch attempts, including retries. Callback delivery and the collector's own analytics queries are excluded. |
| Background upstream calls | `background_upstream_calls` counts fetch attempts made during catalog cache revalidation and attributes them to the initiating route. Add it to `upstream_calls` for the route's total. Older readbacks show null for this field. Coverage starts when the Worker first logs revalidations with their routes. |
| Cache hit ratio | Usable catalog Cache API responses divided by catalog lookups. For the queue, lookups of kept audio and covers in R2. A route without lookups has a null ratio. A reply built from a store answer that Sonari already holds counts as a miss and adds no upstream call. |
| CPU ms p50 and p95 | Cloudflare Workers trace CPU, grouped by the route's path pattern or invocation type. A pattern such as `/v1/keys/:id` leaves out fixed routes such as `/v1/keys/self`. Production traces sample 5%. See `cpu_samples` before using a percentile and expect nulls on quiet routes. Unmatched URLs have no route percentile. |
| R2 Class A/B and bytes written | The existing R2 ledger supplies bucket totals. Route counters attribute job-file reads to the file route and upload and cover-cache activity to the queue, including work a new job starts from an alarm. Inventory scans, scheduled smoke canary checks, the file check when a new job matches an existing one, and reads a live stream makes after its reply has started contribute only to bucket totals. When a client closes a live stream early, those reads are left out of both. |
| Stored bytes and objects | Complete bucket inventory at report time. The `daily_cost` log also groups these totals under `r2.prefixes` for `tmp/`, `cache/`, `jobs/`, and `other`. An interrupted scan leaves the totals and prefixes null. |
| Retained audio watch | `r2.retained_bytes` is the `audio/` prefix total from the same inventory (the `prefixes` entry for `audio/` shows it). `r2.retained_growth_bytes` is its change from the previous UTC day's report, kept in the job ledger, and can be negative. `r2.days_to_8gb` is the days left until 8 GB (decimal) at that growth, to one decimal, zero once reached. Growth is null until a previous day's snapshot exists, and days is null while the bytes are not growing, except that days is 0 once 8 GB is reached. An interrupted scan leaves all three null and records no snapshot. This only reports; nothing is deleted. |

`routes_complete` indicates whether the activity aggregation succeeded.
Unavailable telemetry is represented as null or a missing report. A successful
CPU query with no samples reports zero samples and null percentiles.

`COST_ANALYTICS_TOKEN` is a production deployment secret with **Workers
Observability Read** on the Worker account. Only the scheduled collector uses it.
Test sites emit the underlying activity logs and have no collector cron.
Invocation logs stay disabled. Route templates and numeric aggregates are the
only request-derived fields in the report.
