const assert = require("node:assert/strict");
const { readdirSync, readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");

const dir = join(__dirname, "..", "workflows");
const workflows = readdirSync(dir)
  .filter((f) => /\.ya?ml$/.test(f))
  .map((f) => ({
    file: f,
    text: readFileSync(join(dir, f), "utf8").replace(/^\s*#.*\n/gm, ""),
  }));

function jobs(text) {
  const body = text.split(/^jobs:\n/m)[1] ?? "";
  const found = {};
  for (const block of body.split(/^(?=  [\w-]+:\n)/m)) {
    const name = /^  ([\w-]+):\n/.exec(block)?.[1];
    if (name) found[name] = block;
  }
  return found;
}

const header = (block) => block.split(/^ {4}steps:\n/m)[0];
const steps = (block) => block.split(/^ {6}- /m).slice(1);
const canWrite = (block) =>
  /contents: write|write-all|create-github-app-token|packages: write/.test(block);
const runsProjectCode = (block) =>
  /setup-ci-deps|setup-vp@|\b(?:vp|pnpm|npm|npx|yarn|bun|cargo|uv|pip|poetry|go|make) (?:install|i|ci|run|build|test|exec|sync|get|generate)\b/.test(
    block,
  );

for (const { file, text } of workflows) {
  test(`${file}: third-party actions are pinned to a full commit SHA`, () => {
    for (const m of text.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)) {
      const ref = m[1];
      // ./ and $/ are actions in this repository; $/ reads them at the workflow's own commit.
      if (ref.startsWith("./") || ref.startsWith("$/") || ref.startsWith("docker://")) continue;
      assert.match(ref, /@[0-9a-f]{40}$/, `${ref} is not pinned to a commit SHA`);
    }
  });

  test(`${file}: permissions are declared, at the top or on every job`, () => {
    if (/^permissions:/m.test(text)) return;
    for (const [name, block] of Object.entries(jobs(text))) {
      assert.match(header(block), /^ {4}permissions:/m, `${name} has no permissions block`);
    }
  });

  test(`${file}: secrets reach steps, never the whole workflow or job`, () => {
    const top = text.split(/^jobs:\n/m)[0];
    assert.doesNotMatch(top, /secrets\./, "workflow-level env holds a secret");
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue; // reusable workflow call passes secrets: explicitly
      const env = /^ {4}env:\n((?: {6}.*\n)*)/m.exec(header(block))?.[1] ?? "";
      assert.doesNotMatch(env, /secrets\./, `${name} puts a secret in job-level env`);
    }
  });

  test(`${file}: no job both holds a write token and installs or runs project code`, () => {
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue;
      assert.ok(!(canWrite(block) && runsProjectCode(block)), `${name} can write and runs code`);
    }
  });

  if (/^\s*pull_request_target:/m.test(text)) {
    test(`${file}: pull_request_target never checks out the pull request's code`, () => {
      assert.doesNotMatch(
        text,
        /ref:\s*\$\{\{\s*github\.event\.pull_request\.head\.(?:sha|ref)/,
        "pull_request_target runs with secrets; checking out the PR head runs untrusted code with them",
      );
      assert.doesNotMatch(
        text,
        /\bgit\b[^\n]*\s(?:checkout|switch|restore|reset|worktree)\b|["'](?:checkout|switch|restore|reset|worktree)["']/,
        "pull_request_target may fetch PR commits only as data; checking them out runs their scripts",
      );
    });
  }
}

const workflow = (name) => workflows.find(({ file }) => file === name).text;

test("a pull_request job that reads secrets runs only the default branch's code", () => {
  for (const { file, text } of workflows) {
    if (!/^ {2}pull_request:/m.test(text)) continue;
    for (const [name, block] of Object.entries(jobs(text))) {
      if (!/secrets\./.test(block)) continue;
      assert.ok(!runsProjectCode(block), `${file} ${name} reads secrets and builds the pull request`);
      for (const step of steps(block).filter((step) => /uses: actions\/checkout@/.test(step))) {
        assert.match(
          step,
          /ref: \$\{\{ github\.event\.repository\.default_branch \}\}/,
          `${file} ${name} reads secrets and checks out the pull request`,
        );
      }
    }
  }
});

test("production deploys only from main, one run at a time, never cancelled", () => {
  const deploying = workflows.filter(
    ({ text }) => /^ {6}name: production$|deploy-worker\.py production/m.test(text),
  );
  assert.deepEqual(
    deploying.map(({ file }) => file),
    ["deploy-production.yml"],
    "another workflow deploys production",
  );
  const text = workflow("deploy-production.yml");
  assert.match(
    text,
    /^concurrency:\n {2}group: [\w-]+\n {2}cancel-in-progress: false\n/m,
    "deploys must share one fixed group and never cancel a running deploy",
  );
  for (const [name, block] of Object.entries(jobs(text))) {
    assert.match(header(block), /^ {4}if: .*github\.ref == 'refs\/heads\/main'/m, `${name} deploys any ref`);
  }
});

test("the production deploy checks the key-policy pin before the upload and reads it back after", () => {
  const text = workflow("deploy-production.yml");
  const at = [
    "release_key_policies.py preflight",
    "deploy-worker.py production",
    "release_key_policies.py readback",
  ].map((command) => text.indexOf(command));
  assert.ok(at[0] >= 0 && at[0] < at[1] && at[1] < at[2], `key-policy checks out of order: ${at}`);
});

test("ci.yml: Check needs every other job, so no gate can fail without blocking a merge", () => {
  const { check, ...others } = jobs(workflow("ci.yml"));
  const needs = /^ {4}needs:\s*\[([^\]]*)\]/m.exec(check)[1].split(",").map((name) => name.trim());
  assert.deepEqual(needs.filter(Boolean).sort(), Object.keys(others).sort(), "Check does not need every job");
});

test("test sites are swept every day", () => {
  const text = workflow("test-site-sweep.yml");
  assert.match(text, /^ {4}- cron: "[\d,]+ [\d,]+ \* \* \*"$/m, "the sweep has no daily schedule");
  const apply = steps(jobs(text).sweep).filter((step) => /test_site_sweep\.py .*--apply/.test(step));
  assert.ok(
    apply.length > 0 && apply.every((step) => /if: github\.event_name == 'schedule'/.test(step)),
    "the scheduled sweep does not apply",
  );
});

test("a push that changes only tests deploys nothing, and a manual run always deploys", () => {
  const { text } = workflows.find(({ file }) => file === "deploy-production.yml");
  assert.equal(
    text.slice(text.indexOf("on:\n"), text.indexOf("\npermissions:")).trimEnd(),
    `on:
  push:
    branches:
      - main
    paths-ignore:
      - crates/*/tests/**
      - .github/workflows/deploy-production.yml
      - .github/scripts/workflow-policy.test.cjs
      - docs/operations/03_release.md
  workflow_dispatch:`,
  );
});

test("every job that checks out code does not keep the token unless it pushes", () => {
  for (const { file, text } of workflows) {
    for (const [name, block] of Object.entries(jobs(text))) {
      for (const step of steps(block)) {
        if (!/uses: actions\/checkout@/.test(step)) continue;
        if (/persist-credentials: true/.test(step)) {
          assert.ok(canWrite(block), `${file} ${name} keeps checkout credentials but never writes`);
        }
      }
    }
  }
});
