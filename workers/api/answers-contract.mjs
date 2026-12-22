import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { resolve } from "node:path";
import { after, before, beforeEach, test } from "node:test";

const { Miniflare, Response } = await import(process.env.MINIFLARE_MODULE ?? "miniflare");

const ownerKey = "fixture-owner-key";
const serviceKey = "fixture-service-key";
const isrc = "USSM19900543";
const section = { total: 0, items: [] };
const answer = {
  albums: section,
  tracks: section,
  artists: section,
  playlists: section,
  stories: section,
};

let calls;
let refuse;
let runtime;
let worker;

async function get(path, key = ownerKey) {
  const response = await worker.fetch(`https://fixture.invalid${path}`, {
    headers: { Authorization: `Bearer ${key}` },
  });
  return { status: response.status, body: await response.json() };
}

const everySection = (term) =>
  ["album", "track", "artist", "playlist", "story"].map((type) => `/v1/search?q=${term}&type=${type}`);

before(async () => {
  const build = resolve("workers/api/build");
  runtime = new Miniflare({
    modules: true,
    modulesRules: [{ type: "CompiledWasm", include: ["**/*.wasm"] }],
    scriptPath: resolve(build, "index.js"),
    compatibilityDate: "2026-03-01",
    outboundService: (request) => {
      calls.push(new URL(request.url).pathname.replace("/api.json/0.2/", ""));
      return refuse ? Response.json({}, { status: 404 }) : Response.json(answer);
    },
    bindings: {
      APP_NAME: "Fixture Catalog",
      OWNER_API_KEY: ownerKey,
      QOBUZ_APP_ID: "111111111",
      KEY_POLICIES: JSON.stringify({
        "svc-fixture": {
          key_sha256: createHash("sha256").update(serviceKey).digest("hex"),
          scopes: ["catalog"],
          max_jobs_in_flight: 1,
        },
      }),
    },
    durableObjects: { JOB_LEDGER: { className: "JobLedger", useSQLite: true } },
    kvNamespaces: ["CREDENTIALS"],
    ratelimits: { REQUEST_LIMIT: { namespace_id: "1", simple: { limit: 60, period: 60 } } },
  });
  worker = await runtime.getWorker();
});

beforeEach(() => {
  calls = [];
  refuse = false;
});

after(() => runtime?.dispose());

test("one store answer serves every section of a search, for one API key", async () => {
  for (const path of everySection("sections")) assert.equal((await get(path)).status, 200, path);
  assert.deepEqual(calls, ["catalog/search"]);
  for (const path of everySection("sections")) await get(path, serviceKey);
  assert.deepEqual(calls, ["catalog/search", "catalog/search"]);
  await get("/v1/search?q=sections&type=track&offset=25");
  assert.equal(calls.length, 3);
});

test("one store answer serves every option of a match", async () => {
  for (const options of ["", "&limit=1", "&limit=50&duration=200", "&explicit=true"]) {
    assert.equal((await get(`/v1/match?isrc=${isrc}${options}`)).status, 200, options);
  }
  assert.deepEqual(calls, ["track/search"]);
});

test("requests that overlap share one call and its failure, and a failure is not kept", async () => {
  const shared = await Promise.all(everySection("overlap").map((path) => get(path)));
  assert.ok(shared.every(({ status }) => status === 200));
  assert.deepEqual(calls, ["catalog/search"]);

  refuse = true;
  const failed = await Promise.all(everySection("refused").map((path) => get(path)));
  assert.ok(failed.every(({ status }) => status === 404));
  assert.equal(calls.length, 2);

  refuse = false;
  assert.equal((await get("/v1/search?q=refused&type=track")).status, 200);
  assert.equal(calls.length, 3);
});
