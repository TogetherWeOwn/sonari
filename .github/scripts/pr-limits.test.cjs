const assert = require("node:assert/strict");
const fs = require("node:fs");
const { afterEach, beforeEach, mock, test } = require("node:test");
const limits = require("./pr-limits.cjs");

const HOUR_MS = 60 * 60 * 1000;
const EXEMPTIONS = ".github/TRIAGE_EXEMPTIONS.td";
const VOUCHED = ".github/VOUCHED.td";
const LISTS = { [EXEMPTIONS]: "github:maintainer\n", [VOUCHED]: "github:friend\n-github:banned spam\n" };
const core = { info() {}, notice() {}, warning() {} };
const repo = { owner: "owner", repo: "repo" };
const readFile = fs.readFileSync;
let files;

beforeEach(() => {
  files = { ...LISTS };
  mock.method(fs, "readFileSync", (path, ...rest) => (path in files ? files[path] : readFile(path, ...rest)));
  mock.method(globalThis, "setTimeout", (resolve) => resolve());
});
afterEach(() => mock.restoreAll());

function fakeGithub({ open = [], pulls = [], fail = false } = {}) {
  const writes = [];
  const record = (kind) => async ({ issue_number, pull_number, labels, name }) => {
    writes.push([kind, issue_number ?? pull_number, ...(labels ?? (name ? [name] : []))]);
  };
  return {
    writes,
    graphql: async (query, { number, q }) => {
      if (fail) throw Object.assign(new Error("Unauthorized"), { status: 401 });
      if (q) return { search: { nodes: open.map((openNumber) => ({ number: openNumber })) } };
      if (number) {
        return { repository: { pullRequest: { state: "OPEN", ...pulls.find((pr) => pr.number === number) } } };
      }
      return { repository: { pullRequests: { pageInfo: { hasNextPage: false }, nodes: pulls } } };
    },
    rest: {
      repos: { getCollaboratorPermissionLevel: async () => ({ data: { permission: "read" } }) },
      issues: { createComment: record("comment"), addLabels: record("label"), removeLabel: record("unlabel") },
      pulls: { update: record("close") },
    },
  };
}

const opened = (github, number, { action = "opened", author = "newcomer", sender = author, dryRun = false } = {}) =>
  limits.enforceOpenLimit({
    github,
    core,
    dryRun,
    context: {
      repo,
      payload: {
        action,
        sender: { login: sender },
        pull_request: { number, labels: [], user: { login: author, type: "User" } },
      },
    },
  });

test("the open PR limit closes a fourth PR and counts only PRs opened before it", async () => {
  const github = fakeGithub({ open: [1, 2, 3, 4] });
  await opened(github, 3);
  assert.deepEqual(github.writes, []);
  await opened(github, 4);
  assert.deepEqual(github.writes, [["comment", 4], ["close", 4]]);
});

test("a maintainer's reopen overrides the limit, the author's own does not", async () => {
  const github = fakeGithub({ open: [1, 2, 3, 4] });
  await opened(github, 1, { action: "reopened", sender: "maintainer" });
  assert.deepEqual(github.writes, []);
  await opened(github, 1, { action: "reopened" });
  assert.deepEqual(github.writes, [["comment", 1], ["close", 1]]);
});

test("a bad exemption or vouch list, or a failed read, closes nothing", async () => {
  for (const [path, text, fail] of [
    [EXEMPTIONS, "", false],
    [EXEMPTIONS, "github:maintainer\nmaintainer\n", false],
    [VOUCHED, "github:newcomer\n-github:newcomer spam\n", false],
    [VOUCHED, LISTS[VOUCHED], true],
  ]) {
    files = { ...LISTS, [path]: text };
    const github = fakeGithub({ open: [1, 2, 3, 4], fail });
    await assert.rejects(opened(github, 4), undefined, `${path}: ${JSON.stringify(text)} fail=${fail}`);
    assert.deepEqual(github.writes, []);
  }
});

test("a dry run closes nothing", async () => {
  const github = fakeGithub({ open: [1, 2, 3, 4] });
  await opened(github, 4, { dryRun: true });
  await opened(github, 5, { author: "banned", dryRun: true });
  assert.deepEqual(github.writes, []);
});

test("the sweep asks before a clock starts, and a close clears its label so a reopen stands", async () => {
  const now = Date.now();
  const notice = new Date(now - 73 * HOUR_MS).toISOString();
  const pull = (number, mergeable, updatedAt, label, labeledAt) => ({
    number,
    mergeable,
    updatedAt,
    baseRefName: "main",
    author: { login: "newcomer" },
    labels: { nodes: [{ name: label }] },
    timelineItems: { nodes: labeledAt ? [{ createdAt: labeledAt, label: { name: label } }] : [] },
  });
  const pulls = [
    pull(10, "CONFLICTING", new Date(now).toISOString(), "vouch:unvouched"),
    pull(11, "MERGEABLE", notice, "triage:closing", notice),
  ];
  const dry = fakeGithub({ pulls });
  await limits.sweep({ github: dry, context: { repo }, core, dryRun: true });
  assert.deepEqual(dry.writes, []);
  const github = fakeGithub({ pulls });
  await limits.sweep({ github, context: { repo }, core, dryRun: false });
  assert.deepEqual(github.writes, [
    ["comment", 10],
    ["label", 10, "needs-rebase"],
    ["comment", 11],
    ["close", 11],
    ["unlabel", 11, "triage:closing"],
  ]);
});
