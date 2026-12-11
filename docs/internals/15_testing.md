# Testing

## What to test

Test the rules in `crates/core` on the host: normalisation, matching, credential parsing, job policy and tagging are pure, so a unit test there is cheap and exact. Test the Worker's behaviour through its contract: `workers/api/openapi.json` is checked against the routes (`src/openapi/drift.rs`).

- **Proof is not a permanent test.** Every fix needs proof in the PR: a repro, a temporary test or a test-site run. Zero new tests is a valid outcome for a narrow fix.
- **Keep bar.** Commit a new test only when it catches a realistic regression that types, clippy and existing tests miss, and either a caller would hit it or it guards keys and scopes, signed links, the contract, job results, tagging or caps.
- **Leave out:** what types guarantee, trivial logic, mock-call mirrors and exotic edges with harmless outcomes.
- **Extend before you add.** Add a case to an existing test before writing a new one, at the lowest layer that fails on `main`.
- **No sleeps.** A test that needs a timeout or a retry to pass is wrong.
