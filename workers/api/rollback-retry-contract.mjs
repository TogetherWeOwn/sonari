import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const miniflare = process.env.MINIFLARE_MODULE
  ? await import(process.env.MINIFLARE_MODULE)
  : require("miniflare");
const { Log, LogLevel, Miniflare, Response, convertV4MiniflareOptions } = miniflare;

const here = (path) => fileURLToPath(new URL(path, import.meta.url));
const buildDir = resolve(process.env.WORKER_BUILD_DIR ?? here("build"));
const seedBuildDir = resolve(process.env.SEED_WORKER_BUILD_DIR ?? buildDir);
const wrangler = await readFile(here("wrangler.toml"), "utf8");
const media = (name) => readFile(here(`../../crates/core/src/tagger/testdata/${name}`));
const flacAudio = await media("input.flac");
const coverImage = await media("cover.png");
const sha256 = (text) => createHash("sha256").update(text).digest("hex");

const ORIGIN = "https://api.example";
const CALLBACK = "https://callback.example/done";
const OWNER = "fixture-owner-key";
const SERVICE = "fixture-service-key";
const POLICIES = {
  service: {
    key_sha256: sha256(SERVICE),
    scopes: ["catalog", "download"],
    max_jobs_in_flight: 16,
    callback_urls: [CALLBACK],
    callback_signing_key: "fixture-callback-signing-key-0123456789",
  },
};

const FIXTURE_ENTRY = `
import { WorkerEntrypoint } from "cloudflare:workers";
import * as compiled from "./index.js";

const QUEUES = new Set(["JOBS", "JOBS_COPY", "JOBS_LIVE", "JOBS_LIVE_2"]);
const lab = { queueMessages: 0, storageFault: null };

const wrapStorage = (storage) => new Proxy(storage, {
  get(target, prop) {
    if (prop === "get") {
      return (key, ...rest) => {
        if (lab.storageFault) {
          const keys = Array.isArray(key) ? key : [key];
          if (keys.some((item) => typeof item === "string" && item.startsWith(lab.storageFault.prefix))) {
            return Promise.reject(new Error("synthetic storage read failure: " + String(key)));
          }
        }
        return target.get(key, ...rest);
      };
    }
    const value = Reflect.get(target, prop, target);
    return typeof value === "function" && prop !== "constructor" ? value.bind(target) : value;
  },
});

const wrapEnv = (bindings) => new Proxy(bindings, {
  get(target, name) {
    const value = target[name];
    if (name === "REQUEST_LIMIT" && value && typeof value === "object") {
      return new Proxy(value, {
        get(limiter, method) {
          if (method === "limit") return () => Promise.resolve({ success: true });
          const fn = Reflect.get(limiter, method, limiter);
          return typeof fn === "function" && method !== "constructor" ? fn.bind(limiter) : fn;
        },
      });
    }
    if (QUEUES.has(name) && value && typeof value === "object") {
      return new Proxy(value, {
        get(queue, method) {
          if (method === "send") {
            return (...args) => {
              lab.queueMessages += 1;
              return queue.send(...args);
            };
          }
          if (method === "sendBatch") {
            return (messages, ...rest) => {
              const items = Array.from(messages);
              lab.queueMessages += items.length;
              return queue.sendBatch(items, ...rest);
            };
          }
          const fn = Reflect.get(queue, method, queue);
          return typeof fn === "function" && method !== "constructor" ? fn.bind(queue) : fn;
        },
      });
    }
    return value;
  },
});

const wrapState = (state) => {
  const storage = wrapStorage(state.storage);
  return new Proxy(state, {
    get(target, prop) {
      if (prop === "storage") return storage;
      const value = Reflect.get(target, prop, target);
      return typeof value === "function" && prop !== "constructor" ? value.bind(target) : value;
    },
  });
};

export class JobLedger {
  constructor(state, bindings) {
    this.rawStorage = state.storage;
    this.inner = new compiled.JobLedger(wrapState(state), wrapEnv(bindings));
  }

  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === "/__fixture/mark-ended") {
      const { id, value } = await request.json();
      await this.rawStorage.put("job-ended:" + id, value);
      return Response.json({ ok: true });
    }
    if (pathname === "/__fixture/inspect") {
      const { ids = [] } = await request.json();
      const marks = {};
      for (const id of ids) {
        const value = await this.rawStorage.get("job-ended:" + id);
        marks[id] = value === undefined ? null : { present: true, value };
      }
      const meta = (await this.rawStorage.get("meta")) ?? null;
      const alarm = await this.rawStorage.getAlarm();
      return Response.json({ marks, meta, alarm, queueMessages: lab.queueMessages });
    }
    if (pathname === "/__fixture/clear-alarm") {
      await this.rawStorage.deleteAlarm();
      return Response.json({ alarm: await this.rawStorage.getAlarm() });
    }
    if (pathname === "/__fixture/reset-metrics") {
      lab.queueMessages = 0;
      return Response.json({ queueMessages: lab.queueMessages });
    }
    if (pathname === "/__fixture/fault") {
      const { fault } = await request.json();
      lab.storageFault = fault;
      return Response.json({ fault: lab.storageFault });
    }
    return this.inner.fetch(request);
  }

  alarm(...args) {
    return this.inner.alarm(...args);
  }
}

export default class extends WorkerEntrypoint {
  constructor(ctx, bindings) {
    super(ctx, bindings);
    this.inner = new compiled.default(ctx, wrapEnv(bindings));
  }

  fetch(request) {
    return this.inner.fetch(request);
  }

  queue(batch) {
    return this.inner.queue(batch);
  }
}
`;

const page = (...items) => ({ offset: 0, limit: 50, total: items.length, items });
const image = (name) => ({
  small: `https://images.example/${name}_230.jpg`,
  thumbnail: `https://images.example/${name}_50.jpg`,
  large: `https://images.example/${name}_600.jpg`,
  back: `https://images.example/${name}_back.jpg`,
});
const quality = {
  maximum_bit_depth: 24,
  maximum_sampling_rate: 96,
  maximum_channel_count: 2,
  hires: true,
  hires_streamable: true,
};
const dates = {
  release_date_original: "2021-01-01",
  release_date_download: "2021-01-02",
  release_date_stream: "2021-01-03",
};
const performer = { id: 5, name: "Performer" };
const credits = {
  artist: performer,
  performer,
  composer: { id: 7, name: "Writer" },
  artists: [{ ...performer, roles: ["main-artist"] }],
  performers: "Performer, MainArtist - Writer, Composer",
};
const shortAlbum = (id) => ({
  id,
  title: "Synthetic release",
  version: "Deluxe",
  ...credits,
  ...quality,
  ...dates,
  upc: "0035100000004",
  label: { id: 9, name: "Label" },
  genre: { id: 2, name: "Jazz" },
  copyright: "2021 Example",
  duration: 400,
  parental_warning: false,
  tracks_count: 2,
  media_count: 1,
  image: image("a"),
  goodies: [],
  awards: [],
});
const track = (id, number = 1, albumId = "alb1") => ({
  id: Number(id),
  title: `Song ${id}`,
  version: "Studio",
  ...credits,
  ...quality,
  isrc: `QZABC${String(Number(id) % 10_000_000).padStart(7, "0")}`,
  work: "Suite",
  copyright: "2021 Example",
  media_number: 1,
  track_number: number,
  duration: 200,
  parental_warning: false,
  audio_info: { replaygain_track_gain: -5.5, replaygain_track_peak: 1 },
  ...(albumId ? { album: shortAlbum(albumId) } : {}),
});
const album = (id) => {
  const first = Number(String(id).replace(/\D/g, "") || 200);
  return { ...shortAlbum(id), tracks: page(track(first, 1, null), track(first + 1, 2, null)) };
};

class SyntheticUpstream {
  failingTracks = new Set();
  callbacks = [];
  strangers = [];
  calls = 0;
  gate = null;

  hold() {
    const reached = Promise.withResolvers();
    const released = Promise.withResolvers();
    this.gate = { reached: reached.resolve, released: released.promise };
    return {
      reached: reached.promise,
      release: () => {
        this.gate = null;
        released.resolve();
      },
    };
  }

  resetCounts() {
    this.calls = 0;
    this.callbacks.length = 0;
  }

  async answer(request) {
    this.calls += 1;
    const url = new URL(request.url);
    if (url.host === "www.qobuz.com") {
      const target = url.pathname.replace("/api.json/0.2/", "");
      switch (target) {
        case "album/get":
          return Response.json(album(url.searchParams.get("album_id")));
        case "track/get":
          return Response.json(track(url.searchParams.get("track_id")));
        case "user/login":
          return Response.json({
            user_auth_token: "fixture-session",
            user: { id: 42, credential: { id: 1 } },
          });
        case "track/getFileUrl": {
          const trackId = url.searchParams.get("track_id");
          if (this.failingTracks.has(trackId)) {
            return Response.json({ message: "Not found" }, { status: 404 });
          }
          return Response.json({
            track_id: Number(trackId),
            format_id: Number(url.searchParams.get("format_id")),
            bit_depth: 24,
            sampling_rate: 96,
            url: `https://audio.example/${trackId}.flac`,
          });
        }
        default:
          this.strangers.push(url.href);
          return new Response(null, { status: 599 });
      }
    }
    switch (url.host) {
      case "images.example":
        return new Response(coverImage, { headers: { "Content-Type": "image/png" } });
      case "audio.example":
        return this.audio();
      case "callback.example":
        this.callbacks.push({ headers: request.headers, body: await request.text() });
        return new Response(null, { status: 204 });
      default:
        this.strangers.push(url.href);
        return new Response(null, { status: 599 });
    }
  }

  audio() {
    const headers = {
      "Content-Type": "audio/flac",
      "Content-Length": String(flacAudio.length),
    };
    if (!this.gate) return new Response(flacAudio, { headers });
    const { reached, released } = this.gate;
    reached();
    return new Response(
      new ReadableStream({
        async start(controller) {
          controller.enqueue(flacAudio.subarray(0, 1));
          await released;
          controller.enqueue(flacAudio.subarray(1));
          controller.close();
        },
      }),
      { headers },
    );
  }
}

class RollbackRig {
  constructor(storageDir) {
    this.storageDir = storageDir;
    this.upstream = new SyntheticUpstream();
    this.runtime = null;
    this.counter = 0;
  }

  async start(workerDir = buildDir) {
    const options = {
      modulesRoot: workerDir,
      modules: [
        { type: "ESModule", path: resolve(workerDir, "fixture-entry.js"), contents: FIXTURE_ENTRY },
        { type: "ESModule", path: resolve(workerDir, "index.js") },
        { type: "CompiledWasm", path: resolve(workerDir, "index_bg.wasm") },
      ],
      compatibilityDate: /^compatibility_date = "(.+)"$/m.exec(wrangler)[1],
      compatibilityFlags: JSON.parse(/^compatibility_flags = (.+)$/m.exec(wrangler)[1]),
      cf: false,
      log: new Log(LogLevel.NONE),
      handleStructuredLogs() {},
      outboundService: (request) => this.upstream.answer(request),
      bindings: {
        APP_NAME: "Fixture Catalog",
        DEPLOY_COMMIT: "0123456789abcdef0123456789abcdef01234567",
        QOBUZ_MAX_CONCURRENCY: "1",
        OWNER_API_KEY: OWNER,
        KEY_POLICIES: JSON.stringify(POLICIES),
        QOBUZ_USER_AUTH_TOKEN: "fixture-token",
        QOBUZ_APP_ID: "111111111",
        QOBUZ_APP_SECRET: "fixture-app-secret",
      },
      durableObjects: { JOB_LEDGER: { className: "JobLedger", useSQLite: true } },
      kvNamespaces: ["CREDENTIALS"],
      r2Buckets: ["DOWNLOADS"],
      ratelimits: { REQUEST_LIMIT: { namespace_id: "1", simple: { limit: 60, period: 60 } } },
      queueProducers: { JOBS: "jobs", JOBS_COPY: "copy", JOBS_LIVE: "live", JOBS_LIVE_2: "live-2" },
      queueConsumers: Object.fromEntries(
        ["jobs", "copy", "live", "live-2"].map((name) => [
          name,
          { maxBatchSize: 1, maxBatchTimeout: 0, maxRetries: 100 },
        ]),
      ),
      analyticsEngineDatasets: { COST_DAILY: { dataset: "costs" } },
    };
    const normalized = convertV4MiniflareOptions
      ? convertV4MiniflareOptions({ ...options, resourcePersistencePath: this.storageDir })
      : {
          ...options,
          kvPersist: resolve(this.storageDir, "kv"),
          r2Persist: resolve(this.storageDir, "r2"),
          durableObjectsPersist: resolve(this.storageDir, "do"),
        };
    this.runtime = new Miniflare(normalized);
    await this.runtime.ready;
  }

  async stop() {
    if (!this.runtime) return;
    await this.runtime.dispose();
    this.runtime = null;
  }

  async restart() {
    await this.stop();
    await this.start();
  }

  async ledgerStub() {
    const ns = await this.runtime.getDurableObjectNamespace("JOB_LEDGER");
    return ns.get(ns.idFromName("ledger"));
  }

  async ledgerControl(path, body = {}) {
    const stub = await this.ledgerStub();
    const response = await stub.fetch(`https://fixture.internal${path}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    assert.equal(response.status, 200, `ledger control ${path} returned ${response.status}`);
    return response.json();
  }

  async request(method, path, { body, key = SERVICE, url } = {}) {
    const target = url ?? ORIGIN + path;
    const init = {
      method,
      headers: {
        Authorization: `Bearer ${key}`,
        "cf-ray": `rollback-${++this.counter}`,
      },
    };
    if (body !== undefined) {
      const payload = JSON.stringify(body);
      init.body = payload;
      init.headers["Content-Type"] = "application/json";
      init.headers["Content-Length"] = String(Buffer.byteLength(payload));
    }
    const response = await this.runtime.dispatchFetch(target, init);
    const bytes = Buffer.from(await response.arrayBuffer());
    const type = response.headers.get("Content-Type")?.split(";")[0] ?? "";
    const json = type === "application/json" && bytes.length ? JSON.parse(bytes) : undefined;
    return { status: response.status, headers: response.headers, json, bytes };
  }

  async createJob(body, key = SERVICE) {
    const reply = await this.request("POST", "/v1/jobs", { body, key });
    assert.equal(reply.status, 202, JSON.stringify(reply.json));
    return reply.json.id;
  }

  async getJob(id, key = SERVICE) {
    const reply = await this.request("GET", `/v1/jobs/${id}`, { key });
    assert.equal(reply.status, 200, JSON.stringify(reply.json));
    return reply.json;
  }

  async retryJob(id, key = SERVICE) {
    return this.request("POST", `/v1/jobs/${id}/retry`, { key });
  }

  async selfUsage(key = SERVICE) {
    const reply = await this.request("GET", "/v1/keys/self", { key });
    assert.equal(reply.status, 200, JSON.stringify(reply.json));
    return reply.json;
  }

  async fileInventory(id, key = SERVICE) {
    const reply = await this.request("GET", `/v1/jobs/${id}/files`, { key });
    assert.equal(reply.status, 200, JSON.stringify(reply.json));
    return reply.json.files.map(({ name, bytes, content_type, url }) => ({
      name,
      bytes,
      content_type,
      url,
    }));
  }

  async waitFor(predicate, label, timeoutMs = 30_000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const value = await predicate();
      if (value) return value;
      await delay(25);
    }
    throw new Error(`timed out waiting for ${label}`);
  }

  async waitSettled(id, check = (job) => job.finished_at_ms !== null) {
    return this.waitFor(async () => {
      const job = await this.getJob(id);
      return check(job) ? job : null;
    }, `job ${id} to settle`);
  }

  async waitIdleLedger() {
    await this.waitFor(async () => {
      const state = await this.ledgerControl("/__fixture/inspect");
      const active = Object.values(state.meta?.active ?? {}).flat();
      const leases = state.meta?.leases ?? [];
      const cleanup = Object.keys(state.meta?.cleanup ?? {});
      const callbacks = state.meta?.callbacks ?? [];
      return active.length === 0 && leases.length === 0 && cleanup.length === 0 && callbacks.length === 0;
    }, "ledger to become idle");
  }

  async createCancelledJob(body) {
    const { reached, release } = this.upstream.hold();
    let id;
    try {
      id = await this.createJob(body);
      await reached;
      const cancelled = await this.request("DELETE", `/v1/jobs/${id}`);
      assert.equal(cancelled.status, 200, JSON.stringify(cancelled.json));
      assert.equal(cancelled.json.status, "cancelled");
    } finally {
      release();
    }
    return this.waitSettled(
      id,
      (job) =>
        job.status === "cancelled" &&
        job.finished_at_ms !== null &&
        (!body.callback_url || job.callback?.status === "delivered"),
    );
  }
}

const stripUrls = (files) => files.map(({ name, bytes, content_type }) => ({ name, bytes, content_type }));

describe("ended jobs stay closed on retry across Worker restarts", { timeout: 120_000 }, () => {
  let storageDir;
  let rig;
  const jobs = {};
  let partialFilesBefore;

  before(async () => {
    storageDir = await mkdtemp(resolve(tmpdir(), "rollback-retry-contract-"));
    rig = new RollbackRig(storageDir);
    await rig.start(seedBuildDir);

    rig.upstream.failingTracks = new Set(["101", "201", "501", "701", "801"]);

    const failedId = await rig.createJob({ type: "track", id: "101", callback_url: CALLBACK });
    jobs.markedFailed = await rig.waitSettled(
      failedId,
      (job) => job.status === "failed" && job.callback?.status === "delivered",
    );

    const partialId = await rig.createJob({ type: "album", id: "a200" });
    jobs.markedPartial = await rig.waitSettled(partialId, (job) => job.status === "partial");
    partialFilesBefore = stripUrls(await rig.fileInventory(partialId));
    assert.ok(partialFilesBefore.length >= 2, "partial album must store the completed track and cover");

    jobs.markedCancelled = await rig.createCancelledJob({
      type: "track",
      id: "301",
      callback_url: CALLBACK,
    });

    jobs.markedLive = await rig.createCancelledJob({
      type: "track",
      id: "401",
      priority: "live",
    });

    const burstId = await rig.createJob({ type: "track", id: "701" });
    jobs.markedBurst = await rig.waitSettled(burstId, (job) => job.status === "failed");

    const outageId = await rig.createJob({ type: "track", id: "801" });
    jobs.markedOutage = await rig.waitSettled(outageId, (job) => job.status === "failed");

    const unmarkedFailedId = await rig.createJob({ type: "track", id: "501" });
    jobs.unmarkedFailed = await rig.waitSettled(unmarkedFailedId, (job) => job.status === "failed");

    jobs.unmarkedCancelled = await rig.createCancelledJob({ type: "track", id: "601" });

    await rig.waitIdleLedger();

    await rig.ledgerControl("/__fixture/mark-ended", { id: jobs.markedFailed.id, value: true });
    await rig.ledgerControl("/__fixture/mark-ended", { id: jobs.markedPartial.id, value: true });
    await rig.ledgerControl("/__fixture/mark-ended", { id: jobs.markedCancelled.id, value: true });
    await rig.ledgerControl("/__fixture/mark-ended", {
      id: jobs.markedLive.id,
      value: { closed_at: 1700000000000 },
    });
    await rig.ledgerControl("/__fixture/mark-ended", { id: jobs.markedBurst.id, value: true });
    await rig.ledgerControl("/__fixture/mark-ended", { id: jobs.markedOutage.id, value: true });

    rig.upstream.failingTracks.clear();
    await rig.restart();
    await rig.ledgerControl("/__fixture/clear-alarm");
    await rig.ledgerControl("/__fixture/reset-metrics");
    rig.upstream.resetCounts();
  });

  after(async () => {
    try {
      assert.deepEqual(rig?.upstream.strangers ?? [], [], "the Worker contacted an unexpected host");
    } finally {
      try {
        await rig?.stop();
      } finally {
        if (storageDir) await rm(storageDir, { recursive: true, force: true });
      }
    }
  });

  async function assertRefusedWithoutSideEffects(seededJob, expectedMark) {
    const { id } = seededJob;
    const jobBefore = await rig.getJob(id);
    assert.deepEqual(jobBefore, seededJob);
    const usageBefore = await rig.selfUsage();
    await rig.ledgerControl("/__fixture/clear-alarm");
    await rig.ledgerControl("/__fixture/reset-metrics");
    rig.upstream.resetCounts();

    const reply = await rig.retryJob(id);
    assert.equal(reply.status, 409, JSON.stringify(reply.json));
    assert.equal(reply.json?.error?.code, "job_not_retryable");
    assert.equal(reply.json?.error?.retryable, false);

    const state = await rig.ledgerControl("/__fixture/inspect", { ids: [id] });
    assert.equal(state.queueMessages, 0, "refused retry must enqueue no work");
    assert.equal(rig.upstream.calls, 0, "refused retry must make no upstream call");
    assert.equal(rig.upstream.callbacks.length, 0, "refused retry must deliver no callback");
    assert.equal(state.alarm, null, "refused retry must arm no alarm");
    assert.deepEqual(state.marks[id], { present: true, value: expectedMark });
    assert.deepEqual(await rig.getJob(id), seededJob);
    const usageAfter = await rig.selfUsage();
    assert.equal(usageAfter.jobs_today, usageBefore.jobs_today);
    assert.equal(usageAfter.jobs_in_flight, usageBefore.jobs_in_flight);
  }

  test("synthetic job-ended markers persist across restart, sweep, and prune", async () => {
    const today = new Date().toISOString().slice(0, 10);
    await rig.ledgerControl("/command", { op: "sweep" });
    await rig.ledgerControl("/command", { op: "report", day: today });

    const allIds = Object.values(jobs).map((job) => job.id);
    const state = await rig.ledgerControl("/__fixture/inspect", { ids: allIds });
    assert.deepEqual(state.marks[jobs.markedFailed.id], { present: true, value: true });
    assert.deepEqual(state.marks[jobs.markedPartial.id], { present: true, value: true });
    assert.deepEqual(state.marks[jobs.markedCancelled.id], { present: true, value: true });
    assert.deepEqual(state.marks[jobs.markedLive.id], {
      present: true,
      value: { closed_at: 1700000000000 },
    });
    assert.deepEqual(state.marks[jobs.markedBurst.id], { present: true, value: true });
    assert.deepEqual(state.marks[jobs.markedOutage.id], { present: true, value: true });
    assert.equal(state.marks[jobs.unmarkedFailed.id], null);
    assert.equal(state.marks[jobs.unmarkedCancelled.id], null);
  });

  test("marked failed job never reopens on retry after restart", async () => {
    await assertRefusedWithoutSideEffects(jobs.markedFailed, true);
  });

  test("marked partial album job never reopens and keeps stored files", async () => {
    await assertRefusedWithoutSideEffects(jobs.markedPartial, true);
    const filesAfter = await rig.fileInventory(jobs.markedPartial.id);
    assert.deepEqual(stripUrls(filesAfter), partialFilesBefore);
    for (const file of filesAfter) {
      const download = await rig.request("GET", "", { url: file.url });
      assert.equal(download.status, 200);
      assert.equal(download.bytes.length, file.bytes);
    }
  });

  test("marked cancelled job never reopens on retry after restart", async () => {
    await assertRefusedWithoutSideEffects(jobs.markedCancelled, true);
  });

  test("marked cancelled live job with non-boolean marker never reopens on retry", async () => {
    await assertRefusedWithoutSideEffects(jobs.markedLive, { closed_at: 1700000000000 });
  });

  test("concurrent retries against a marked job all return 409 without side effects", async () => {
    const id = jobs.markedBurst.id;
    const jobBefore = await rig.getJob(id);
    assert.deepEqual(jobBefore, jobs.markedBurst);
    const usageBefore = await rig.selfUsage();
    await rig.ledgerControl("/__fixture/clear-alarm");
    await rig.ledgerControl("/__fixture/reset-metrics");
    rig.upstream.resetCounts();

    const replies = await Promise.all(Array.from({ length: 8 }, () => rig.retryJob(id)));
    for (const reply of replies) {
      assert.equal(reply.status, 409, JSON.stringify(reply.json));
      assert.equal(reply.json?.error?.code, "job_not_retryable");
    }

    const state = await rig.ledgerControl("/__fixture/inspect", { ids: [id] });
    assert.equal(state.queueMessages, 0);
    assert.equal(rig.upstream.calls, 0);
    assert.equal(rig.upstream.callbacks.length, 0);
    assert.equal(state.alarm, null);
    assert.deepEqual(state.marks[id], { present: true, value: true });
    assert.deepEqual(await rig.getJob(id), jobBefore);
    const usageAfter = await rig.selfUsage();
    assert.equal(usageAfter.jobs_today, usageBefore.jobs_today);
    assert.equal(usageAfter.jobs_in_flight, usageBefore.jobs_in_flight);
  });

  test("unreadable ledger storage fails closed with 503 and changes nothing", async () => {
    const markedId = jobs.markedOutage.id;
    const unmarkedId = jobs.unmarkedFailed.id;
    const markedBefore = await rig.getJob(markedId);
    const unmarkedBefore = await rig.getJob(unmarkedId);
    const usageBefore = await rig.selfUsage();

    try {
      await rig.ledgerControl("/__fixture/clear-alarm");
      await rig.ledgerControl("/__fixture/reset-metrics");
      rig.upstream.resetCounts();

      await rig.ledgerControl("/__fixture/fault", { fault: { prefix: "job-ended:" } });
      for (const id of [markedId, unmarkedId]) {
        const reply = await rig.retryJob(id);
        assert.equal(reply.status, 503, JSON.stringify(reply.json));
        assert.equal(reply.json?.error?.code, "job_ledger_unavailable");
        assert.equal(reply.json?.error?.retryable, true);
        assert.ok(reply.headers.has("Retry-After"), "503 must include Retry-After");
      }

      await rig.ledgerControl("/__fixture/fault", { fault: { prefix: "job:" } });
      const unreadableJob = await rig.retryJob(markedId);
      assert.equal(unreadableJob.status, 503, JSON.stringify(unreadableJob.json));
      assert.equal(unreadableJob.json?.error?.code, "job_ledger_unavailable");
      assert.equal(unreadableJob.json?.error?.retryable, true);
      assert.ok(unreadableJob.headers.has("Retry-After"));

      await rig.ledgerControl("/__fixture/fault", { fault: { prefix: "" } });
      const fullOutage = await rig.retryJob(markedId);
      assert.equal(fullOutage.status, 503, JSON.stringify(fullOutage.json));
      assert.equal(fullOutage.json?.error?.code, "key_registry_unavailable");
      assert.equal(fullOutage.json?.error?.retryable, true);
      assert.ok(fullOutage.headers.has("Retry-After"));
    } finally {
      await rig.ledgerControl("/__fixture/fault", { fault: null });
    }

    const state = await rig.ledgerControl("/__fixture/inspect", { ids: [markedId, unmarkedId] });
    assert.equal(state.queueMessages, 0, "unreadable ledger must enqueue no work");
    assert.equal(rig.upstream.calls, 0, "unreadable ledger must make no upstream call");
    assert.equal(rig.upstream.callbacks.length, 0);
    assert.equal(state.alarm, null);
    assert.deepEqual(state.marks[markedId], { present: true, value: true });
    assert.equal(state.marks[unmarkedId], null);
    assert.deepEqual(await rig.getJob(markedId), markedBefore);
    assert.deepEqual(await rig.getJob(unmarkedId), unmarkedBefore);
    const usageAfter = await rig.selfUsage();
    assert.equal(usageAfter.jobs_today, usageBefore.jobs_today);
    assert.equal(usageAfter.jobs_in_flight, usageBefore.jobs_in_flight);

    await assertRefusedWithoutSideEffects(jobs.markedOutage, true);
  });

  test("unmarked positive controls reopen and finish after restart", async () => {
    for (const job of [jobs.unmarkedFailed, jobs.unmarkedCancelled]) {
      const usageBefore = await rig.selfUsage();
      await rig.ledgerControl("/__fixture/reset-metrics");

      const reply = await rig.retryJob(job.id);
      assert.equal(reply.status, 202, JSON.stringify(reply.json));

      const settled = await rig.waitSettled(job.id, (current) => current.status === "done");
      assert.notEqual(settled.finished_at_ms, null);
      const state = await rig.ledgerControl("/__fixture/inspect", { ids: [job.id] });
      assert.ok(state.queueMessages > 0, "accepted retry must enqueue work");
      assert.equal(state.marks[job.id], null);

      const files = await rig.fileInventory(job.id);
      assert.ok(files.some((file) => file.content_type === "audio/flac"));
      for (const file of files) {
        const download = await rig.request("GET", "", { url: file.url });
        assert.equal(download.status, 200);
        assert.equal(download.bytes.length, file.bytes);
      }

      const usageAfter = await rig.selfUsage();
      assert.equal(usageAfter.jobs_today, usageBefore.jobs_today + 1);
    }
    await rig.waitIdleLedger();
  });

  test("marked jobs stay closed after unmarked retries and a second restart", async () => {
    await rig.restart();
    await assertRefusedWithoutSideEffects(jobs.markedFailed, true);
    await assertRefusedWithoutSideEffects(jobs.markedPartial, true);
    await assertRefusedWithoutSideEffects(jobs.markedCancelled, true);
    await assertRefusedWithoutSideEffects(jobs.markedLive, { closed_at: 1700000000000 });
    await assertRefusedWithoutSideEffects(jobs.markedBurst, true);
    await assertRefusedWithoutSideEffects(jobs.markedOutage, true);
  });
});
