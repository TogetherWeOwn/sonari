# Release runbook

How Sonari ships. Every merge to `main` deploys production by itself; releases only name versions of what is live.

## Deploying

`.github/workflows/deploy-production.yml` runs on every push to `main`: it packages the Worker, checks the key-policy pin, deploys to production, smoke-tests it and reads the effective key policies back, then posts the `deploy / production` commit status. Deploys run one at a time and are never cancelled; a newer merge queues behind the running one. The job fails after 15 minutes.

There is no staging, no reviewed-SHA variable and no approval step. Required checks and reviews happen on the pull request. Watch errors after a merge, then fix forward. To roll back, merge a revert: it deploys the same way. `gh workflow run deploy-production.yml --ref main` redeploys `main` after a secret or variable change.

To try a change on Cloudflare before merging, label the pull request `preview`. `deploy-preview.yml` deploys a disposable `workers.dev` site keyed `pr<number>` and updates it on every push; removing the label or closing the pull request deletes it (`preview-cleanup.yml`, with the daily sweep as the retry). See [development](00_development.md#test-sites).

## Rollback-safe migrations

A merge deploys immediately, so a state change must work for the code before and after it. Expand first (add a nullable column or a column with a default, a new table, a new Durable Object class), stop using the old shape in a later release, and only then contract. The `Migrations` job in `Check` rejects the destructive lines that `.github/scripts/migration_check.py` lists. A reviewed contract step carries a `rollback-safe: <why nothing reads it any more>` comment on the line or the line above.

## Oldest safe rollback for ended jobs

A `job-ended:<job id>` row in the job ledger means that a caller was told the job never runs again, and may have given its slot to other work. `DELETE /v1/starts/{id}` writes the row when it answers `closed`. The ledger refuses to retry a job that has this row.

Never roll back past the commit that added the check:

```sh
git log --reverse --format='%h %s' -S'job-ended:' -- workers/api/src/jobs/ledger.rs | head -1
```

An older build ignores the rows and `POST /v1/jobs/{id}/retry` reopens those jobs. To remove the start routes, revert the commit that added them and keep the check. The rows stay in place, so they still apply after a roll forward.

While the routes are gone, `/v1/starts` answers 404. A caller that waits for `closed` keeps its slot until you roll forward. Do that before the start is 30 days old. After that the cleanup deletes it, and the slot stays held for good.

## Restore the job ledger's storage

Sonari has no route that restores storage. Treat a restore as an incident, because the ledger then forgets every answer it gave after the restore point:

- A start that was closed can be open again, so a late copy of its request would create a job.
- A job that had ended for good can run again or accept a late retry.
- A start whose job is still downloading can be open again without that job, so `closed` is wrong until that download ends.
- A start that was opened after the restore point answers 404 for good, and a job that it joined can still run. Restore to the latest point that you can, because each of these starts costs its caller a slot.

A 404 never frees a slot, however long you wait. Sonari checks the label when a key closes a start, but it checks the key itself when a start is used. A key whose label changed gets 404 for its own start and can still use that start.

Reconcile the callers in this order:

1. Stop every caller that starts downloads, so that it sends nothing new. This does not stop a request that Sonari has already accepted. Such a request can still start or retry a job after the caller is gone.
2. For each caller that limits how many downloads it runs, list every start that holds a slot and every start that was closed since the restore point. For each start, save the ID and the label that its key had when it was opened. Every start on this list holds a slot until step 7 frees it.

   The list is complete only if it covers every job that the caller requested or retried since the restore point, and every job that was unfinished at that point. A job from `POST /v1/jobs` has no start, so the list cannot cover it. If the list is incomplete, keep every slot of that caller, whatever step 7 answers.
3. Block the callers' keys, so that Sonari accepts no new request from them. In `KEY_POLICIES`, replace the `key_sha256` of each saved label with the hash of a new reconciliation key and deploy it ([key rotation](./08_key-rotation.md)). Use the saved label even if it was renamed since, and leave the old key in no other entry. Sonari gives download rights to one service key at a time. If the list has several labels, deploy one reconciliation key at a time and do steps 6 and 7 for its label. If the owner key opened starts, rotate it and revoke the previous key.
4. Restore the storage of the `ledger` object only. The `credential-registry` object holds the key revocations, and restoring it makes revoked keys work again. Then check that `GET /v1/keys/self` answers 401 for every key that opened a listed start.
5. Wait 20 minutes. Audio that began before the restore can run that long, and the restored ledger may not know about it. The wait covers only this audio and frees no slot.
6. Send `DELETE /v1/starts/{id}` for every start on the list. Use the reconciliation key of its saved label. That key can close these starts but cannot use them.
7. Free a slot only when its start is on a complete list and answers `closed`. That answer is final again, because the ledger itself now refuses the start and a retry of its job, also in a request that was accepted earlier. Keep the slot on every other answer:

   | Answer | What to do |
   | --- | --- |
   | `running`, 429 or 5xx | Ask again later |
   | 401 or 403 | Use the reconciliation key |
   | 404, and `POST /v1/starts` also answers 404 | This build has no start routes. Deploy one that has them, then ask again |
   | 404, but `POST /v1/starts` answers 201 | Check that the key has the saved label. If it does, the restored ledger has lost the start or its job. Keep the slot for good, see [Slots that never close](#slots-that-never-close) |

8. When every start on a complete list is closed or lost, put the old key back and start the caller again. Its free slots are its limit minus one for each lost start. If the list is incomplete, never put the old key back and start no downloads for that caller. It can use the reconciliation key for other requests. A caller without a limit needs no list and can start again after step 5. A rotated owner key stays replaced. Jobs that were created after the restore point are gone, so request them again with new starts. Callbacks that came due while a key was blocked have failed. Send them again with `POST /v1/jobs/{id}/callback/redeliver`.

### Slots that never close

Keep these slots held for good. Nothing in this guide frees them:

- The slot of a start that the restored ledger has lost.
- Every slot of a caller whose list is incomplete. A late request can use a start that you missed, or start or retry a job without one.

Only `closed` proves that a slot is free. Sonari checks the key when it accepts a request, and not again when the ledger saves the job. In between, the request can wait inside Sonari. The code sets no limit on that wait and nothing shows it. The job then runs without its caller. So none of these proves anything:

- The caller is stopped and its connections are closed.
- Its key is revoked or answers 401.
- Time has passed, with or without errors in the log.
- `GET /v1/jobs` lists no open job, or `jobs_in_flight` is 0.
- `jobs_started` has not changed. It rises only when the job is saved.

The caller loses this capacity for good. Each lost start costs one slot, until none is left. An incomplete list costs all of them. Do not give the caller new slots in their place, because the old ones may still be in use. Getting them back needs a change to Sonari.

## Releases

`.github/workflows/release.yml` deploys nothing.

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | A prerelease tagged `vX.Y.Z-nightly.YYYYMMDD.N` on `main`. Only when `main` has commits since the last nightly and the gap in `.github/scripts/check-nightly-release.cjs` has passed |
| stable | Manual `stable`, or push a `vX.Y.Z` tag | A release tagged `vX.Y.Z` on the commit of the latest published nightly |
| preview | Manual only | An untagged draft release for any branch |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. The version comes from the tag; the Worker reports its commit on `/health`.

## One-time setup

1. Environments `production` and `test-sites` hold the Worker secrets and the Cloudflare token (see the step `env` blocks in `deploy-production.yml` and `deploy-preview.yml` for the names). `production` admits only `main` and has no reviewers or wait timer. `test-sites` admits `main` and `refs/pull/*/merge`. The token is static, so no OIDC federation is needed.
2. Repository variables: `CREDENTIALS_KV_ID`, `WORKERS_DEV_SUBDOMAIN` and `PRODUCTION_HOSTNAME`.
3. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.
4. If `KEY_POLICIES` changes, update `REVIEWED_KEY_POLICIES_SHA256` in the `production` environment first ([key rotation](./08_key-rotation.md)); the deploy fails before uploading when they disagree.
