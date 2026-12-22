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

While the routes are gone, `/v1/starts` answers 404. A caller that waits for `closed` keeps its slot until you roll forward.

## Restore the job ledger's storage

Sonari has no route that restores storage. Treat a restore as an incident, because the ledger then forgets every answer it gave after the restore point:

- A start that was closed can be open again, so a late copy of its request would create a job.
- A job that had ended for good can run again or accept a late retry.
- A start whose job is still downloading can be open again without that job, so `closed` is wrong until that download ends.
- A start that was opened after the restore point answers 404, and a job that it joined can still run.

A 404 never frees a slot, however long you wait. Sonari checks the label when a key closes a start, but it checks the key itself when a start is used. A key whose label changed gets 404 for its own start and can still use that start.

Reconcile the callers in this order:

1. Stop every caller that starts downloads. On each of its hosts, check that no process of it runs and no connection to Sonari is open. Blocking a key does not stop a request that Sonari has already let in, but closing its connection does.
2. List every start that holds a slot and every start that was closed since the restore point. For each one, save the ID and the label that its key had when it was opened. Every start on this list holds a slot until step 7 frees it.
3. Block the callers' keys, so that no late request can start or retry a job. In `KEY_POLICIES`, replace the `key_sha256` of each saved label with the hash of a new reconciliation key and deploy it ([key rotation](./08_key-rotation.md)). Use the saved label even if it was renamed since, and leave the old key in no other entry. Sonari gives download rights to one service key at a time. If the list has several labels, deploy one reconciliation key at a time and do steps 6 and 7 for its label. If the owner key opened starts, rotate it and revoke the previous key.
4. Restore the storage of the `ledger` object only. The `credential-registry` object holds the key revocations, and restoring it makes revoked keys work again. Then check that `GET /v1/keys/self` answers 401 for every key that opened a listed start.
5. Wait 20 minutes. Audio that began before the restore can run that long, and the restored ledger may not know about it.
6. Send `DELETE /v1/starts/{id}` for every start on the list. Use the reconciliation key of its saved label. That key can close these starts but cannot use them.
7. Free a slot only when its start answers `closed`. That answer is final again. Keep the slot on every other answer:

   | Answer | What to do |
   | --- | --- |
   | `running`, 429 or 5xx | Ask again later |
   | 401 or 403 | Use the reconciliation key |
   | 404, and `POST /v1/starts` also answers 404 | This build has no start routes. Deploy one that has them, then ask again |
   | 404, but `POST /v1/starts` answers 201 | Check that the key has the saved label. If it does, the restored ledger has lost the start or its job. Follow [Slots that never close](#slots-that-never-close) |

8. If every start on a complete list is closed, put the old keys back and start the callers again. A rotated owner key stays replaced. Jobs that were created after the restore point are gone, so request them again with new starts. Callbacks that came due while a key was blocked have failed. Send them again with `POST /v1/jobs/{id}/callback/redeliver`.

### Slots that never close

No answer can free the slot of a start that the restored ledger has lost. The same applies if you cannot list every start that was closed since the restore point, because a late request can still use a start that you missed. If the list is incomplete, every slot of that caller stays held.

Free such a slot only when you have read that every job of the old key has ended, and that no job was admitted after that reading. Nothing else proves it:

- Waiting is no proof. Only a scheduled check ends a job that is stuck. A check that never ran logs nothing, and a job that still waits can start a download at any age.
- A 401 for the old key is no proof. It says nothing about jobs and requests that Sonari let in before.
- `jobs_in_flight` is no proof. It leaves out live jobs and jobs older than 12 hours.
- An empty job list of another key is no proof. A key sees only its own jobs.

First free every start that does answer `closed`. Then do this for each old key while the callers are still stopped:

1. Repeat the check in step 1 above. No caller may have a process or a connection to Sonari.
2. Put the old key back in place of the reconciliation key and deploy it.
3. With the old key, read these in this order:
   1. `GET /v1/usage?from=<today>`, with today's UTC date. Save the date and `jobs_started`.
   2. `GET /v1/jobs?limit=100`. Follow `next_cursor` to the last page. Do not filter by status. A job can go from `running` back to `queued` between two filtered lists, and then neither shows it.

   If a job is `queued` or `running`, cancel it with `DELETE /v1/jobs/{id}` and read all of this again. Go on when no job on any page has one of these states.
4. Revoke the old key at once with `DELETE /v1/keys/{id}`, and leave its entry in `KEY_POLICIES`. Check that it gets 401. It must never come back.
5. Wait 20 minutes. A job that has ended can still take audio until its lease runs out.
6. With the owner key, read `GET /v1/usage?key=<label>&from=<saved date>` and add up `jobs_started` of all days. If the sum is the number that you saved, free the slots. If it is higher, a late request started another job, and you can no longer read whether that job has ended. Keep the slots.
7. Replace the old key with the reconciliation key and deploy it. The caller goes on with it as its new key. It cannot read the old key's jobs.

If you cannot complete a step, keep the slots. This is always the case for an owner key that was rotated, because it cannot come back and no other key can list its jobs.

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
