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

### Download the recordings you chose

An album ID alone cannot identify a previous track list. A recording can change while the album ID, UPC and track title stay the same.

1. When you choose the release, save the album ID, UPC and complete track list from `GET /v1/albums/{id}`. Keep each track's ID, ISRC, disc and track number.
2. Send every saved track ID in `track_ids`, even for the whole album. For example, send `{"type":"album","id":"820001","quality":6,"track_ids":["82011","82012"]}`. If a saved ID is missing from a complete listing, the job request returns `422 track_not_in_album`. Keep the request unresolved instead of retrying without the IDs.
3. Check the returned job, including a reused job. Wait for `done` and reject the release if `album_incomplete` is true. Compare the album ID and UPC, then check the track ID, available ISRC and file at each saved position. If you cannot verify the whole release, keep the existing files and leave the request unresolved.
