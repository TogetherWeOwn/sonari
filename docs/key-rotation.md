# Credential rotation

The current owner can list credentials at `GET /v1/keys`. IDs identify credentials in the
admin API. The list includes lifecycle status and `last_used_at_ms`, the last recorded
successful authentication in Unix milliseconds. The registry records the first use and
refreshes the timestamp at most once per minute per key.

1. Call `POST /v1/keys/rotate` with `{"overlap_seconds":900}` and an `Idempotency-Key`
   header containing 32 cryptographically random bytes in lowercase hex. The response includes
   the replacement `api_key`, its ID, and the previous key's ID and expiry. Treat the response
   and retry token as secrets. Save the replacement to the caller's secret store.
2. Switch callers to the replacement. Both keys work until the expiry. The replacement controls
   credential administration immediately. If the response was lost, retry with the previous
   key, the same idempotency header and the same overlap while the previous key is still active.
3. If the previous key was leaked, end the overlap as soon as callers have switched. Call
   `DELETE /v1/keys/{id}` with the replacement and the previous
   ID. Deletion is idempotent and takes effect for subsequent authentication across locations.
   You can also revoke a configured scoped key by ID. The current owner can only be retired by
   rotating it first.

The owner overlap defaults to 900 seconds and accepts 60 to 86,400 seconds. A new owner
rotation can start when the previous overlap has ended or the previous owner key was revoked.
Existing job IDs, signed file links, and pending callbacks stay bound to the credential
that created them. Retrieve needed outputs and let pending callbacks finish during the overlap.

Keep the original `OWNER_API_KEY` binding through the first overlap if callers still need the
bootstrap key. Immediately after revocation or expiry, save the replacement into the protected
deployment and smoke-test configuration. Before the Worker has that binding, requests using a
replacement key also count against a per-IP lookup limit and can return HTTP 429.

If the replacement is lost after the overlap ends, changing `OWNER_API_KEY` alone cannot
restore admin access. Recover with a reviewed revert and a fresh deployment secret, then
reconcile the credential registry before deploying the rotation code again. A rollback to a
Worker build from before this feature cannot
enforce the registry. Use a reviewed revert through the deployment workflow in that case,
so the older code is deployed with current secrets. A Cloudflare version rollback can restore
old bindings. Include the active callback signing secret in the protected callback policy
when reverting to code that reads the policy for signing.

## Callback signing secrets

Call `POST /v1/keys/callback/rotate` with a fresh `Idempotency-Key` as above and
`{"label":"owner","overlap_seconds":900}`. Use the callback policy's label for a configured
scoped key. Save the returned `callback_secret` in the receiver's secret store. A retry of the
most recent rotation with the same header and body returns the same secret.

During the overlap, callbacks include an old-secret signature in `X-Signature` and a
replacement-secret signature in `X-Signature-Next`. Each signature is `sha256=` followed by
the lowercase hex HMAC-SHA256 of the raw body. Receivers can deploy the new secret before
the overlap ends and verify either header with their current secret or their previous secret
until the returned cutoff. After the cutoff, the sender uses the new secret in
`X-Signature` alone. Verify the signed body's `sent_at` against
`X-Signature-Timestamp` and enforce the existing freshness and replay checks.

Callback overlap defaults to 900 seconds and accepts 0 to 86,400 seconds. Use zero to stop
sending the earlier signature immediately and remove the earlier secret from the receiver.
Existing callback URL allowlists still apply.
Changing a policy's signing secret or reissuing a service key under the same label resets its
callback signing configuration to the policy value. Coordinate that change with the receiver.
