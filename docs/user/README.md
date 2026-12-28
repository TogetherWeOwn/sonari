# Sonari API guide

Sonari is a private catalog and download API. You need an API key from the owner.

## Quickstart

```sh
curl -H "Authorization: Bearer $KEY" "https://<host>/v1/search?q=nina%20simone"
```

- `GET /health` answers without a key and reports the deployed commit.
- `GET /v1/openapi.json` returns the full contract: every route, the access it needs (`x-access`) and the `x-error-codes` catalog.
- `GET /v1/keys/self` shows your key's limits and today's usage.

## Errors and limits

- Branch on `error.code`. Quote `error.request_id` or the `X-Request-Id` header when you ask for help.
- The limit is 60 requests per key per minute at each Cloudflare location. 429 and 503 responses carry `Retry-After` in seconds; retry only when the error's `retryable` flag is true.
- An unknown path answers 404 to a key with the `catalog` scope and 401 to any other request.

## Download jobs

Keys with the `download` scope can create track, album or playlist jobs with `POST /v1/jobs`, follow them with `GET /v1/jobs/{id}`, and fetch finished files from `GET /v1/jobs/{id}/files`.

### Limit how many downloads you run

If the reply to `POST /v1/jobs` is lost, you cannot tell whether a job runs. An empty job list does not prove that none does, because the request can still arrive or wait inside Sonari. Closing the connection does not stop a request that Sonari has accepted. Use a start when you must not run more than a fixed number of jobs:

1. Send `POST /v1/starts`. Save the `id` from the 201 reply together with your slot, and [keep a record](#keep-a-record-of-every-request) of every request. If the reply is 404, this server has no starts. Use `POST /v1/jobs` and keep the slot when a reply is lost.
2. Send the job request to `POST /v1/starts/{id}`. The body and the replies are the same as for `POST /v1/jobs`. You can send the same body again, and you get the same job.
3. When the job ends or a reply is lost, send `DELETE /v1/starts/{id}`. This request refuses every later attempt to use the ID. It does not cancel a job.
4. Free the slot only on `{"state":"closed"}`. The job has ended, takes no more audio, and cannot be retried. On `{"state":"running"}`, ask again later. A job that was cancelled or retried can stay `running` for up to 20 minutes after that.

Keep the slot on every other reply. A 404 means that Sonari does not know the ID, and it proves nothing about the job. A 503 means that you must ask again.

Close every start within 30 days after you opened it or started its job. After that Sonari deletes it, and it answers 404 for good. A restore of Sonari's storage can lose a start too. The slot of a lost start stays held. No waiting time, new key or empty job list frees it.

Only the key that opened a start can create its job. After you replace a key, the new key can close the old key's starts if it has the same label. If the label of a key changes, closing its earlier starts answers 404, but the key can still use them. Keep those slots until the key has its old label again and the starts answer `closed`. To download the same album again, open a new start.

Before you send your first job request, ask the owner to set `max_jobs_in_flight` of your key to your limit, and check the value with `GET /v1/keys/self`. Sonari then refuses a new job or retry while that many of your jobs are queued or running, also when the request arrives late. Each request keeps the value that was deployed when Sonari accepted it, so a later change does not apply to a request that is already waiting inside Sonari. This does not replace the slots. It does not count a job that was cancelled or failed while its audio still downloads, a job that has been open for more than 12 hours, or a live job.

### If your key needs starts

The owner can require starts for one service. Its `POST /v1/jobs` then answers 409 `start_required`, and a retry of a job without a start answers 409 `job_not_retryable`. Sonari also checks your limit again when it saves a job, so a lower limit reaches requests that are already waiting. Every job of yours that can still run counts, also a live, cancelled or old one. `GET /v1/keys/self` shows where you are:

| Field | Meaning |
| --- | --- |
| `starts_required: true` | You need a start for every job |
| `jobs_without_start` | How many jobs of any account but the owner's were created without a start and can still run |
| `starts_required: true` without `jobs_without_start` | Sonari waits after a restore of its storage. Ask again after 20 minutes |
| `starts_ended: true` | You no longer need starts, and everything that needed them is over |
| None of the three | Nothing is known. Do not read this as an end |

A field that is missing is not a 0 or a no.

A restore that the owner announces ends your unfinished jobs with `failure_reason: "ledger_restored"` and closes your starts. They never run again, and a `closed` that you already have stays true. It also drops every callback that Sonari still has to send you, even for a job that had finished, and you cannot ask for it again. So read `GET /v1/jobs/{id}` of each job that you still wait for. A finished job keeps its status and files. For 20 minutes no start gets a job, which answers 429 `jobs_in_flight_limit`, and every `DELETE /v1/starts/{id}` answers `running`. After that, close your earlier starts and open a new one for each download that you still need. Never send the old request again.

### Keep a record of every request

A restore of Sonari's storage can undo answers that you already have. After that, only your own record can show which slots are free. Without a complete record, all your slots stay held for good.

Keep one record for all programs that share your limit:

1. Start the record before your first job request. Requests from an earlier program or key count too. If you start the record later, say so in the first entry. That record never counts as complete.
2. Before you send a request, add an entry with the next number and write it to disk. If you cannot save the entry, do not send the request.
3. When the reply arrives, save it with its time before you act on it. If no reply arrives, leave the entry without one. The request can still reach Sonari later.
4. Add a new entry each time you send a request, also when you send the same one again. Turn off automatic retries in your HTTP client, because they leave no entry.
5. Never change or delete an entry. If you lose entries or go back to an older copy, the record is no longer complete.

| Request | Save before you send it | Save from the reply |
| --- | --- | --- |
| Every request | Number, time, method and path with its ID, the `label` of your key | Time, HTTP status, `error.code` |
| `POST /v1/starts` | | `id` of the start |
| `POST /v1/starts/{id}` or `POST /v1/jobs` | The body | `id` of the job |
| `POST /v1/jobs/{id}/retry` | | `id` of the job |
| `DELETE /v1/starts/{id}` | | `state` |
| `GET /v1/jobs/{id}`, once a job from `POST /v1/jobs` is over, and again after each later 202 for that job | | `status` of the job |

In this example the reply to entry 2 was lost, and the `closed` answer to entry 3 settles it:

```json
{"at":"2026-12-22T09:59:00Z","begins":"before the first job request"}
{"n":1,"at":"2026-12-22T10:00:00Z","send":"POST /v1/starts","label":"player"}
{"n":1,"at":"2026-12-22T10:00:01Z","status":201,"start":"0190a1b2-0000-7000-8000-000000000001"}
{"n":2,"at":"2026-12-22T10:00:02Z","send":"POST /v1/starts/0190a1b2-0000-7000-8000-000000000001","label":"player","body":{"type":"album","id":"820001","quality":6}}
{"n":3,"at":"2026-12-22T10:30:00Z","send":"DELETE /v1/starts/0190a1b2-0000-7000-8000-000000000001","label":"player"}
{"n":3,"at":"2026-12-22T10:30:01Z","status":200,"state":"closed"}
```

A start can return a job that an earlier `POST /v1/jobs` request created. Its 202 counts as a later 202 for that job, so read the job again once it is over.

A job request has a definite reply only if it is 202, or a 4xx with an `error.code`. After a 5xx the job can have been saved, so treat it like a missing reply. If Sonari's storage is restored after you send a request and before its reply arrives, the reply is not definite either, whatever it says. A `closed` reply then does not free a slot. Save the reply all the same. Nothing can settle a `POST /v1/jobs` request without a definite reply, or such a retry of its job. After a restore, one of them keeps all your slots held, however old it is. A start can always be asked again.

When Sonari's storage is restored, stop and give your record to the operator. The operator adds the restore and every request and answer of the recovery, also each new `closed` and each start that the operator opens. A start without a `closed` answer that counts keeps its slot. Continue with that record only. An older copy would miss what the restore undid, and the next restore could then free a slot too early.

### Download the recordings you chose

An album ID alone cannot identify a previous track list. A recording can change while the album ID, UPC and track title stay the same.

1. When you choose the release, save the album ID, UPC and complete track list from `GET /v1/albums/{id}`. Keep each track's ID, ISRC, disc and track number.
2. Send every saved track ID in `track_ids`, even for the whole album. For example, send `{"type":"album","id":"820001","quality":6,"track_ids":["82011","82012"]}`. If a saved ID is missing from a complete listing, the job request returns `422 track_not_in_album`. Keep the request unresolved instead of retrying without the IDs.
3. Check the returned job, including a reused job. Wait for `done` and reject the release if `album_incomplete` is true. Compare the album ID and UPC, then check the track ID, available ISRC and file at each saved position. If you cannot verify the whole release, keep the existing files and leave the request unresolved.
