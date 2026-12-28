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

## Service-key revocation and replacement

1. As the current owner, call `GET /v1/keys` and find the service label and its
   credential `id`. Call `DELETE /v1/keys/{id}` with the owner key. Expect `204`.
   Immediately try the revoked key on `GET /v1/keys/self`. Expect `401 unauthorized`
   on the first request after deletion and `200` with the owner key. The registry
   applies the revocation to subsequent authentication across locations before any
   redeploy. Pending callbacks check the creating credential again before sending.
   A download request that was accepted before the deletion can still start or retry
   a job, so a revoked key or a `401` frees no download slot.
2. Update the protected `KEY_POLICIES` candidate for the service label. Set
   `"revoked": true` to retain the entry and its revoked status in usage readback,
   or remove the entry to remove it from usage readback. Preserve unrelated
   entries and callback settings. Use `{}` only when clearing the entire policy.
3. Store the reviewed candidate and its matching hash as environment secrets in
   `production`. GitHub CLI strips trailing CR and LF when reading a secret from
   stdin. Normalize those bytes before hashing, then upload that exact file and
   its lowercase SHA-256. Keep the candidate and temporary files private.

   ```bash
   (
     set -euo pipefail
     umask 077
     policy_bytes=$(mktemp)
     trap 'rm -f -- "$policy_bytes"' EXIT
     python3 -c 'from pathlib import Path; import sys; sys.stdout.buffer.write(Path(sys.argv[1]).read_bytes().rstrip(b"\r\n"))' \
       "$reviewed_policy_file" > "$policy_bytes"
     policy_pin=$(sha256sum < "$policy_bytes")
     gh secret set KEY_POLICIES -R TogetherWeOwn/sonari -e production < "$policy_bytes"
     printf '%s' "${policy_pin%% *}" |
       gh secret set REVIEWED_KEY_POLICIES_SHA256 -R TogetherWeOwn/sonari -e production
   )
   ```

4. Redeploy the head of `main` ([release runbook](03_release.md#deploying)).

   ```bash
   tag=production-$(date -u +%Y%m%d-%H%M%S)
   gh api repos/TogetherWeOwn/sonari/git/refs -f ref="refs/tags/$tag" -f sha="$(gh api repos/TogetherWeOwn/sonari/commits/main --jq .sha)"
   gh workflow run deploy-production.yml -R TogetherWeOwn/sonari --ref "$tag"
   ```

5. In **Deploy production**, verify both `Production key policy
   matches its reviewed pin.` and `Production key usage matches the reviewed policy.`
   The workflow checks the pin before uploading and validates the effective labels,
   scopes, job caps and revocation state against `GET /v1/keys/usage` afterward.
   Confirm the old key still returns `401` and the owner still returns `200`. Record
   the deploy run URL and request IDs, then remove the retired bearer from the
   caller's secret stores.

For replacement, generate a fresh random bearer and assign its SHA-256 to
`key_sha256` under the same label. A start can only be closed under the label it was
opened with, so do not rename a label while its starts hold slots.
Set `revoked` to `false` for the new entry.
Registry revocation is tied to the old credential ID. Preserve the intended scopes
and job cap, confirm the callback signing settings with the receiver, and repeat
the policy pin, deploy and readback. Verify the replacement returns `200`
and the old key still returns `401` before switching the caller to the fresh bearer.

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
