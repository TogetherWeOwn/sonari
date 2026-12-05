// Run against the normal Worker package. Each named edge has its own isolate
// cache and they all call the same ledger and KV bindings.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";

const { Miniflare, Response } = await import(process.env.MINIFLARE_MODULE ?? "miniflare");

const oldApp = "111111111";
const newApp = "222222222";
const ownerKey = "fixture-owner-key";
const oldToken = "fixture-old-session";
const newToken = "fixture-new-session";
const edges = ["edge-a", "edge-b", "edge-c"];
const auth = { Authorization: `Bearer ${ownerKey}` };

function burst() {
  const { promise, resolve } = Promise.withResolvers();
  let arrivals = 0;
  return async () => {
    if (++arrivals === edges.length) resolve();
    await promise;
  };
}

// Let only the coordinator see transient writes fail. The test can still
// inspect the real KV namespace through Miniflare.
const ledgerEntry = `
import { JobLedger as ProductionLedger } from "./index.js";
export { default } from "./index.js";

export class JobLedger {
  constructor(state, env) {
    let remainingFailures = 2;
    const kv = env.CREDENTIALS;
    const credentials = new Proxy(kv, {
      get(target, property) {
        if (property === "put") {
          return async (...args) => {
            if (args[0].startsWith("owner-session-v1-") && remainingFailures > 0) {
              remainingFailures--;
              throw new Error("Synthetic KV outage");
            }
            return target.put(...args);
          };
        }
        const value = target[property];
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
    this.ledger = new ProductionLedger(state, { ...env, CREDENTIALS: credentials });
  }

  fetch(request) {
    return this.ledger.fetch(request);
  }
}
`;

test("concurrent upstream 401s share each refresh across isolates", { timeout: 45_000 }, async () => {
  const counts = { version: 0, bundle: 0, login: 0, rejectedApp: 0, rejectedToken: 0 };
  const rejectedApps = burst();
  let rejectedSessions = burst();
  let expireLogin = false;
  const outboundService = async (request) => {
    const url = new URL(request.url);
    const app = request.headers.get("X-App-Id");
    const token = request.headers.get("X-User-Auth-Token");
    const json = (body, status = 200) => Response.json(body, { status });
    const deny = (message) => json({ message }, 401);
    switch (url.host + url.pathname) {
      case "play.qobuz.com/login":
        counts.version++;
        return new Response('<script src="/resources/fixture-v2/bundle.js"></script>');
      case "play.qobuz.com/resources/fixture-v2/bundle.js":
        counts.bundle++;
        return new Response(`production:{api:{appId:"${newApp}"}}`);
      case "www.qobuz.com/api.json/0.2/catalog/search":
        if (app === oldApp) {
          counts.rejectedApp++;
          await rejectedApps();
          return deny("Invalid app id");
        }
        assert.equal(app, newApp);
        if (url.searchParams.get("query")?.startsWith("session-")) {
          if (token === oldToken) {
            counts.rejectedToken++;
            await rejectedSessions();
            return deny("Invalid token");
          }
          assert.equal(token, newToken);
        }
        return json({ tracks: { total: 0, items: [] } });
      case "www.qobuz.com/api.json/0.2/user/get":
        if (token === (expireLogin ? newToken : oldToken)) {
          counts.rejectedToken++;
          await rejectedSessions();
          return deny("Invalid token");
        }
        assert.equal(token, newToken);
        return json({ id: 1 });
      case "www.qobuz.com/api.json/0.2/user/login":
        if (app === oldApp) return deny("Invalid app id");
        counts.login++;
        assert.equal(app, newApp);
        assert.equal(token, expireLogin ? newToken : oldToken);
        assert.equal(request.method, "POST");
        assert.equal(await request.text(), "extra=partner");
        return expireLogin ? deny("Invalid token") : json({ user_auth_token: newToken });
      default:
        throw new Error(`Unexpected fixture endpoint ${url.host}${url.pathname}`);
    }
  };

  const coordinator = "ledger";
  const storageDir = await mkdtemp(resolve(tmpdir(), "refresh-contract-"));
  const build = resolve("workers/api/build");
  const options = {
    kvPersist: resolve(storageDir, "kv"),
    durableObjectsPersist: resolve(storageDir, "do"),
    workers: [coordinator, ...edges, "cold-edge", "retry-edge", "expired-edge"].map((name) => ({
      name,
      ...name === coordinator ? {
        modulesRoot: build,
        modules: [
          { type: "ESModule", path: resolve(build, "fixture-ledger.js"), contents: ledgerEntry },
          { type: "ESModule", path: resolve(build, "index.js") },
          { type: "CompiledWasm", path: resolve(build, "index_bg.wasm") },
        ],
      } : {
        modules: true,
        modulesRules: [{ type: "CompiledWasm", include: ["**/*.wasm"] }],
        scriptPath: resolve(build, "index.js"),
      },
      compatibilityDate: "2026-03-01",
      outboundService,
      bindings: {
        APP_NAME: "Fixture Catalog",
        OWNER_API_KEY: ownerKey,
        QOBUZ_APP_ID: oldApp,
        QOBUZ_USER_AUTH_TOKEN: oldToken,
        UPSTREAM_USER_AUTH_TOKEN: oldToken,
      },
      durableObjects: {
        JOB_LEDGER: { className: "JobLedger", scriptName: coordinator, useSQLite: true },
      },
      kvNamespaces: { CREDENTIALS: "refresh-fixtures" },
      ratelimits: { REQUEST_LIMIT: { namespace_id: "1", simple: { limit: 60, period: 60 } } },
    })),
  };
  let runtime;

  async function get(name, path, status = 200) {
    const edge = await runtime.getWorker(name);
    const response = await edge.fetch(`https://fixture.invalid${path}`, { headers: auth });
    const body = await response.json();
    assert.equal(response.status, status, JSON.stringify(body));
    return body;
  }

  try {
    runtime = new Miniflare(options);
    const kv = await runtime.getKVNamespace("CREDENTIALS", coordinator);
    const refreshed_at = Date.now() - 1_000;
    const sessionKey = "owner-session-v1-" + createHash("sha256")
      .update("token\0").update(oldToken).digest("hex");
    await kv.put(sessionKey, JSON.stringify({
      refreshed_at,
      session: { token: oldToken, user: null },
    }));

    await Promise.all(edges.map((edge) => get(edge, `/v1/search?q=${edge}&type=track`)));
    await get("cold-edge", "/v1/search?q=cold&type=track");
    assert.equal(counts.rejectedApp, edges.length + 1);
    assert.equal(counts.version, 1);
    assert.equal(counts.bundle, 1);
    const bundle = await kv.get("upstream-credentials-v1", { type: "json" });
    assert.equal(bundle.app_id, newApp);

    await Promise.all(edges.map((edge) => get(edge, `/v1/search?q=session-${edge}&type=track`)));
    const sessions = await Promise.all(edges.map((edge) => get(edge, "/v1/session/status")));
    assert.equal(counts.rejectedToken, edges.length);
    assert.equal(counts.login, 1);
    const generation = sessions[0].refreshed_at_ms;
    assert.ok(generation > refreshed_at);
    assert.ok(sessions.every((session) => session.active && session.refreshed_at_ms === generation));
    assert.equal((await kv.get(sessionKey, { type: "json" })).refreshed_at, refreshed_at);
    const coldSession = await get("cold-edge", "/v1/session/status");
    assert.equal(coldSession.refreshed_at_ms, generation);
    await delay(5_100);
    const retried = await get("retry-edge", "/v1/session/status");
    assert.equal(retried.refreshed_at_ms, generation);
    assert.equal((await kv.get(sessionKey, { type: "json" })).refreshed_at, generation);
    assert.equal(counts.login, 1);

    expireLogin = true;
    rejectedSessions = burst();
    const expired = await Promise.all(edges.map((edge) => get(edge, "/v1/session/status", 503)));
    const cold = await get("expired-edge", "/v1/session/status", 503);
    assert.equal(counts.rejectedToken, edges.length * 2);
    assert.equal(counts.login, 2);
    assert.equal(counts.version, 1);
    assert.equal(counts.bundle, 1);
    assert.ok([...expired, cold].every((body) => body.error.code === "session_expired"));

    await get("cold-edge", "/refresh", 404);

    // Simulate a KV replica lagging behind the coordinator's last publication.
    await kv.put("upstream-credentials-v1", JSON.stringify({
      ...bundle,
      app_id: oldApp,
      fetched_at: bundle.fetched_at - 1,
    }));
    await runtime.dispose();
    runtime = new Miniflare(options);

    const stale = await get("cold-edge", "/v1/search?q=after-reset&type=track", 503);
    assert.equal(stale.error.code, "upstream_credentials_unavailable");
    const stillExpired = await get("cold-edge", "/v1/session/status", 503);
    assert.equal(stillExpired.error.code, "session_expired");
    assert.equal(counts.version, 1);
    assert.equal(counts.bundle, 1);
    assert.equal(counts.login, 2);
  } finally {
    try {
      await runtime?.dispose();
    } finally {
      await rm(storageDir, { recursive: true, force: true });
    }
  }
});
