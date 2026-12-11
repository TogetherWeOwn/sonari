const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");

// actions/github-script runs `script` as the body of an async function of github, context and core.
function inlineScript(workflow) {
  const lines = readFileSync(join(__dirname, "..", "workflows", workflow), "utf8").split("\n");
  const start = lines.findIndex((line) => /^\s*script: \|$/.test(line));
  const indent = /^ */.exec(lines[start + 1])[0];
  const end = lines.findIndex((line, index) => index > start && line.trim() && !line.startsWith(indent));
  const body = lines.slice(start + 1, end === -1 ? undefined : end);
  return body.map((line) => line.slice(indent.length)).join("\n");
}

const AsyncFunction = (async () => {}).constructor;
const vouch = new AsyncFunction("github", "context", "core", inlineScript("issue-vouch.yml"));
const VOUCHED = Buffer.from("github:friend\n-github:banned spam\n").toString("base64");

function fakeGithub(open) {
  const writes = [];
  const record = (kind) => async ({ issue_number }) => writes.push([kind, issue_number]);
  return {
    writes,
    paginate: async () => open,
    rest: {
      repos: { getContent: async () => ({ data: { content: VOUCHED } }) },
      issues: {
        listForRepo: {},
        addLabels: record("label"),
        removeLabel: record("unlabel"),
        createComment: record("comment"),
        update: record("close"),
      },
    },
  };
}

test("only a new issue from a denounced author is closed, and a maintainer's reopen stands", async () => {
  const user = { login: "Banned", type: "User" };
  const issue = { number: 7, user, author_association: "NONE", labels: [] };
  for (const [eventName, action, sender, closed] of [
    ["issues", "opened", "Banned", true],
    ["issues", "reopened", "banned", true],
    ["issues", "reopened", "maintainer", false],
    ["push", undefined, "maintainer", false],
    ["workflow_dispatch", undefined, "maintainer", false],
  ]) {
    const github = fakeGithub([issue]);
    const payload = { action, sender: { login: sender }, repository: { default_branch: "main" } };
    if (eventName === "issues") payload.issue = issue;
    await vouch(github, { eventName, payload, repo: { owner: "owner", repo: "repo" } }, { info() {} });
    assert.deepEqual(
      github.writes,
      [["label", 7], ...(closed ? [["comment", 7], ["close", 7]] : [])],
      [eventName, action, "by", sender].filter(Boolean).join(" "),
    );
  }
});
