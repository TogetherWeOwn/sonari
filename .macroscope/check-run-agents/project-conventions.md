---
title: Project Conventions
model: gpt-6-1-sol
reasoning: low
input: incremental
tools:
  - browse_code
  - modify_pr
include:
  - "crates/**/*.rs"
  - "workers/**/*.rs"
  - ".github/scripts/**"
exclude:
  - "**/tests/**"
  - "**/tests.rs"
requires:
  - Check
maxBudgetPerRun: 5
maxBudgetPerPR: 25
conclusion: neutral
showToolCalls: true
---

# Project conventions review

- The product name never appears in crate names, identifiers, code, payloads or tests; it comes from `APP_NAME`. Deployment identifiers stay in `workers/api/wrangler.toml`.
- No code, comment or doc references or copies a third-party downloader project.
- No code, names or routes specific to one API caller; nothing shared with another project.
- Download endpoints require the `download` scope; nothing adds public, shareable or anonymous access.
- Credential refresh stays deterministic (a regex scrape), never a model call.
- No secret, token or signed file link is logged or committed.
- Logic that needs no I/O goes in `crates/core`, not the Worker.
