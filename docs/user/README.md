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

1. Send `POST /v1/starts`. Save the `id` from the 201 reply together with your slot. If the reply is 404, this server has no starts. Use `POST /v1/jobs` and keep the slot when a reply is lost.
2. Send the job request to `POST /v1/starts/{id}`. The body and the replies are the same as for `POST /v1/jobs`. You can send the same body again, and you get the same job.
3. When the job ends or a reply is lost, send `DELETE /v1/starts/{id}`. This request refuses every later attempt to use the ID. It does not cancel a job.
4. Free the slot only on `{"state":"closed"}`. The job has ended, takes no more audio, and cannot be retried. On `{"state":"running"}`, ask again later. A job that was cancelled or retried can stay `running` for up to 20 minutes after that.

Keep the slot on every other reply. A 404 means that Sonari does not know the ID, and it proves nothing about the job. A 503 means that you must ask again.

Close every start within 30 days after you opened it or started its job. After that Sonari deletes it, and it answers 404 for good. A restore of Sonari's storage can lose a start too. The slot of a lost start stays held. No waiting time, new key or empty job list frees it.

Only the key that opened a start can create its job. After you replace a key, the new key can close the old key's starts if it has the same label. If the label of a key changes, closing its earlier starts answers 404, but the key can still use them. Keep those slots until the key has its old label again and the starts answer `closed`. To download the same album again, open a new start.

### Download the recordings you chose

An album ID alone cannot identify a previous track list. A recording can change while the album ID, UPC and track title stay the same.

1. When you choose the release, save the album ID, UPC and complete track list from `GET /v1/albums/{id}`. Keep each track's ID, ISRC, disc and track number.
2. Send every saved track ID in `track_ids`, even for the whole album. For example, send `{"type":"album","id":"820001","quality":6,"track_ids":["82011","82012"]}`. If a saved ID is missing from a complete listing, the job request returns `422 track_not_in_album`. Keep the request unresolved instead of retrying without the IDs.
3. Check the returned job, including a reused job. Wait for `done` and reject the release if `album_incomplete` is true. Compare the album ID and UPC, then check the track ID, available ISRC and file at each saved position. If you cannot verify the whole release, keep the existing files and leave the request unresolved.
