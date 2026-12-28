# Release runbook

How Sonari ships. A merge to `main` changes nothing in production. A maintainer starts each production deploy by hand; the versions below only name commits on `main`, and a version may name a commit that is not live yet.

## Deploying

Start a deploy of the head of `main` once its `Check` is green. Give the commit a `production-` tag of its own, then run the workflow on that tag:

```sh
tag=production-$(date -u +%Y%m%d-%H%M%S)
gh api 'repos/{owner}/{repo}/git/refs' -f ref="refs/tags/$tag" -f sha="$(gh api 'repos/{owner}/{repo}/commits/main' --jq .sha)"
gh workflow run deploy-production.yml --ref "$tag"
```

The `production` environment admits only `production-*` tags. GitHub turns away a job from any branch, so an old run of `main` that GitHub starts late cannot put an earlier version live.

Nothing else starts `.github/workflows/deploy-production.yml`. It first runs `.github/scripts/release-gate.sh`, which stops the run when `main` has moved on or its `Check` has not passed. Tag the new head and start again then; a rerun keeps the old commit. After that it packages the Worker, checks the key-policy pin, deploys to production, smoke-tests it and reads the effective key policies back, then posts the `deploy / production` commit status. Deploys run one at a time and a running one is never cancelled. One more run can wait; a newer one replaces it. The job fails after 15 minutes.

There is no staging, no reviewed-SHA variable and no approval step. Required checks and reviews happen on the pull request. Watch errors after a deploy, then fix forward. To roll back, merge a revert and deploy it the same way. The same commands redeploy `main` after a secret or variable change.

To try a change on Cloudflare before merging, label the pull request `preview`. `deploy-preview.yml` deploys a disposable `workers.dev` site keyed `pr<number>` and updates it on every push; removing the label or closing the pull request deletes it (`preview-cleanup.yml`, with the daily sweep as the retry). See [development](00_development.md#test-sites).

## Rollback-safe migrations

The old code keeps running until the new version is live, so a state change must work for the code before and after it. Expand first (add a nullable column or a column with a default, a new table, a new Durable Object class), stop using the old shape in a later release, and only then contract. The `Migrations` job in `Check` rejects the destructive lines that `.github/scripts/migration_check.py` lists. A reviewed contract step carries a `rollback-safe: <why nothing reads it any more>` comment on the line or the line above.

## Oldest safe rollback for ended jobs

A `job-ended:<job id>` row in the job ledger means that a caller was told the job never runs again, and may have given its slot to other work. `DELETE /v1/starts/{id}` writes the row when it answers `closed`. The ledger refuses to retry a job that has this row.

Never roll back past the commit that added the check:

```sh
git log --reverse --format='%h %s' -S'job-ended:' -- workers/api/src/jobs/ledger.rs | head -1
```

An older build ignores the rows and `POST /v1/jobs/{id}/retry` reopens those jobs. To remove the start routes, revert the commit that added them and keep the check. The rows stay in place, so they still apply after a roll forward.

While the routes are gone, `/v1/starts` answers 404. A caller that waits for `closed` keeps its slot until you roll forward. Do that before the start is 30 days old. After that the cleanup deletes it, and the slot stays held for good.

## Require starts for one service

Two plain settings let a restored ledger and its caller agree again. Without them nothing changes. Both go under `[vars]` in `wrangler.toml`. A merge sets neither, only the [deploy](#deploying) after it does.

| Setting | Value |
| --- | --- |
| `STARTS_ONLY` | The label of the one service that needs a start for every job. The service is NNTune here |
| `LEDGER_RESTORE` | Any text that was never used before. A new value tells the ledger that its storage goes back to an earlier time |

A restore cannot undo a deployed setting. The ledger compares `LEDGER_RESTORE` with the last value in its own storage. When they differ, it [ends the service's earlier work](#what-a-new-restore-value-ends) before it does anything else. Requests, alarms, the cron and queue messages all pass this check. Once a ledger has read one of the two settings, it also reads the limit of every service again when it saves a job. A key that was renamed, removed or marked `revoked` in `KEY_POLICIES` meanwhile gets none. This does not cover `DELETE /v1/keys/{id}`: a create or retry that Sonari had accepted before it still starts, and no slot is lost.

To switch it on:

1. Turn fulfilment off in NNTune. Set `max_jobs_in_flight` of its key to NNTune's own limit.
2. Deploy `STARTS_ONLY` and a first `LEDGER_RESTORE` value together. Without that first value, nothing shows a restore to a time before the settings.
3. `GET /v1/keys/self` with NNTune's key says `starts_required: true` at once, and `jobs_without_start: 0` after 20 minutes. Turn fulfilment on then.

### What a new restore value ends

Every new value does this, also without a restore, and nothing undoes it:

| | Effect |
| --- | --- |
| Unfinished jobs of the service | They end as `ledger_restored` and never run again. What was downloaded of them is lost. Whoever still waits needs a new job |
| Starts of the service | All are closed |
| Callbacks to the service that are still to be sent | They are dropped, **also those of finished jobs**, and cannot be sent again. To keep them, wait until no job of the service has a `pending` callback |
| Finished jobs of the service | Their status and files stay |
| Audio of the service that is already open | It can go on for up to 20 minutes. The service gets no new job for that time |
| The owner's jobs, callbacks and downloads | They stay |

A value that arrives before the ledger has ever read `STARTS_ONLY`, like the first one, does this to every key except the owner's.

### Restore the ledger for that service

One engineer runs all of it, and nobody else deploys meanwhile. For the service in `STARTS_ONLY` it takes the place of steps 3 to 8 of the [general procedure](#restore-the-job-ledgers-storage). Every other caller still needs those.

1. Turn fulfilment off in NNTune and leave its cron on, because the cron closes the starts. Check it in NNTune itself: `/healthz` reports the commit of the deploy that turned it off, the log of that deploy says so, and a signed-out `GET /v1/me/track-requests` answers 404. A 401 means that it is still on. Nothing in Sonari shows this.
2. Until step 8, start only the deploys of this list, and merge nothing else to `main`. A deploy always takes the head of `main`, so it would put any other merge live too.
3. Deploy a new `LEDGER_RESTORE` value to all traffic at once, and keep `STARTS_ONLY`. Use a new one for every restore, also for a second try and for undoing one.
4. Within 20 minutes, `GET /v1/keys/self` with NNTune's key must say `starts_required: true` without `jobs_without_start`. Only the ledger itself can answer this, so it has read the value. If the count is there, do not restore. Find out why, and begin again with another value.
5. Restore the `ledger` object only, to a point before step 3, and let it start again. Sonari has no tool for this yet. The tool must run inside the object and refuse a point that is not older than the moment when the ledger first read the value. The restored storage would already know that value.
6. Ask as in step 4 again, at once. If there is a count, the ledger did not notice the restore, and work that was over may be running. Deploy another unused value immediately.
7. Add the restore to NNTune's record with [this statement](#the-line-for-nntune). Wait until `jobs_without_start` is back, which takes 20 minutes. It and `jobs_in_flight` must be 0, and NNTune's record must have no open start.
8. Turn fulfilment on, and allow other merges and deploys again. Members who still wait get new starts.

This has only been tried with a simulated restore. Cloudflare's point-in-time recovery does not run in local development. Try the tool on a disposable site first.

### Go back to a build without the settings

An older build ignores both settings. It would run what the ledger has ended or keeps from running, so deploy it only after the ledger says that the protection is over.

1. Turn fulfilment off in NNTune and leave its cron on, as in step 1 above. Keep it off until step 5.
2. Deploy without `STARTS_ONLY`, but with the same code and the same `LEDGER_RESTORE`.
3. Wait for two positive answers: `GET /v1/keys/self` with NNTune's key says `starts_ended: true`, and NNTune's record has no open start. This takes 20 minutes after the last job. `jobs_in_flight: 0`, an empty job list or a missing field is no answer. If `starts_required` stays for an hour while nothing runs and the record has no open start, the reply that opened a start was lost and nobody can name it. Deploy an unused `LEDGER_RESTORE` value, which ends everything as above, and wait again.
4. Merge the revert and deploy it. Check that no job of the service starts in the next hour.
5. To go forward again, switch it on as above with an unused value.

## Restore the job ledger's storage

Sonari has no route that restores storage. Treat a restore as an incident, because the ledger then forgets every answer it gave after the restore point:

- A start that was closed can be open again, so a late copy of its request would create a job.
- A job that had ended for good can run again or accept a late retry.
- A start whose job is still downloading can be open again without that job, so `closed` is wrong until that download ends.
- A start that was opened after the restore point answers 404 for good, and a job that it joined can still run. Restore to the latest point that you can, because each of these starts costs its caller a slot.

A 404 never frees a slot, however long you wait. Sonari checks the label when a key closes a start, but it checks the key itself when a start is used. A key whose label changed gets 404 for its own start and can still use that start.

Reconcile the callers in this order:

1. Stop every caller that starts downloads, so that it sends nothing new. This does not stop a request that Sonari has already accepted. Such a request can still start or retry a job after the caller is gone.
2. For each caller that limits how many downloads it runs, get its record and [check it](#check-a-callers-record). The check gives you a list of starts and tells you whether that list is complete. Every start on it holds a slot until step 7 frees it. If the list is incomplete, keep every slot of that caller, whatever step 7 answers.
3. Block the callers' keys, so that Sonari accepts no new request from them. In `KEY_POLICIES`, replace the `key_sha256` of each label in the records with the hash of a new reconciliation key and deploy it ([key rotation](./08_key-rotation.md)). Change only the policy and leave out `DELETE /v1/keys/{id}`. It blocks a key for good, and then step 8 cannot put the key back. Use the label from the record even if it was renamed since, and leave the old key in no other entry. Sonari gives download rights to one service key at a time. If the list has several labels, deploy one reconciliation key at a time and do steps 6 and 7 for its label. If the owner key opened starts, rotate it and revoke the previous key.
4. Restore the storage of the `ledger` object only. The `credential-registry` object holds the key revocations, and restoring it makes revoked keys work again. Then check that `GET /v1/keys/self` answers 401 for every old key of these callers.
5. Wait 20 minutes. Audio that began before the restore can run that long, and the restored ledger may not know about it. The wait covers only this audio and frees no slot.
6. Send `DELETE /v1/starts/{id}` for every start on the list. Use the reconciliation key of its saved label. That key can close these starts but cannot use them. Add each request to the caller's record before you send it, and each answer with its time.
7. Free a slot only when its start is on a complete list and answers `closed`. That answer is final again, because the ledger itself now refuses the start and a retry of its job, also in a request that was accepted earlier. Keep the slot on every other answer:

   | Answer | What to do |
   | --- | --- |
   | `running`, 429 or 5xx | Ask again later |
   | 401 or 403 | Use the reconciliation key |
   | 404, and `POST /v1/starts` also answers 404 | This build has no start routes. Deploy one that has them, then ask again |
   | 404, but `POST /v1/starts` answers 201 | Check that the key has the saved label. If it does, the restored ledger has lost the start or its job. Keep the slot, see [Slots that never close](#slots-that-never-close) |

   With an answer of 201, that check has opened a start of its own. Add its request and answer to the caller's record, and send `DELETE /v1/starts/{id}` for it with the same key. This start holds a slot too until it answers `closed`. One check is enough until you deploy another build.

8. When every start on a complete list is closed or lost, give the caller its record, put the old key back and start the caller again. Its free slots are its limit minus one for each start in the record that has no `closed` answer that counts. These are the lost starts, and each start from a check in step 7 that is not closed yet. If the list is incomplete, never put the old key back and start no downloads for that caller. It can use the reconciliation key for other requests. A caller without a limit needs no list and can start again after step 5. A rotated owner key stays replaced. Jobs that were created after the restore point are gone, so request them again with new starts. Callbacks that came due while a key was blocked have failed. Send them again with `POST /v1/jobs/{id}/callback/redeliver`. Only the key that created a job can do that, so the callbacks of a rotated owner key cannot be sent again. Tell their receiver in another way.

If you have to restore again before step 8, start again at step 1 with the same records.

### Check a caller's record

Use only the [record that the caller kept](../user/README.md#keep-a-record-of-every-request). The ledger, the job list and the logs do not show a request that is still on its way.

1. Set the cutoff to one hour before the restore point, because the clocks of the caller and Sonari can differ. If a clock can be off by more, or you do not know the exact restore point, use the earliest cutoff that is possible.
2. Add the restore to the end of the record, in the record's own time format. NNTune needs [its own line](#the-line-for-nntune). For the record in the caller guide it is `{"at":"2026-12-22T13:00:00Z","restore":"2026-12-22T12:00:00Z","cutoff":"2026-12-22T11:00:00Z"}`. The restore can undo every `closed` answer and every job end above this entry that did not arrive before the cutoff. Such an answer never counts again, also not after a later restore. A `closed` answer or job end below this entry does not count either if its request is above it, because the restore can have undone it before it arrived. The same goes for an answer without a certain time.
3. List every start in the record that has no `closed` answer left that counts. This includes a start that was never used, one that an earlier recovery closed again, one that a check in step 7 opened, and one that an earlier restore lost. A later restore can make a lost start usable again. For each start, save the ID and the label that its key had when it was opened.
4. The list is complete only if the record proves all of this:
   - It goes back to the caller's first job request, also from an earlier program or key. No number is missing, no entries were lost, and it has every earlier restore of the ledger.
   - It has the opening and the label of every start.
   - Every request without a start has a definite reply, whatever its age. These are `POST /v1/jobs` and each retry of a job that no start in the record returned. A definite reply is 202, or a 4xx with an `error.code`. A 5xx is not one, because the job can have been saved. No reply is definite if the record has a restore between the request and the reply, not even a 202 or a 404. Sonari can save the job, lose it in the restore and then answer 404, and a later restore can bring the job back. A restore that comes after a definite reply does not undo it, because the request has arrived.
   - Every job of such a request was over before the cutoff. A `GET /v1/jobs/{id}` shows it if it was sent after the last 202 for that job and its answer still counts. The last 202 can also be the reply to a retry or to `POST /v1/starts/{id}`, because a start can return a job that already exists.

   If one of these is missing or uncertain, the list is incomplete.

### The line for NNTune

NNTune's record holds whole seconds since 1970. One line with a text time makes the whole record unreadable: NNTune then starts and closes nothing, and the record's triggers refuse to change or delete the line. Run this in the database of the record, not in NNTune's own, and change only the restore point:

```sql
BEGIN;
SELECT pg_advisory_xact_lock(hashtext('source_requests'));
INSERT INTO source_requests
SELECT max(seq) + 1, jsonb_build_object(
  'at', extract(epoch FROM now())::bigint,
  'restore', extract(epoch FROM point)::bigint,
  'cutoff', extract(epoch FROM point - interval '1 hour')::bigint)
FROM source_requests, (VALUES (timestamptz '2026-12-22T12:00:00Z')) AS ledger (point)
GROUP BY point;
COMMIT;
```

The insert must answer `INSERT 0 1`. The line that it adds has this form: `{"at":1797944400,"restore":1797940800,"cutoff":1797937200}`. `at` is when you add it, `restore` is the restore point, and `cutoff` is one hour earlier. NNTune then asks Sonari again about every start whose `closed` came at the cutoff or later, and opens none for 20 minutes.

### Slots that never close

Keep these slots held for good. Nothing in this guide frees them:

- The slot of a start that the restored ledger has lost. A later restore that brings the start back can end this, once the start answers `closed`. For the service in `STARTS_ONLY`, a new `LEDGER_RESTORE` value ends it too, also when you deploy it only after the restore: 20 minutes later every lost start answers `closed`.
- Every slot of a caller whose list is incomplete. A late request can use a start that you missed, or start or retry a job without one.

Only `closed` proves that a slot is free. Sonari checks the key when it accepts a request, and not again when the ledger saves the job. In between, the request can wait inside Sonari. The code sets no limit on that wait and nothing shows it. The job then runs without its caller. So none of these proves anything:

- The caller is stopped and its connections are closed.
- Its key is revoked or answers 401.
- Time has passed, with or without errors in the log.
- `GET /v1/jobs` lists no open job, or `jobs_in_flight` is 0.
- `jobs_started` has not changed. It rises only when the job is saved.

The caller loses this capacity for good:

| What the record shows | Slots that stay held |
| --- | --- |
| A start that was opened after the restore point | One each, until none is left. A caller with nothing running loses all of them if it opened that many starts |
| One request without a start and without a definite reply, however old | All |
| A job without a start that was not over before the cutoff, or was not read again after its last 202 | All |
| A missing entry, or a first job request from before the record | All |
| Another restore | The slots above, and those of the starts opened since its restore point |

Do not give the caller new slots in their place, because the old ones may still be in use. Getting them back needs a change to Sonari.

Held slots do not stop the restore itself. It runs every job again that was unfinished at the restore point. If the list is incomplete, a late request can add a job to these, so the caller can run over its limit until they end. Nobody can cancel them while the old key is blocked. If entries are missing, nobody knows how many late requests there are. Set `max_jobs_in_flight` of each such label to the caller's limit and deploy it before the caller sends its first job request. The ledger then refuses a late job on top of that many queued or running ones. Live jobs have a limit of their own, so this does not stop a late live job. Only for the service in `STARTS_ONLY`, live jobs count here too. Each request keeps the value that was deployed when Sonari accepted it. A value that you deploy later, for example during the recovery, does not stop a request that is already waiting.

## Releases

`.github/workflows/release.yml` deploys nothing.

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | A prerelease tagged `vX.Y.Z-nightly.YYYYMMDD.N` on `main`. Only when `main` has commits since the last nightly and the gap in `.github/scripts/check-nightly-release.cjs` has passed |
| stable | Manual `stable`, or push a `vX.Y.Z` tag | A release tagged `vX.Y.Z` on the commit of the latest published nightly |
| preview | Manual only | An untagged draft release for any branch |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. The version comes from the tag; the Worker reports its commit on `/health`.

## One-time setup

1. Environments `production` and `test-sites` hold the Worker secrets and the Cloudflare token (see the step `env` blocks in `deploy-production.yml` and `deploy-preview.yml` for the names). `production` admits only the tag pattern `production-*`, no branch, and has no reviewers or wait timer. `test-sites` admits `main` and `refs/pull/*/merge`. The token is static, so no OIDC federation is needed.
2. Repository variables: `CREDENTIALS_KV_ID`, `WORKERS_DEV_SUBDOMAIN` and `PRODUCTION_HOSTNAME`.
3. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.
4. If `KEY_POLICIES` changes, update `REVIEWED_KEY_POLICIES_SHA256` in the `production` environment first ([key rotation](./08_key-rotation.md)); the deploy fails before uploading when they disagree.
