# Testing

## What to test

Test the rules in `crates/core` on the host: normalisation, matching, credential parsing, job policy and tagging are pure, so a unit test there is cheap and exact. Test the Worker's behaviour through its contract: `workers/api/openapi.json` is checked against the routes (`src/openapi/drift.rs`) and against [every response](#response-contract).

- **Proof is not a permanent test.** Every fix needs proof in the PR: a repro, a temporary test or a test-site run. Zero new tests is a valid outcome for a narrow fix.
- **Keep bar.** Commit a new test only when it catches a realistic regression that types, clippy and existing tests miss, and either a caller would hit it or it guards keys and scopes, signed links, the contract, job results, tagging or caps.
- **Leave out:** what types guarantee, trivial logic, mock-call mirrors and exotic edges with harmless outcomes.
- **Extend before you add.** Add a case to an existing test before writing a new one, at the lowest layer that fails on `main`.
- **No sleeps.** A test that needs a timeout or a retry to pass is wrong.

## Response contract

[`workers/api/response-contract.mjs`](../../workers/api/response-contract.mjs) runs the packaged Worker in Miniflare with synthetic upstream replies and no network. It sends each operation in `openapi.json` its normal requests and its documented failures. A status, header or body that the document does not allow fails the test. So does a documented status, error code or content type that no request produced.

CI runs it in the `Build and Typecheck` job. To run it from the repository root with Node.js 24:

```sh
(cd workers/api && worker-build --release . -- --locked)
simulator=$(mktemp -d)
npm install --prefix "$simulator" --ignore-scripts --no-audit --no-fund wrangler@4.170.0 ajv@8.20.0 ajv-formats@3.0.1
NODE_PATH="$simulator/node_modules" node --test workers/api/response-contract.mjs
```

When you add an operation, status or error code, add the request that produces it.
