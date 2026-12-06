# Testing

## What to test

Test the rules in `crates/core` on the host: normalisation, matching, credential parsing, job policy and tagging are pure, so a unit test there is cheap and exact. Test the Worker's behaviour through its contract: `workers/api/openapi.json` is checked against the routes (`src/openapi/drift.rs`), and the job contract runs on a disposable test site in every nightly. TODO(owner): the keep bar for new tests, and what is not worth testing.

## Suites

- `cargo test --workspace --locked`: unit tests in both crates plus `crates/core/tests` (`match_quality.rs`, `search_cost.rs`).
- `python3 .github/scripts/tag_conformance.py`: writes tagged audio with `catalog-core` and reads it back with ffmpeg, flac and mutagen.
- `python3 -m unittest discover -s .github/scripts/tests` and `node --test .github/scripts/tests/test_job_contract_receiver.mjs`: the deploy, test-site, key-policy, cost and launch-alert scripts.
- Live checks (release workflow, not local): staging smoke tests and the job contract on a test site. The [fixture load test](../operations/09_load-test.md) is manual.
