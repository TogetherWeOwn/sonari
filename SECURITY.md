# Security

Report vulnerabilities privately through GitHub:
[report a vulnerability](https://github.com/TogetherWeOwn/sonari/security/advisories/new). The
[security policy](.github/SECURITY.md) covers disclosure and safe harbor.

The rest of this file is for agents and maintainers auditing Sonari or triaging
reports. It defines who is trusted with what, which boundaries a real finding
crosses, and what is intended. The reasoning behind each boundary lives in
[architecture](docs/internals/01_architecture.md) and the [key rotation runbook](docs/operations/08_key-rotation.md),
in their area.

## The model in one paragraph

Sonari trusts the owner key, the reviewed service keys in `KEY_POLICIES` (each limited to its scopes and job caps), the Cloudflare account and the GitHub environment secrets. Everything else is anonymous and reaches only `/health`; every other path, unknown ones included, answers 401 or 403. Download endpoints need the `download` scope, so there is no public, shareable or anonymous access to audio; signed file links are kept out of logs (query strings redacted, invocation logs off). Revocation through the key registry is immediate. Upstream account credentials stay in Worker secrets and KV and never leave the Worker in a response. Production deploys pin the key policy to `REVIEWED_KEY_POLICIES_SHA256` and read it back after deploy ([key rotation](docs/operations/08_key-rotation.md)). Out of scope: the upstream store's own terms and account standing, what a reviewed service key's customers do with responses that key is allowed to fetch (its scopes and job caps are the limit), and anything that needs the Cloudflare account or GitHub environment secrets.

## How to audit and triage

- Name the precondition first: anonymous caller, a catalog-only key, a reviewed service key (or its customers), or the owner key.
- Read tests and comments beside the code before calling a behaviour a defect.
  They show author intent and are evidence, not a decision: a test can pin a
  behaviour nobody chose, and a comment can be stale. Only this file and the
  docs say what is intended. If only a test or comment supports a behaviour,
  report it and say so.
- Follow the claim to its effect. A guard in a caller, a schema, or a version
  check elsewhere often means the cited lines cannot do what the report says.
- Rate severity by what the attacker gains.
- Score severity with CVSS v3.1 and report it with GitHub's advisory levels: critical (9.0–10.0),
  high (7.0–8.9), moderate (4.0–6.9) or low (0.1–3.9).
- Check the reported commit against `main`. Reports often trail fixes.
- Prove a finding with a failing test at the lowest layer that shows it, as
  [Verifying](AGENTS.md#verifying) describes. Do not run a PoC against
  the production Worker, the staging Worker, the R2 bucket or the upstream account or any live environment; use a dev server on seeded data.
- Treat report attachments as untrusted. Extract them into an empty directory
  outside the worktree and read PoCs before running anything.
- Fix confirmed findings rather than filing them. Keep advisory details out of
  public PRs until the fix ships.
- When a boundary here changes, update this file and the internal doc that
  explains it in the same PR.
