const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join, relative } = require("node:path");
const { test } = require("node:test");

const root = join(__dirname, "..", "..");
const readsSecret = /\bsecrets[ \t]*(?:\.|\[)/i;
const dir = join(__dirname, "..", "workflows");
const stripCommentLines = (text) => text.replace(/^\s*#.*\n/gm, "");
const workflows = readdirSync(dir)
  .filter((f) => /\.ya?ml$/.test(f))
  .map((f) => ({
    file: f,
    text: stripCommentLines(readFileSync(join(dir, f), "utf8")),
  }));

const jobKeyPattern = `"(?:\\\\.|[^"\\\\])*"|'(?:''|[^'])*'|[^:\\s"'#][^:\\r\\n]*?`;

function jobs(text) {
  const jobsStart = /^["']?jobs["']?:[ \t]*(?:#.*)?\r?\n/m.exec(text);
  if (!jobsStart) return Object.create(null);
  const rest = text.slice(jobsStart.index + jobsStart[0].length);
  const nextTop = /^[^ \t\r\n#]/m.exec(rest);
  const body = nextTop ? rest.slice(0, nextTop.index) : rest;
  const indent = /^( +)(?=[^ \t\r\n#])/m.exec(body)?.[1];
  if (!indent) return Object.create(null);
  const splitRe = new RegExp(`^(?=${indent}(?:${jobKeyPattern})[ \\t]*:(?:[ \\t]*#.*)?(?:\\r?\\n|$))`, "m");
  const headRe = new RegExp(`^${indent}(${jobKeyPattern})[ \\t]*:(?:[ \\t]*#.*)?(?:\\r?\\n|$)`);
  const found = Object.create(null);
  for (const block of body.split(splitRe)) {
    const m = headRe.exec(block);
    if (!m) continue;
    const name = decodeYamlKey(m[1]);
    if (name) found[name] = block;
  }
  return found;
}

const fieldIndent = (block) => {
  const body = block.slice(block.indexOf("\n") + 1);
  return /^( +)(?=[^ \t\r\n#])/m.exec(body)?.[1] ?? "    ";
};
function splitJobSections(block) {
  const nl = block.indexOf("\n");
  const body = nl >= 0 ? block.slice(nl + 1) : "";
  const ind = fieldIndent(block);
  const m = new RegExp(`^${ind}(?:"steps"|'steps'|steps)[ \t]*:(?:[ \t]*#.*)?\r?\n`, "m").exec(body);
  if (!m) return { fields: body, stepsBody: "" };
  const before = body.slice(0, m.index);
  const afterStepsKey = body.slice(m.index + m[0].length);
  // Stop stepsBody at the next sibling job-level mapping key (same indent, not a sequence item `- `).
  const nextSibling = new RegExp(`^${ind}(?!- )[^ \t\r\n#]`, "m").exec(afterStepsKey);
  const stepsBody = nextSibling ? afterStepsKey.slice(0, nextSibling.index) : afterStepsKey;
  const after = nextSibling ? afterStepsKey.slice(nextSibling.index) : "";
  return { fields: before + after, stepsBody };
}
const header = (block) => {
  const nl = block.indexOf("\n");
  const firstLine = nl >= 0 ? block.slice(0, nl + 1) : block;
  return firstLine + splitJobSections(block).fields;
};
const steps = (block) => {
  const { stepsBody } = splitJobSections(block);
  if (!stepsBody) return [];
  const itemIndent = /^( +)(?=- )/m.exec(stepsBody)?.[1];
  if (!itemIndent) return [];
  return stepsBody
    .split(new RegExp(`^(?=${itemIndent}- )`, "m"))
    .filter((chunk) => chunk.startsWith(`${itemIndent}- `));
};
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
    const top = text.split(/^["']?jobs["']?:[ \t]*(?:#.*)?\r?\n/m)[0];
    assert.doesNotMatch(decodeYamlText(top), readsSecret, "workflow-level env holds a secret");
    for (const [name, block] of Object.entries(jobs(text))) {
      if (mappingField(jobFields(block), "uses") !== undefined) continue; // reusable workflow call passes secrets: explicitly
      const env = mappingField(jobFields(block), "env") ?? "";
      assert.doesNotMatch(decodeYamlText(env), readsSecret, `${name} puts a secret in job-level env`);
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
      if (!readsSecret.test(decodeYamlText(block))) continue;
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

function decodeYamlDoubleQuoted(text) {
  let out = "";
  const escapes = { "0": "\0", a: "\x07", b: "\b", t: "\t", "\t": "\t", n: "\n", v: "\v", f: "\f", r: "\r", e: "\x1b", " ": " ", '"': '"', "/": "/", "\\": "\\", N: "\u0085", _: "\u00a0", L: "\u2028", P: "\u2029" };
  for (let i = 1; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === '"') break;
    if (ch === "\\" && i + 1 < text.length) {
      const next = text[i + 1];
      if (next === "\r" || next === "\n") {
        i += next === "\r" && text[i + 2] === "\n" ? 2 : 1;
        while (i + 1 < text.length && (text[i + 1] === " " || text[i + 1] === "\t")) i += 1;
        continue;
      }
      if (next === "x" && /^[0-9a-fA-F]{2}/.test(text.slice(i + 2))) {
        out += String.fromCodePoint(parseInt(text.slice(i + 2, i + 4), 16));
        i += 3;
      } else if (next === "u" && /^[0-9a-fA-F]{4}/.test(text.slice(i + 2))) {
        out += String.fromCodePoint(parseInt(text.slice(i + 2, i + 6), 16));
        i += 5;
      } else if (next === "U" && /^[0-9a-fA-F]{8}/.test(text.slice(i + 2))) {
        const cp = parseInt(text.slice(i + 2, i + 10), 16);
        if (cp <= 0x10ffff) out += String.fromCodePoint(cp);
        i += 9;
      } else if (Object.prototype.hasOwnProperty.call(escapes, next)) {
        out += escapes[next];
        i += 1;
      } else {
        out += next;
        i += 1;
      }
    } else if (ch === "\r" || ch === "\n") {
      if (ch === "\r" && text[i + 1] === "\n") i += 1;
      out = out.replace(/[ \t]+$/, "") + " ";
      while (i + 1 < text.length && (text[i + 1] === " " || text[i + 1] === "\t")) i += 1;
    } else {
      out += ch;
    }
  }
  return out;
}

function decodeYamlSingleQuoted(text) {
  let out = "";
  for (let i = 1; i < text.length; i += 1) {
    if (text[i] === "'" && text[i + 1] === "'") {
      out += "'";
      i += 1;
    } else if (text[i] === "'") {
      break;
    } else {
      out += text[i];
    }
  }
  return out.replace(/[ \t]*\r?\n[ \t]*/g, " ");
}

function decodeYamlKey(rawKey) {
  const k = rawKey.trim();
  if (k.startsWith('"')) return decodeYamlDoubleQuoted(k);
  if (k.startsWith("'")) return decodeYamlSingleQuoted(k);
  return k;
}

// Read the fields used by these checks from block or flow mappings.
function mappingField(text = "", key) {
  const flow = text.trimStart();
  if (flow.startsWith("{")) {
    let depth = 1;
    let start = 1;
    // Quoted values and expressions may themselves contain mapping delimiters.
    for (const token of flow.slice(1).matchAll(/"(?:\\.|[^"\\])*"|'(?:''|[^'])*'|\$\{\{[\s\S]*?\}\}|[{},\[\]]/g)) {
      const [delimiter] = token;
      if (depth === 1 && (delimiter === "," || delimiter === "}")) {
        const end = token.index + 1;
        const part = flow.slice(start, end).trim();
        const km = /^("(?:\\.|[^"\\])*"|'(?:''|[^'])*'|[^:\s"']+)[ \t]*:[ \t]*([\s\S]*)$/.exec(part);
        if (km && decodeYamlKey(km[1]) === key) return km[2].trim();
        if (delimiter === "}") break;
        start = end + 1;
      }
      if (delimiter === "{" || delimiter === "[") depth += 1;
      if (delimiter === "}" || delimiter === "]") depth -= 1;
    }
    return undefined;
  }
  const indent = /^( *)(?=[^ \t\r\n#])/m.exec(text)?.[1];
  if (indent === undefined) return undefined;
  const entryRe = new RegExp(
    `^${indent}("(?:\\\\.|[^"\\\\])*"|'(?:''|[^'])*'|[^:\\s"'#][^:\\r\\n]*?)[ \\t]*:[ \\t]*([^\\r\\n]*(?:\\r?\\n(?:[ \\t]*\\r?\\n)* {${indent.length + 1}}[^\\r\\n]*)*)`,
    "gm",
  );
  for (const m of text.matchAll(entryRe)) {
    if (decodeYamlKey(m[1]) === key) return m[2];
  }
  return undefined;
}

function yamlScalar(value = "") {
  const trimmed = value.trim();
  if (trimmed.startsWith('"')) return decodeYamlDoubleQuoted(trimmed);
  if (trimmed.startsWith("'")) return decodeYamlSingleQuoted(trimmed);
  return stripInlineTomlComment(value.split(/\r?\n/, 1)[0]).trim();
}

function decodeYamlText(text = "") {
  return text.replace(/"(?:\\[\s\S]|[^"\\])*"/g, (m) => JSON.stringify(decodeYamlDoubleQuoted(m)));
}

const jobFields = (block) => splitJobSections(block).fields;

function environmentName(block) {
  const environment = mappingField(jobFields(block), "environment");
  const scalar = yamlScalar(environment);
  return !scalar || scalar.startsWith("{") ? yamlScalar(mappingField(environment, "name")) : scalar;
}

function requiresProductionTag(condition = "") {
  const tagPred = /startsWith\(\s*github\.ref\s*,\s*'refs\/tags\/production-'\s*\)/g;
  if (!tagPred.test(condition)) return false;
  const substituted = condition.replace(tagPred, "success()");
  return !conditionCanRunWithoutSuccess(substituted);
}

const productionCommand = /deploy-worker\.py production/;
const deploysProduction = (text) =>
  productionCommand.test(decodeYamlText(text)) || Object.values(jobs(text)).some((block) =>
    /^production$|\$\{\{/i.test(environmentName(block)),
  );

test("production deploys only from a production- tag, one run at a time, never cancelled", () => {
  const deploying = workflows.filter(({ text }) => deploysProduction(text));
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
    const cond = yamlCondition(mappingField(jobFields(block), "if") ?? "");
    assert.ok(requiresProductionTag(cond), `${name} deploys any ref: ${cond}`);
  }
});

test("the production deployment rule sees a second workflow using production credentials", () => {
  const fixture = (environment) =>
    `on: workflow_dispatch\njobs:\n  fixture:\n    environment:${environment}\n    steps:\n      - run: echo fixture\n`;
  assert.equal(deploysProduction(fixture("\n      name: production")), true);
  assert.equal(deploysProduction(fixture(" production")), true);
  assert.equal(deploysProduction(fixture(" test-sites")), false);
});

for (const [name, environment, production] of [
  ["flow mapping", "{url: 'https://example.invalid/', name: 'production'}", true],
  ["escaped double-quoted scalar", '"\\x70roduction"', true],
  ["escaped double-quoted flow key and value", '{"\\u006eame": "\\u0070roduction"}', true],
  ["multiline line-continued quoted scalar", '"produc\\\n      tion"', true],
  ["scalar expression", "${{ inputs.environment }}", true],
  ["block mapping expression", "\n      name: ${{ inputs.environment }}", true],
  ["flow mapping expression", "{name: '${{ inputs.environment }}'}", true],
  ["flow mapping with a preview name", "{url: 'https://production.example.invalid/', name: test-sites}", false],
  ["unrelated job property", "test-sites\n    env:\n      name: production", false],
]) {
  test(`production environment detection: ${name}`, () => {
    const text = `on: push\njobs:\n  fixture:\n    environment: ${environment}\n    steps:\n      - run: echo fixture\n`;
    assert.equal(deploysProduction(text), production);
    assert.equal(reachesProduction(text), production);
  });
}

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

// The names under `on:`, in any of the forms that GitHub accepts. An inline mapping also returns its inner keys.
function triggers(text) {
  const [, inline, block] = /^["']?on["']?:(.*)\n((?:(?: .*)?\n)*)/m.exec(text);
  const flow = inline.replace(/#.*/, "").trim();
  if (flow) return `${flow}\n${block.replace(/#.*/g, "")}`.match(/\w+/g) ?? [];
  const indent = /^ +/.exec(block)[0];
  return [...block.matchAll(new RegExp(`^${indent}(?:- *)?["']?(\\w+)`, "gm"))].map((m) => m[1]);
}

const shellArgument = String.raw`(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s"';&|])+`;
const dispatchValueOption = String.raw`(?:--(?:repo|ref|field|raw-field)(?:=|\s+)|-[RrFf](?:=|\s+)?)${shellArgument}`;
// A numeric workflow ID cannot be resolved from the checked-in workflow files.
const productionDispatch = new RegExp(
  String.raw`\bgh\s+workflow\s+run\s+(?:(?:${dispatchValueOption}|--json(?:=(?:true|false))?)\s+)*(?:--\s+)?` +
  String.raw`(?:"Deploy production"|'Deploy production'|["']?(?:deploy-[\w-]*production(?:\.ya?ml)?|\d+)["']?)(?=\s|$|[;&|])`,
);

// A job reaches production through the environment that holds its credentials, or by starting a workflow that does.
const reachesProduction = (text) => {
  const decoded = decodeYamlText(text);
  return (
    productionCommand.test(decoded) ||
    Object.values(jobs(text)).some((block) => /production|\$\{\{/i.test(environmentName(block))) ||
    /(?:workflow run|workflows\/|workflow_id:) *["']?deploy-[\w-]*production/.test(decoded) ||
    productionDispatch.test(decoded.replace(/\\\r?\n/g, " "))
  );
};

test("only a manual run starts a workflow that can reach production", () => {
  const reaching = workflows.filter(({ text }) => reachesProduction(text));
  assert.ok(reaching.some(({ file }) => file === "deploy-production.yml"), "deploy-production.yml is not recognized");
  for (const { file, text } of reaching) {
    assert.deepEqual(triggers(text), ["workflow_dispatch"], `${file} can reach production without a manual run`);
  }
});

test("the manual-run rule sees an automatic trigger in every form", () => {
  for (const on of [
    "on:\n  push:\n    branches:\n      - main\n  workflow_dispatch:\n",
    "on:\n  workflow_dispatch:\n  schedule:\n    - cron: \"17 9 * * *\"\n",
    "on:\n  workflow_run: # after CI\n    workflows: [CI]\n",
    "on:\n  - workflow_dispatch\n  - push\n",
    "on: [push, workflow_dispatch]\n",
    "on: [workflow_dispatch,\n  push]\n",
    "on: [\n  workflow_dispatch, push]\n",
    "on: push\n",
    "on: { push: { branches: [main] } }\n",
  ]) {
    assert.notDeepEqual(triggers(`name: x\n\n${on}\njobs:\n`), ["workflow_dispatch"], on);
  }
  assert.deepEqual(triggers("on:\n  workflow_dispatch:\n    inputs:\n      push:\n        type: string\n\njobs:\n"), [
    "workflow_dispatch",
  ]);
});

for (const [name, run] of [
  ["workflow filename", "gh workflow run deploy-production.yml"],
  ["repository option", "gh workflow run -R example/fixture deploy-production.yml"],
  ["workflow title", 'gh workflow run "Deploy production"'],
  ["numeric workflow ID", "gh workflow run 12345 --ref main"],
  ["quoted numeric ID after options", 'gh workflow run --json -R "example/fixture" "12345"'],
  ["workflow title after input options", 'gh workflow run --raw-field "note=two words" -F kind=fixture "Deploy production"'],
  ["workflow filename after inline option", 'gh workflow run --field="note=two words" deploy-production.yml'],
  ["continued command", "gh workflow run \\\n          deploy-production.yml"],
  ["unrelated workflow", "gh workflow run deploy-preview.yml"],
  ["unrelated workflow after options", 'gh workflow run --raw-field "note=12345" deploy-preview.yml'],
]) {
  test(`production workflow dispatch detection: ${name}`, () => {
    const text = `on: push\njobs:\n  fixture:\n    steps:\n      - run: |\n          ${run}\n`;
    assert.equal(reachesProduction(text), !name.startsWith("unrelated workflow"));
  });
}

test("a release stops unless its commit is the head of main with a passed Check", (t) => {
  const bin = mkdtempSync(join(tmpdir(), "release-gate-"));
  t.after(() => rmSync(bin, { recursive: true }));
  writeFileSync(
    join(bin, "gh"),
    '#!/usr/bin/env bash\ncase $2 in\n  */commits/main) cat "$MAIN" ;;\n  */check-runs\\?check_name=Check*) echo "$CHECKS"; [[ -z $NEXT ]] || echo "$NEXT" > "$MAIN" ;;\n  *) exit 1 ;;\nesac\n',
    { mode: 0o755 },
  );
  const sha = "a".repeat(40);
  // `next` is where main moves to while the gate reads the Check.
  const gateWhile = (next, main, ...check_runs) => {
    writeFileSync(join(bin, "main"), main && JSON.stringify({ sha: main }));
    return spawnSync("bash", [join(__dirname, "release-gate.sh")], {
      encoding: "utf8",
      env: {
        PATH: `${bin}:${process.env.PATH}`,
        GITHUB_REPOSITORY: "o/r",
        GITHUB_SHA: sha,
        MAIN: join(bin, "main"),
        NEXT: next && JSON.stringify({ sha: next }),
        CHECKS: JSON.stringify({ check_runs }),
      },
    });
  };
  const gate = (...answers) => gateWhile("", ...answers);
  const passed = { status: "completed", conclusion: "success" };
  assert.equal(gate(sha, passed).status, 0);
  const moved = gate("b".repeat(40), passed);
  assert.equal(moved.status, 1);
  assert.match(moved.stdout, /main is at b{40}/);
  assert.equal(gateWhile("b".repeat(40), sha, passed).status, 1, "main moved while the gate read the Check");
  for (const [name, stopped] of Object.entries({
    failed: gate(sha, { status: "completed", conclusion: "failure" }),
    "still running": gate(sha, { status: "in_progress", conclusion: null }),
    "one of two failed": gate(sha, passed, { status: "completed", conclusion: "failure" }),
    missing: gate(sha),
    "unreadable main": gate("", passed),
  })) {
    assert.notEqual(stopped.status, 0, `a release starts with a Check that is ${name}`);
  }
});

const stepFields = (step) => step.replace(/^([ \t]*)-([ \t])/, "$1 $2");
const stepField = (step, key) => mappingField(stepFields(step), key);

function yamlCondition(condition = "") {
  const firstLine = yamlScalar(condition);
  if (/^[|>](?:[1-9][+-]?|[+-][1-9]?)?$/.test(firstLine)) {
    return condition.slice(condition.indexOf("\n") + 1);
  }
  const trimmed = condition.trim();
  if (trimmed.startsWith('"')) {
    return decodeYamlDoubleQuoted(trimmed);
  }
  if (trimmed.startsWith("'")) {
    return decodeYamlSingleQuoted(trimmed);
  }
  return condition
    .split(/\r?\n/)
    .map((line) => stripInlineTomlComment(line).trim())
    .filter(Boolean)
    .join(" ");
}

function stepCondition(step) {
  return yamlCondition(stepField(step, "if") ?? "");
}

const hasStatusFunction = /\b(?:always|failure|cancelled|success)\s*\(/i;

// Evaluate a step `if:` expression conservatively under non-success states
// (failure and cancellation). Returns true (unsafe) if the expression could
// evaluate to truthy when success() is false, or if it cannot be safely parsed.
function conditionCanRunWithoutSuccess(condition) {
  const trimmed = condition.trim();
  if (!trimmed || !hasStatusFunction.test(trimmed)) return false;
  const expr = trimmed.replace(/^\$\{\{\s*([\s\S]*?)\s*\}\}$/, "$1");
  const tokens = [];
  let i = 0;
  while (i < expr.length) {
    if (/\s/.test(expr[i])) { i += 1; continue; }
    const two = expr.slice(i, i + 2);
    if (two === "&&" || two === "||" || two === "==" || two === "!=" || two === "<=" || two === ">=") {
      tokens.push({ t: two });
      i += 2;
      continue;
    }
    if (expr[i] === "(" || expr[i] === ")" || expr[i] === "!" || expr[i] === "<" || expr[i] === ">") {
      tokens.push({ t: expr[i] });
      i += 1;
      continue;
    }
    if (expr[i] === "'") {
      i += 1;
      while (i < expr.length) {
        if (expr[i] === "'" && expr[i + 1] === "'") { i += 2; continue; }
        if (expr[i] === "'") { i += 1; break; }
        i += 1;
      }
      tokens.push({ t: "atom", v: "unknown" });
      continue;
    }
    const statusCall = /^(always|failure|cancelled|success)\s*\(\s*\)/i.exec(expr.slice(i));
    if (statusCall) {
      tokens.push({ t: "atom", v: statusCall[1].toLowerCase() });
      i += statusCall[0].length;
      continue;
    }
    const boolLit = /^(true|false)(?![\w.$\-])/i.exec(expr.slice(i));
    if (boolLit) {
      tokens.push({ t: "atom", v: boolLit[1].toLowerCase() });
      i += boolLit[0].length;
      continue;
    }
    const ident = /^[A-Za-z_][\w.\-[\]]*(?:\([^()]*\))?/.exec(expr.slice(i));
    if (ident) {
      if (hasStatusFunction.test(ident[0])) return true;
      tokens.push({ t: "atom", v: "unknown" });
      i += ident[0].length;
      continue;
    }
    const num = /^-?\d+(?:\.\d+)?/.exec(expr.slice(i));
    if (num) {
      tokens.push({ t: "atom", v: "unknown" });
      i += num[0].length;
      continue;
    }
    return true;
  }

  function evalState(state) {
    let pos = 0;
    const peek = () => tokens[pos];
    const next = () => tokens[pos++];
    // 3-valued truth sets: bit 1 = can be false, bit 2 = can be true; nonBool tracks non-boolean values preserved by && / ||.
    const F = 1, T = 2, U = 3;
    const parseOr = () => {
      let left = parseAnd();
      while (peek()?.t === "||") {
        next();
        const right = parseAnd();
        let bits = 0;
        if ((left.bits & F) && (right.bits & F)) bits |= F;
        if ((left.bits & T) || (right.bits & T)) bits |= T;
        left = { bits, nonBool: left.nonBool || right.nonBool };
      }
      return left;
    };
    const parseAnd = () => {
      let left = parseEq();
      while (peek()?.t === "&&") {
        next();
        const right = parseEq();
        let bits = 0;
        if ((left.bits & F) || (right.bits & F)) bits |= F;
        if ((left.bits & T) && (right.bits & T)) bits |= T;
        left = { bits, nonBool: left.nonBool || right.nonBool };
      }
      return left;
    };
    const parseEq = () => {
      let left = parseRel();
      while (peek()?.t === "==" || peek()?.t === "!=") {
        const op = next().t;
        const right = parseRel();
        if (left.nonBool || right.nonBool) {
          left = { bits: U, nonBool: false };
          continue;
        }
        let bits = 0;
        for (const a of [false, true]) {
          if (!(left.bits & (a ? T : F))) continue;
          for (const b of [false, true]) {
            if (!(right.bits & (b ? T : F))) continue;
            const eq = op === "==" ? a === b : a !== b;
            bits |= eq ? T : F;
          }
        }
        left = { bits, nonBool: false };
      }
      return left;
    };
    const parseRel = () => {
      let left = parseUnary();
      while (peek()?.t === "<" || peek()?.t === "<=" || peek()?.t === ">" || peek()?.t === ">=") {
        next();
        parseUnary();
        left = { bits: U, nonBool: false };
      }
      return left;
    };
    const parseUnary = () => {
      if (peek()?.t === "!") {
        next();
        const v = parseUnary();
        return { bits: ((v.bits & F) ? T : 0) | ((v.bits & T) ? F : 0), nonBool: false };
      }
      if (peek()?.t === "(") {
        next();
        const v = parseOr();
        if (next()?.t !== ")") throw new Error("unclosed paren");
        return v;
      }
      const tok = next();
      if (!tok || tok.t !== "atom") throw new Error("unexpected token");
      if (tok.v === "true") return { bits: T, nonBool: false };
      if (tok.v === "false") return { bits: F, nonBool: false };
      if (tok.v in state) return { bits: state[tok.v] ? T : F, nonBool: false };
      return { bits: U, nonBool: true };
    };
    const out = parseOr();
    if (pos !== tokens.length) throw new Error("trailing tokens");
    return (out.bits & T) !== 0;
  }

  try {
    return (
      evalState({ success: false, failure: true, cancelled: false, always: true }) ||
      evalState({ success: false, failure: false, cancelled: true, always: true })
    );
  } catch {
    return true;
  }
}

const runsAfterFailure = { test: conditionCanRunWithoutSuccess };
const defaultRunShell = (fields) => mappingField(mappingField(mappingField(fields, "defaults"), "run"), "shell");
const hasShellStartupOverride = (fields) => {
  const env = mappingField(fields, "env");
  return ["BASH_ENV", "ENV"].some((name) => mappingField(env, name) !== undefined);
};

// The gate counts only as a step of its own that runs the command and whose failure stops the job.
function gateStep(step, job, workflowFields) {
  const run = stepField(step, "run") ?? "";
  const shell = stepField(step, "shell") ?? defaultRunShell(job) ?? defaultRunShell(workflowFields);
  return !run.includes("\n") && yamlScalar(run) === "bash .github/scripts/release-gate.sh" &&
    stepField(step, "if") === undefined && stepField(step, "continue-on-error") === undefined &&
    (shell === undefined || yamlScalar(shell) === "bash") &&
    ![stepFields(step), job, workflowFields].some(hasShellStartupOverride);
}

const shellCheckout = new RegExp(
  String.raw`\bgit\s+(?:(?:(?:-C|-c|--git-dir|--work-tree)(?:=|\s+)${shellArgument}|--[\w-]+)\s+)*` +
  String.raw`(?:checkout|switch|restore|reset|worktree|pull|fetch)\b`,
);

function checksOutAnotherRef(step) {
  const run = stepField(step, "run") ?? "";
  if (shellCheckout.test(run.replace(/\\\r?\n/g, " "))) return true;
  if (!yamlScalar(stepField(step, "uses")).startsWith("actions/checkout@")) return false;
  const inputs = stepField(step, "with");
  const ref = mappingField(inputs, "ref");
  return mappingField(inputs, "repository") !== undefined ||
    (ref !== undefined && !/^\$\{\{\s*github\.sha\s*\}\}$/.test(yamlScalar(ref)));
}

function ungatedJobs(text) {
  const workflowFields = text.split(/^["']?jobs["']?:[ \t]*(?:#.*)?\r?\n/m)[0];
  return Object.entries(jobs(text))
    .filter(([, block]) => {
      const job = jobFields(block);
      const all = steps(block);
      const protectedStep = all.findIndex(
        (step) => readsSecret.test(decodeYamlText(step)) || productionCommand.test(decodeYamlText(step)),
      );
      const gate = all.findIndex((step) => gateStep(step, job, workflowFields));
      return (
        mappingField(job, "continue-on-error") !== undefined ||
        readsSecret.test(decodeYamlText(job)) ||
        (protectedStep >= 0 && (gate < 0 || gate >= protectedStep)) ||
        all.some((step) =>
          checksOutAnotherRef(step) ||
          ((readsSecret.test(decodeYamlText(step)) || productionCommand.test(decodeYamlText(step))) &&
            runsAfterFailure.test(stepCondition(step))),
        )
      );
    })
    .map(([name]) => name);
}

function findGateRunLine(text) {
  for (const m of text.matchAll(/^([ \t]+)(-[ \t]+)?(?:["']?run["']?)[ \t]*:[ \t]*([^\r\n]*\r?\n?)/gm)) {
    if (yamlScalar(m[3]) === "bash .github/scripts/release-gate.sh") {
      const prefix = `${m[1]}${m[2] ?? ""}`;
      const indent = `${m[1]}${" ".repeat((m[2] ?? "").length)}`;
      return { line: m[0], indent, prefix, rest: m[0].slice(prefix.length) };
    }
  }
  return null;
}

function gateBypassMutations(found) {
  const removed = found.prefix === found.indent ? "" : `${found.prefix}name: gate removed\n`;
  return [
    removed,
    `${found.prefix}if: false\n${found.indent}${found.rest}`,
    `${found.prefix}continue-on-error: true\n${found.indent}${found.rest}`,
  ];
}

test("each production job checks its commit before it reads a secret or deploys", () => {
  const text = workflow("deploy-production.yml");
  assert.deepEqual(ungatedJobs(text), []);
  const found = findGateRunLine(text);
  assert.ok(found, "deploy-production.yml must run release-gate.sh");
  for (const broken of gateBypassMutations(found)) {
    assert.notDeepEqual(ungatedJobs(text.replace(found.line, broken)), [], broken || "the gate removed");
  }
});

test("production tag condition accepts relational operators and rejects unsafe disjunctions", () => {
  assert.equal(requiresProductionTag("startsWith(github.ref, 'refs/tags/production-') && github.run_number > 0"), true);
  assert.equal(requiresProductionTag("startsWith(github.ref, 'refs/tags/production-') && github.run_attempt <= 2"), true);
  assert.equal(requiresProductionTag("startsWith(github.ref, 'refs/tags/production-') || github.run_number > 0"), false);
});

test("gate-removal matcher handles quoted, commented, and sequence-item release-gate run lines", () => {
  for (const gateStep of [
    ["    - name: Gate", '      run: "bash .github/scripts/release-gate.sh"'],
    ["    - name: Gate", "      run: 'bash .github/scripts/release-gate.sh'"],
    ["    - name: Gate", "      run: bash .github/scripts/release-gate.sh # required gate"],
    ['    - run: "bash .github/scripts/release-gate.sh" # required gate'],
    ["    - run: 'bash .github/scripts/release-gate.sh'", "      shell: bash"],
  ]) {
    const wf = [
      "jobs:",
      "  deploy_production:",
      "    steps:",
      "    - uses: actions/checkout@fixture",
      ...gateStep,
      "    - name: Deploy",
      "      env:",
      "        TOKEN: ${{ secrets.FIXTURE }}",
      "      run: python3 .github/scripts/deploy-worker.py production",
      "",
    ].join("\n");
    assert.deepEqual(ungatedJobs(wf), []);
    const found = findGateRunLine(wf);
    assert.ok(found, `expected to find gate line in ${gateStep.join(" / ")}`);
    const [removed, ...restMutations] = gateBypassMutations(found);
    const withoutGate = wf.replace(found.line, removed);
    const afterRemoval = steps(jobs(withoutGate).deploy_production);
    assert.equal(afterRemoval.length, 3, "removing gate keeps neighboring step boundaries");
    assert.equal(stepField(afterRemoval[0], "shell"), undefined, "removing gate does not attach fields to preceding step");
    for (const broken of [removed, ...restMutations]) {
      assert.notDeepEqual(ungatedJobs(wf.replace(found.line, broken)), [], broken || "the gate removed");
    }
  }
});

test("production tag condition accepts multiline plain and block scalar if: expressions", () => {
  const plainMultiline = "startsWith(github.ref, 'refs/tags/production-') &&\n      true";
  const foldedBlock = ">-\n      startsWith(github.ref, 'refs/tags/production-')\n      && true";
  assert.equal(requiresProductionTag(yamlCondition(plainMultiline)), true);
  assert.equal(requiresProductionTag(yamlCondition(foldedBlock)), true);
  const unsafeMultiline = "startsWith(github.ref, 'refs/tags/production-') ||\n      true";
  assert.equal(requiresProductionTag(yamlCondition(unsafeMultiline)), false);
});

test("indentless steps: sequence with explicit bash shell passes gate check and fails when gate is removed", () => {
  const indentless = [
    "jobs:",
    "  deploy_production:",
    "    steps:",
    "    - uses: actions/checkout@fixture",
    "    - name: Gate",
    "      shell: bash",
    "      run: bash .github/scripts/release-gate.sh",
    "    - name: Deploy",
    "      env:",
    "        TOKEN: ${{ secrets.FIXTURE }}",
    "      run: python3 .github/scripts/deploy-worker.py production",
    "",
  ].join("\n");
  assert.deepEqual(ungatedJobs(indentless), []);
  const runMatch = /^([ \t]+)(run: bash \.github\/scripts\/release-gate\.sh\r?\n)/m.exec(indentless);
  assert.ok(runMatch);
  const [run, indent] = runMatch;
  assert.notDeepEqual(ungatedJobs(indentless.replace(run, "")), []);
  assert.notDeepEqual(ungatedJobs(indentless.replace(run, `${indent}if: false\n${run}`)), []);
});

const releaseFixture = [
  "jobs:",
  "  fixture:",
  "    steps:",
  "      - uses: actions/checkout@fixture",
  "      - name: Gate",
  "        run: bash .github/scripts/release-gate.sh",
  "      - name: Deploy",
  "        env:",
  "          TOKEN: ${{ secrets.FIXTURE }}",
  "        run: python3 .github/scripts/deploy-worker.py production",
  "",
].join("\n");

for (const [name, before, after] of [
  [
    "bracket secret before the gate",
    "      - name: Gate",
    [
      "      - name: Setup",
      "        env:",
      "          TOKEN: ${{ secrets['FIXTURE'] }}",
      "        run: echo fixture",
      "      - name: Gate",
    ].join("\n"),
  ],
  ["job-level secret", "    steps:", "    env:\n      TOKEN: ${{ secrets.FIXTURE }}\n    steps:"],
  ["deploy condition that runs after failure", "      - name: Deploy", "      - name: Deploy\n        if: always()"],
  [
    "secret-reading step that runs after failure",
    "      - name: Deploy",
    [
      "      - name: Notify",
      "        if: always()",
      "        env:",
      "          TOKEN: ${{ secrets.FIXTURE }}",
      "        run: echo notify",
      "      - name: Deploy",
    ].join("\n"),
  ],
  ["custom gate shell", "      - name: Gate", "      - name: Gate\n        shell: bash -n {0}"],
  ["different checkout ref", "actions/checkout@fixture", "actions/checkout@fixture\n        with:\n          ref: fixture-ref"],
  ["another checkout repository", "actions/checkout@fixture", "actions/checkout@fixture\n        with:\n          repository: example/fixture"],
  ["different checkout ref in a flow mapping", "actions/checkout@fixture", "actions/checkout@fixture\n        with: {persist-credentials: false, ref: 'fixture-ref'}"],
  ["shell checkout after the gate", "      - name: Deploy", "      - run: git -C . checkout fixture-ref\n      - name: Deploy"],
  ["shell fetch after the gate", "      - name: Deploy", "      - run: |\n          git fetch origin fixture-ref\n      - name: Deploy"],
  ["gate step BASH_ENV", "      - name: Gate", "      - name: Gate\n        env: {BASH_ENV: ./fixture.sh}"],
  ["gate step ENV", "      - name: Gate", "      - name: Gate\n        env:\n          ENV: ./fixture.sh"],
  ["workflow BASH_ENV", "jobs:", "env:\n  BASH_ENV: ./fixture.sh\njobs:"],
  ["job ENV", "    steps:", "    env: {ENV: ./fixture.sh}\n    steps:"],
  ["workflow default gate shell", "jobs:", "defaults:\n  run:\n    shell: bash -n {0}\njobs:"],
  ["job default gate shell", "    steps:", "    defaults: {run: {shell: 'bash -n {0}'}}\n    steps:"],
  ["folded failure condition", "      - name: Deploy", "      - name: Deploy\n        if: >- # fixture\n          ${{ failure() &&\n              inputs.fixture }}"],
  ["literal failure condition", "      - name: Deploy", "      - name: Deploy\n        if: |\n          ${{ cancelled() ||\n              failure() }}"],
  ["multiline plain-scalar failure condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ inputs.fixture ||\n          failure() }}"],
  ["multiline quoted failure condition", "      - name: Deploy", "      - name: Deploy\n        if: \"${{ inputs.fixture ||\n          failure() }}\""],
  ["unicode-escaped quoted failure condition", "      - name: Deploy", "      - name: Deploy\n        if: \"\\u0066ailure() ||\n          inputs.fixture\""],
  ["hex-escaped quoted failure condition", "      - name: Deploy", "      - name: Deploy\n        if: \"\\x66ailure() || inputs.fixture\""],
  ["line-continued quoted failure condition", "      - name: Deploy", "      - name: Deploy\n        if: \"fail\\\n          ure() || inputs.fixture\""],
  ["negated success condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ !success() }}"],
  ["equality false success condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ success() == false }}"],
  ["inequality true success condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ success() != true }}"],
  ["reversed equality false success condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ false == success() }}"],
  ["disjunction with success condition", "      - name: Deploy", "      - name: Deploy\n        if: ${{ success() || inputs.fixture }}"],
  ["multiline always condition", "      - name: Deploy", "      - name: Deploy\n        if: >\n          ${{ always() }}"],
  ["escaped quoted if key", "      - name: Deploy", "      - name: Deploy\n        \"i\\u0066\": always()"],
  ["escaped secret reference before the gate", "      - name: Gate", "      - run: echo fixture\n        env:\n          TOKEN: \"${{ \\u0073ecrets.FIXTURE }}\"\n      - name: Gate"],
]) {
  test(`release gate rejects ${name}`, () => {
    assert.ok(releaseFixture.includes(before));
    assert.deepEqual(ungatedJobs(releaseFixture.replace(before, after)), ["fixture"]);
  });
}

test("release gate accepts explicit bash over an inherited shell", () => {
  const text = releaseFixture
    .replace("jobs:", "defaults:\n  run:\n    shell: bash -n {0}\njobs:")
    .replace("      - name: Gate", "      - name: Gate\n        shell: bash");
  assert.deepEqual(ungatedJobs(text), []);
});

test("release gate accepts an explicit event SHA and a success-only condition", () => {
  const text = releaseFixture
    .replace("actions/checkout@fixture", "actions/checkout@fixture\n        with: {ref: '${{ github.sha }}'}")
    .replace("      - name: Deploy", "      - name: Deploy\n        if: >-\n          ${{ success() &&\n              inputs.fixture }}");
  assert.deepEqual(ungatedJobs(text), []);
  const plainMultiline = releaseFixture.replace(
    "      - name: Deploy",
    "      - name: Deploy\n        if: ${{ inputs.fixture &&\n          success() }}",
  );
  assert.deepEqual(ungatedJobs(plainMultiline), []);
  const successNotCancelled = releaseFixture.replace(
    "      - name: Deploy",
    "      - name: Deploy\n        if: ${{ success() && !cancelled() }}",
  );
  assert.deepEqual(ungatedJobs(successNotCancelled), []);
});

test("release gate allows cleanup after failure", () => {
  const cleanup = "      - if: always()\n        run: echo cleanup\n";
  assert.deepEqual(ungatedJobs(releaseFixture), []);
  assert.deepEqual(ungatedJobs(releaseFixture + cleanup), []);
});

test("release gate catches YAML-escaped job-level secrets and quoted job IDs", () => {
  const escapedJobSecret = releaseFixture.replace(
    "    steps:",
    '    env:\n      TOKEN: "${{ \\u0073ecrets.FIXTURE }}"\n    steps:',
  );
  assert.deepEqual(ungatedJobs(escapedJobSecret), ["fixture"]);

  const quotedJobIdUngated = releaseFixture
    .replace("  fixture:", '  "fixture":')
    .replace("        run: bash .github/scripts/release-gate.sh\n", "");
  assert.deepEqual(ungatedJobs(quotedJobIdUngated), ["fixture"]);

  const escapedQuotedJobId = releaseFixture
    .replace("  fixture:", '  "\\u0066ixture":')
    .replace("        run: bash .github/scripts/release-gate.sh\n", "");
  assert.deepEqual(ungatedJobs(escapedQuotedJobId), ["fixture"]);

  const quotedContinueOnError = releaseFixture.replace(
    "    steps:",
    '    "continue-on-error": true\n    steps:',
  );
  assert.deepEqual(ungatedJobs(quotedContinueOnError), ["fixture"]);

  const quotedProdJob = `on: push\njobs:\n  "fixture":\n    environment: production\n    steps:\n      - run: echo fixture\n`;
  assert.equal(deploysProduction(quotedProdJob), true);
  assert.equal(reachesProduction(quotedProdJob), true);
});

test("policy checks resist non-boolean || comparisons, 4-space/__proto__ jobs, escaped dispatches, tag || true, and bracket secrets", () => {
  const nonBoolCond = releaseFixture.replace(
    "      - name: Deploy\n",
    "      - name: Deploy\n        if: ${{ ('fixture' || always()) != true }}\n",
  );
  assert.deepEqual(ungatedJobs(nonBoolCond), ["fixture"]);

  const fourSpaceJob = "on: push\njobs:\n    fixture:\n      environment: production\n      steps:\n        - run: echo fixture\n";
  assert.equal(deploysProduction(fourSpaceJob), true);
  assert.equal(reachesProduction(fourSpaceJob), true);

  const protoJob = "on: push\njobs:\n  __proto__:\n    environment: production\n    steps:\n      - run: echo fixture\n";
  assert.equal(deploysProduction(protoJob), true);
  assert.equal(reachesProduction(protoJob), true);

  const escapedDispatch = 'on: push\njobs:\n  fixture:\n    steps:\n      - run: "gh workflow run \\u0064eploy-production.yml"\n';
  assert.equal(reachesProduction(escapedDispatch), true);

  assert.equal(requiresProductionTag("startsWith(github.ref, 'refs/tags/production-')"), true);
  assert.equal(requiresProductionTag("startsWith(github.ref, 'refs/tags/production-') || true"), false);

  const bracketJobSecret = "on: push\njobs:\n  fixture:\n    env:\n      TOKEN: ${{ secrets['FIXTURE'] }}\n    steps:\n      - run: echo hi\n";
  assert.match(decodeYamlText(mappingField(jobFields(jobs(bracketJobSecret).fixture), "env") ?? ""), readsSecret);
});

test("policy checks preserve job fields after steps and step column alignment across YAML layouts", () => {
  // CodeRabbit line 245: environment declared after steps:
  const envAfterSteps = [
    "on: push",
    "jobs:",
    "  fixture:",
    "    steps:",
    "      - run: echo fixture",
    "    environment:",
    "      name: production",
    "",
  ].join("\n");
  assert.equal(deploysProduction(envAfterSteps), true);
  assert.equal(reachesProduction(envAfterSteps), true);

  // Independent review 53102499300: 4-space indented job with valid gate stays valid
  const fourSpaceValid = releaseFixture
    .split("\n")
    .map((line) => (line.startsWith("  ") ? `  ${line}` : line))
    .join("\n");
  assert.deepEqual(ungatedJobs(fourSpaceValid), []);

  // CodeRabbit line 449: indentless steps sequence preserves sibling shell field column
  const indentlessBadShell = [
    "jobs:",
    "  fixture:",
    "    steps:",
    "    - uses: actions/checkout@fixture",
    "    - name: Gate",
    "      run: bash .github/scripts/release-gate.sh",
    "      shell: sh",
    "    - name: Deploy",
    "      env:",
    "        TOKEN: ${{ secrets.FIXTURE }}",
    "      run: python3 .github/scripts/deploy-worker.py production",
    "",
  ].join("\n");
  assert.deepEqual(ungatedJobs(indentlessBadShell), ["fixture"]);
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

const SKIP_DIRS = new Set([".git", "target", "node_modules", ".t3", "__pycache__"]);

function walkFiles(baseDir, predicate, found = []) {
  if (!existsSync(baseDir)) return found;
  for (const entry of readdirSync(baseDir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (SKIP_DIRS.has(entry.name)) continue;
      walkFiles(join(baseDir, entry.name), predicate, found);
    } else if (entry.isFile()) {
      const fullPath = join(baseDir, entry.name);
      if (predicate(fullPath, entry.name)) found.push(fullPath);
    }
  }
  return found;
}

function stripInlineTomlComment(line) {
  let quote = null;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (quote === '"') {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === '"') quote = null;
    } else if (quote === "'") {
      if (ch === "'") quote = null;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (ch === "#") {
      return line.slice(0, i);
    }
  }
  return line;
}

function parsePinnedToolchainChannel(tomlText) {
  let section = null;
  const channels = [];
  for (const rawLine of tomlText.split(/\r?\n/)) {
    const line = stripInlineTomlComment(rawLine).trim();
    if (!line) continue;
    const headerMatch = /^\[([^\]]+)\]$/.exec(line);
    if (headerMatch) {
      section = headerMatch[1].trim();
      continue;
    }
    if (section !== "toolchain") continue;
    const keyMatch = /^channel\s*=\s*(.+)$/.exec(line);
    if (keyMatch) channels.push(keyMatch[1].trim());
  }
  assert.equal(
    channels.length,
    1,
    `rust-toolchain.toml must declare channel once under [toolchain], found ${channels.length}`,
  );
  const quoted = /^"([^"]*)"$|^'([^']*)'$/.exec(channels[0]);
  assert.ok(quoted, `rust-toolchain.toml channel must be a quoted string, got ${channels[0]}`);
  const channel = quoted[1] ?? quoted[2];
  assert.match(
    channel,
    /^\d+\.\d+\.\d+$/,
    `rust-toolchain.toml must pin [toolchain].channel to an exact X.Y.Z release, got ${JSON.stringify(channel)}`,
  );
  return channel;
}

function parseStepsBlocks(text) {
  const lines = text.split(/\r?\n/);
  const blocks = [];
  for (let i = 0; i < lines.length; i += 1) {
    const match = /^( *)steps:\s*(?:#.*)?$/.exec(lines[i]);
    if (!match) continue;
    const stepsIndent = match[1].length;
    const blockLines = [];
    for (i += 1; i < lines.length; i += 1) {
      const line = lines[i];
      if (line.trim() === "") {
        blockLines.push(line);
        continue;
      }
      const indent = /^ */.exec(line)[0].length;
      const isSameIndentSeqItem = indent === stepsIndent && line.slice(indent).startsWith("- ");
      if (indent < stepsIndent || (indent === stepsIndent && !isSameIndentSeqItem)) {
        i -= 1;
        break;
      }
      blockLines.push(line);
    }
    const firstItem = blockLines.find((line) => /^\s*- /.test(line));
    if (!firstItem) continue;
    const itemIndent = /^ */.exec(firstItem)[0].length;
    const itemStart = new RegExp(`^ {${itemIndent}}- `);
    const items = [];
    let current = null;
    for (const line of blockLines) {
      if (itemStart.test(line)) {
        if (current) items.push(current.join("\n"));
        current = [line];
      } else if (current) {
        current.push(line);
      }
    }
    if (current) items.push(current.join("\n"));
    blocks.push(items);
  }
  return blocks;
}

function extractWithToolchain(step) {
  const lines = step.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const withMatch = /^( *)with:(.*)$/.exec(lines[i]);
    if (!withMatch) continue;
    const inline = stripInlineTomlComment(withMatch[2]).trim();
    if (inline) {
      const inlineMatch = /\btoolchain\s*:\s*([^,}\n]+)/.exec(inline);
      if (inlineMatch) return inlineMatch[1].trim().replace(/^["']|["']$/g, "");
      return null;
    }
    const withIndent = withMatch[1].length;
    for (let j = i + 1; j < lines.length; j += 1) {
      const line = lines[j];
      if (line.trim() === "") continue;
      if (/^ */.exec(line)[0].length <= withIndent) break;
      const tcMatch = /^\s*toolchain:\s*(.*)$/.exec(line);
      if (tcMatch) {
        return stripInlineTomlComment(tcMatch[1]).trim().replace(/^["']|["']$/g, "");
      }
    }
  }
  return null;
}

const RUST_TOOLCHAIN_ACTION = /(?:^|\/)(?:[^/]*rust[^/]*toolchain[^/]*|toolchain|setup-rust)$/i;
const STEP_OUTPUT_EXPR = /^\$\{\{\s*steps\.([A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+\s*\}\}$/;
const RUST_PROXIES = "cargo|rustc|rustdoc|rustfmt|cargo-fmt|cargo-clippy|clippy-driver|rustup";
const UNPINNED_COMMAND_RULES = [
  {
    pattern: /\brustup\s+(?:-\S+\s+)*(?:toolchain\s+install|install|default|override\s+set|update|run)\b/,
    hint: "installs or switches Rust directly; use ./.github/actions/setup-ci-deps so rust-toolchain.toml is the single source",
  },
  {
    pattern: /["']rustup["']\s*,\s*["'](?:toolchain|install|default|override|update|run)["']/,
    hint: "installs or switches Rust directly; follow rust-toolchain.toml instead",
  },
  {
    pattern: /\brustup\b[^\n;|&]*--toolchain(?:=|\s)/,
    hint: "overrides rust-toolchain.toml via --toolchain",
  },
  {
    pattern: /["']rustup["'][^\]]*["']--toolchain(?:=[^"']*)?["']/,
    hint: "overrides rust-toolchain.toml via --toolchain",
  },
  {
    pattern: new RegExp(`\\b(?:${RUST_PROXIES})\\s+["']?\\+[^\\s"'\`,;)\\]]+`),
    hint: "overrides rust-toolchain.toml via +toolchain",
  },
  {
    pattern: new RegExp(`["'](?:${RUST_PROXIES})["']\\s*,\\s*["']\\+[^"']+["']`),
    hint: "overrides rust-toolchain.toml via +toolchain",
  },
  {
    pattern: /\bRUSTUP_TOOLCHAIN\s*=/,
    hint: "sets RUSTUP_TOOLCHAIN, which overrides rust-toolchain.toml",
  },
  {
    pattern: /^\s*RUSTUP_TOOLCHAIN\s*:/m,
    hint: "sets RUSTUP_TOOLCHAIN in env, which overrides rust-toolchain.toml",
  },
  {
    pattern: /["']RUSTUP_TOOLCHAIN["']\s*(?:\]\s*=|:)|\b(?:setdefault|putenv)\(\s*["']RUSTUP_TOOLCHAIN["']/,
    hint: "sets RUSTUP_TOOLCHAIN, which overrides rust-toolchain.toml",
  },
  {
    pattern: /\b(?:sh|win)\.rustup\.rs\b/,
    hint: "installs rustup directly instead of using ./.github/actions/setup-ci-deps",
  },
];

function rustToolchainActionViolations(file, text) {
  const violations = [];
  for (const block of parseStepsBlocks(text)) {
    const priorSteps = new Map();
    for (const step of block) {
      const usesMatch = /^\s*-?\s*uses:\s*([^\s#]+)/m.exec(step);
      if (usesMatch) {
        const ref = usesMatch[1].replace(/^["']|["']$/g, "");
        const repo = ref.split("@")[0];
        if (!ref.startsWith("./") && !ref.startsWith("$/") && RUST_TOOLCHAIN_ACTION.test(repo)) {
          const toolchain = extractWithToolchain(step);
          const expr = toolchain ? STEP_OUTPUT_EXPR.exec(toolchain) : null;
          if (!toolchain) {
            violations.push(
              `${file}: ${ref} must pass a toolchain read from rust-toolchain.toml (or use ./.github/actions/setup-ci-deps)`,
            );
          } else if (!expr) {
            violations.push(
              `${file}: ${ref} sets toolchain to ${JSON.stringify(toolchain)}; read the pin from rust-toolchain.toml (or use ./.github/actions/setup-ci-deps)`,
            );
          } else {
            const sourceStep = priorSteps.get(expr[1]);
            const sourceCode = sourceStep
              ? sourceStep.split(/\r?\n/).map(stripInlineTomlComment).join("\n")
              : "";
            if (!/\brust-toolchain\.toml\b/.test(sourceCode)) {
              violations.push(
                `${file}: ${ref} reads steps.${expr[1]}, which does not read rust-toolchain.toml`,
              );
            }
          }
        }
      }
      const idMatch = /^\s*-?\s*id:\s*([^\s#]+)/m.exec(step);
      if (idMatch) priorSteps.set(idMatch[1].replace(/^["']|["']$/g, ""), step);
    }
  }
  return violations;
}

function unpinnedRustCommandViolations(file, text) {
  const code = text.replace(/^\s*(?:#|\/\/).*\n/gm, "").replace(/\\\r?\n/g, " ");
  const violations = [];
  for (const { pattern, hint } of UNPINNED_COMMAND_RULES) {
    const match = pattern.exec(code);
    if (match) violations.push(`${file}: ${JSON.stringify(match[0].trim())} ${hint}`);
  }
  return violations;
}

const actions = walkFiles(join(__dirname, "..", "actions"), (_, name) => /^action\.ya?ml$/.test(name))
  .sort()
  .map((fullPath) => ({
    file: relative(root, fullPath),
    text: stripCommentLines(readFileSync(fullPath, "utf8")),
  }));

const automationScripts = [
  ...walkFiles(
    join(__dirname, "..", "scripts"),
    (fullPath, name) => !name.endsWith(".test.cjs") && !relative(__dirname, fullPath).startsWith("tests"),
  ),
  ...walkFiles(join(root, "scripts"), () => true),
  ...walkFiles(join(root, ".githooks"), () => true),
  ...(existsSync(join(root, "Makefile")) ? [join(root, "Makefile")] : []),
]
  .sort()
  .map((fullPath) => ({
    file: relative(root, fullPath),
    text: readFileSync(fullPath, "utf8"),
  }));

test("rust-toolchain.toml is the sole toolchain file and pins an exact X.Y.Z release", () => {
  const found = walkFiles(root, (_, name) => name === "rust-toolchain" || name === "rust-toolchain.toml")
    .map((fullPath) => relative(root, fullPath))
    .sort();
  assert.deepEqual(
    found,
    ["rust-toolchain.toml"],
    `expected only root rust-toolchain.toml, found ${JSON.stringify(found)}`,
  );
  parsePinnedToolchainChannel(readFileSync(join(root, "rust-toolchain.toml"), "utf8"));
});

test("workflows, actions, and automation scripts follow rust-toolchain.toml and never ask for an unpinned Rust release", () => {
  const violations = [];
  for (const { file, text } of workflows) {
    const rel = `.github/workflows/${file}`;
    violations.push(...rustToolchainActionViolations(rel, text));
    violations.push(...unpinnedRustCommandViolations(rel, text));
  }
  for (const { file, text } of actions) {
    violations.push(...rustToolchainActionViolations(file, text));
    violations.push(...unpinnedRustCommandViolations(file, text));
  }
  for (const { file, text } of automationScripts) {
    violations.push(...unpinnedRustCommandViolations(file, text));
  }
  assert.deepEqual(violations, [], violations.join("\n"));
});

test("Rust toolchain pin checks reject unpinned releases and accept pinned setups", () => {
  assert.equal(parsePinnedToolchainChannel('[toolchain]\nchannel = "1.100.1" # pinned\n'), "1.100.1");
  for (const bad of [
    '[toolchain]\nchannel = "stable"\n',
    "[toolchain]\nchannel = 'beta'\n",
    '[toolchain]\nchannel = "nightly-2026-12-25"\n',
    '[toolchain]\nchannel = "1.100"\n',
    '[toolchain]\nchannel = "1.100.1-x86_64-unknown-linux-gnu"\n',
    '[other]\nchannel = "1.100.1"\n',
    '[toolchain]\nchannel = "1.100.1"\nchannel = "1.101.0"\n',
  ]) {
    assert.throws(() => parsePinnedToolchainChannel(bad), `expected rejection for ${JSON.stringify(bad)}`);
  }

  for (const badAction of [
    "runs:\n  using: composite\n  steps:\n    - uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8\n      with:\n        toolchain: stable\n",
    "runs:\n  using: composite\n  steps:\n    - uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8\n      with:\n        toolchain: 1.100.1\n",
    "runs:\n  using: composite\n  steps:\n    - uses: dtolnay/rust-toolchain@stable\n",
    "jobs:\n  build:\n    steps:\n    - uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8\n      with: # comment\n        toolchain: stable\n",
    "runs:\n  using: composite\n  steps:\n    - id: pin\n      run: echo channel=stable >> $GITHUB_OUTPUT # rust-toolchain.toml\n    - uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8\n      with:\n        toolchain: ${{ steps.pin.outputs.channel }}\n",
  ]) {
    assert.ok(rustToolchainActionViolations("fixture.yml", badAction).length > 0);
  }

  assert.deepEqual(
    rustToolchainActionViolations(
      "fixture.yml",
      "runs:\n  using: composite\n  steps:\n    - id: rust\n      run: cat rust-toolchain.toml\n    - uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8\n      with: # keep pinned\n        toolchain: ${{ steps.rust.outputs.version }}\n",
    ),
    [],
  );

  for (const badCommand of [
    "rustup toolchain install stable --profile minimal\n",
    "rustup install --profile minimal nightly\n",
    "rustup \\\n  default stable\n",
    "rustup update\n",
    "rustup target add --toolchain stable wasm32-unknown-unknown\n",
    "cargo +stable install worker-build --version 0.9.0 --locked\n",
    'subprocess.run(["cargo", "+stable", "run", "--locked"])\n',
    "RUSTUP_TOOLCHAIN=stable worker-build --release .\n",
    'process.env.RUSTUP_TOOLCHAIN = "stable"\n',
    'os.environ.setdefault("RUSTUP_TOOLCHAIN", "stable")\n',
    "env:\n  RUSTUP_TOOLCHAIN: stable\n",
    "curl https://sh.rustup.rs | sh -s -- -y\n",
  ]) {
    assert.ok(
      unpinnedRustCommandViolations("fixture", badCommand).length > 0,
      `expected rejection for ${JSON.stringify(badCommand)}`,
    );
  }

  assert.deepEqual(
    unpinnedRustCommandViolations(
      "fixture",
      [
        "rustup target add wasm32-unknown-unknown",
        "cargo test --workspace --locked",
        "unset RUSTUP_TOOLCHAIN",
        'env.pop("RUSTUP_TOOLCHAIN", None)',
        'echo "release_channel=stable" >> "$GITHUB_OUTPUT"',
      ].join("\n"),
    ),
    [],
  );
});
