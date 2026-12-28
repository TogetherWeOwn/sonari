# Testing

## What to test

"Assert what the code's users can observe, so that the test fails when that behavior breaks and keeps passing when only the internals change." ([pstack](https://github.com/backnotprop/pstack/blob/main/skills/principle-test-behavior-not-implementation/SKILL.md))

The rules in `crates/core` are pure and run on the host. `workers/api/openapi.json` is checked against the routes (`src/openapi/drift.rs`) and against [every response](#response-contract).

## Response contract

[`workers/api/response-contract.mjs`](../../workers/api/response-contract.mjs) runs the packaged Worker in Miniflare with synthetic upstream replies and no network. It sends each operation in `openapi.json` its normal requests and its documented failures. A status, header or body that the document does not allow fails the test. So does a documented status, error code or content type that no request produced.

The same run compares the R2 reads the bucket received with the ledger's totals for live streams that finish, fail, resume or lose their listener.

CI runs it in the `Build and Typecheck` job. To run it from the repository root with Node.js 24:

```sh
(cd workers/api && worker-build --release . -- --locked)
simulator=$(mktemp -d)
npm install --prefix "$simulator" --ignore-scripts --no-audit --no-fund wrangler@4.170.0 ajv@8.20.0 ajv-formats@3.0.1
NODE_PATH="$simulator/node_modules" node --test workers/api/response-contract.mjs
```

When you add an operation, status or error code, add the request that produces it.
