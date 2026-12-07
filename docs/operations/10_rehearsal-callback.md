# Rehearsal callback receiver

Each rehearsal uses a separate workers.dev Worker and KV namespace. The exact
callback URL goes in `callback_urls` on the existing download credential's
`KEY_POLICIES` entry for that environment.

| Environment | Callback URL |
| --- | --- |
| Staging | `https://ts-sonari-rehearsalstaging-rehearsal.5150.workers.dev/callback` |
| Production | `https://ts-sonari-rehearsalprod-rehearsal.5150.workers.dev/callback` |

Run the commands from the repository root. Load `CLOUDFLARE_API_TOKEN`,
`CLOUDFLARE_ACCOUNT_ID`, `WORKERS_DEV_SUBDOMAIN`, `CALLBACK_SIGNING_KEY`, and a separate
random `RECEIPT_KEY` from secure custody. Set `GITHUB_SHA` to the reviewed checkout.
Use the effective sender signing key when deploying the receiver. If the key has
rotated, use the original policy signing key when preparing `KEY_POLICIES`.

```bash
python3 .github/scripts/deploy-worker.py rehearsal-deploy "$environment"
python3 .github/scripts/deploy-worker.py rehearsal-policy "$environment" "$key_label" "$policy_file"
```

The second command reads the existing `KEY_POLICIES` from the environment and
writes the updated policy to a new mode-0600 file. Set that file as the environment's
`KEY_POLICIES` secret through the existing deployment process. Production also
requires the exact-byte `REVIEWED_KEY_POLICIES_SHA256` pin and the production deploy.
The rehearsal Worker has its own signing and readback secrets.

Submit the job with the corresponding `callback_url`. After the sender reports a
204 delivery, read back its receipts with the separate `RECEIPT_KEY`.

```bash
printf 'header = "Authorization: Bearer %s"\n' "$RECEIPT_KEY" |
  curl --fail-with-body --silent --show-error --config - "$receiver_url/receipts/$job_id"
```

Set `receiver_url` to the workers.dev address without `/callback`. A verified
receipt contains `signature_verified: true` and the signed callback payload.
An empty list immediately after delivery can mean KV is still propagating.
Pass the returned cursor as the URL-encoded `cursor` query parameter to read
the next page. Identical callback bodies share a receipt. Receipts expire after
24 hours.

After the rehearsal, remove the URL from that environment's policy through
the same deploy path, then delete the Worker and KV namespace. The command
verifies that both are gone. The daily test-site sweep also covers these resources.

```bash
python3 .github/scripts/deploy-worker.py rehearsal-cleanup "$environment"
```
