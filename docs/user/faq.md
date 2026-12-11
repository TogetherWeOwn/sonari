# FAQ

## How do I get a key?

Ask the owner. Each key has its own scopes, limits and daily usage, shown at `GET /v1/keys/self`.

## Why do I get 401 on a path that should exist?

An unknown path answers 404 to a key with the `catalog` scope and 401 to any other request. Check the key is sent as `Authorization: Bearer <key>`.

## What do I do with a 429 or 503?

Wait the number of seconds in `Retry-After`, and retry only when the error's `retryable` flag is true.

## Which scope do I need for downloads?

`download`. A key with only `catalog` can search and read metadata.

## How do I report a problem?

Quote `error.request_id` or the `X-Request-Id` header.
