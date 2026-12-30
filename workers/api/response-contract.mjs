import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { Log, LogLevel, Miniflare, Response, convertV4MiniflareOptions } = require("miniflare");
const Ajv = require("ajv/dist/2020").default;
const formats = require("ajv-formats").default;

const here = (path) => fileURLToPath(new URL(path, import.meta.url));
const spec = JSON.parse(await readFile(here("openapi.json"), "utf8"));
const wrangler = await readFile(here("wrangler.toml"), "utf8");
const media = (name) => readFile(here(`../../crates/core/src/tagger/testdata/${name}`));
const audio = { "audio/flac": await media("input.flac"), "audio/mpeg": await media("input.mp3") };
const cover = await media("cover.png");
const sha256 = (text) => createHash("sha256").update(text).digest("hex");

const ORIGIN = "https://api.example";
const CALLBACK = "https://callback.example/done";
const OWNER = "fixture-owner-key";
const SERVICE = "fixture-service-key";
const READER = "fixture-reader-key";
const REVOKED = "fixture-revoked-key";
const policies = {
  service: {
    key_sha256: sha256(SERVICE),
    scopes: ["catalog", "download"],
    max_jobs_in_flight: 16,
    callback_urls: [CALLBACK],
    callback_signing_key: "fixture-callback-signing-key-0123456789",
  },
  bare: { key_sha256: sha256("fixture-bare-key"), scopes: [] },
  revoked: { key_sha256: sha256(REVOKED), scopes: ["catalog"], revoked: true },
};

// The compiled Worker runs unchanged behind this module. It moves the clock, shortens waits, and
// makes one named dependency fail while a request that asked for the fault is current.
const entry = `
import { WorkerEntrypoint } from "cloudflare:workers";
import * as compiled from "./index.js";

const lab = { offset: 0, speed: 20, faults: [], env: {}, limiter: "open", reads: 0, late: null, deploy: null };
const fail = (name) => {
  if (lab.faults.includes(name)) throw new Error("fixture fault: " + name);
};
let leaveAt = null;
/** Gives a caller who leaves at this stage the time to hang up. */
const pass = async (stage) => {
  if (leaveAt !== stage) return;
  leaveAt = null;
  await new Promise((done) => wait(done, 5));
};
const { Date: RealDate, setTimeout: wait } = globalThis;
globalThis.Date = class extends RealDate {
  constructor(...args) { args.length ? super(...args) : super(RealDate.now() + lab.offset); }
  static now() { return RealDate.now() + lab.offset; }
};
globalThis.setTimeout = (run, ms = 0, ...args) => wait(() => {
  lab.offset += ms - ms / lab.speed;
  run(...args);
}, ms / lab.speed);
const { set } = Headers.prototype;
Headers.prototype.set = function (...args) {
  const at = lab.faults.findIndex((fault) => fault === "headers" || fault === "headers " + args[0]);
  if (at >= 0) { lab.faults.splice(at, 1); throw new TypeError("fixture fault: headers"); }
  return set.apply(this, args);
};
const timeout = AbortSignal.timeout.bind(AbortSignal);
AbortSignal.timeout = (ms) => timeout(lab.faults.includes("deadline") ? ms / lab.speed : ms);

const { fetch } = globalThis;
globalThis.fetch = async (...args) => {
  const response = await fetch(...args);
  if (response.headers.get("Content-Type")?.startsWith("audio/")) await pass("audio");
  if (response.headers.has("x-fixture-drop")) throw new TypeError("Network connection lost.");
  const length = response.headers.get("x-fixture-length");
  if (!length) return response;
  return new Response(response.body, { headers: { ...Object.fromEntries(response.headers), "Content-Length": length } });
};

const over = (target, methods) => new Proxy(target, {
  get(object, name) {
    if (Object.hasOwn(methods, name)) return methods[name];
    const value = Reflect.get(object, name, object);
    return typeof value === "function" && name !== "constructor" ? value.bind(object) : value;
  },
});
const guarded = (binding, name) => new Proxy(binding, {
  get(object, method) {
    const value = Reflect.get(object, method, object);
    if (typeof value !== "function" || method === "constructor") return value;
    return (...args) => {
      if (name === "DOWNLOADS" && (method === "get" || method === "head")) lab.reads += 1;
      fail(name + "." + method);
      if (name === "REQUEST_LIMIT" && lab.limiter !== "real") {
        return Promise.resolve({ success: lab.limiter === "open" });
      }
      return value.apply(object, args);
    };
  },
});
const env = (bindings) => new Proxy(bindings, {
  get(object, name) {
    if (Object.hasOwn(lab.env, name)) return lab.env[name] ?? undefined;
    const value = object[name];
    return value && typeof value === "object" ? guarded(value, name) : value;
  },
});

export class JobLedger {
  constructor(state, bindings) {
    const storage = over(state.storage, {
      setAlarm: (at, ...rest) => state.storage.setAlarm(Number(at) - lab.offset, ...rest),
      getAlarm: async (...args) => {
        const at = await state.storage.getAlarm(...args);
        return at === null ? null : at + lab.offset;
      },
      put: (...args) => {
        if (Object.keys(Object(args[0])).some((key) => key.startsWith("job:"))) fail("save job");
        return state.storage.put(...args);
      },
    });
    this.storage = state.storage;
    this.open = () => { this.inner = new compiled.JobLedger(over(state, { storage }), env(bindings)); };
    this.open();
  }
  async fetch(request) {
    const { pathname } = new URL(request.url);
    const op = pathname === "/command" ? (await request.clone().json()).op : pathname;
    if (op === "/copy") { lab.copy = await this.storage.list(); return Response.json({}); }
    if (op === "/restore") return this.restore();
    fail(op);
    if (lab.deploy?.op === op) Object.assign(lab.env, lab.deploy.env);
    const reply = await this.inner.fetch(request);
    if (lab.late === op) {
      lab.late = null;
      await new Promise((done) => wait(done, 100));
    }
    return reply;
  }
  alarm(...args) { return this.inner.alarm(...args); }
  /** Puts the copy back and starts again. The alarm that comes back with it is the first to run. */
  async restore() {
    await this.storage.deleteAll();
    for (const [key, value] of lab.copy) await this.storage.put(key, value);
    this.open();
    return Response.json({ alarm: await this.inner.alarm().then(() => "ran", () => "stopped") });
  }
}

export default class extends WorkerEntrypoint {
  constructor(ctx, bindings) {
    super(ctx, bindings);
    this.inner = new compiled.default(ctx, env(bindings));
  }
  async fetch(request) {
    const control = JSON.parse(request.headers.get("x-lab") ?? "null");
    if (control?.leave) return this.leave(request, control.leave);
    if (control?.reads) return this.reads();
    if (control?.hangUp !== undefined) return this.hangUp(request, control.hangUp, control.late);
    if (control) {
      Object.assign(lab, { faults: [], env: {}, limiter: "open", speed: 20, deploy: null }, control.set);
      lab.offset += control.advance ?? 0;
      if (control.ledger) return this.ledger().fetch("https://ledger.internal" + control.ledger);
    }
    const response = await this.inner.fetch(request);
    await pass("reply");
    return response;
  }
  queue(batch) { return this.inner.queue(batch); }
  ledger() { return this.env.JOB_LEDGER.get(this.env.JOB_LEDGER.idFromName("ledger")); }
  /** Hangs up as the "audio" arrives, or when the "reply" is built and not yet sent. Waits are real. */
  async leave(request, stage) {
    const headers = new Headers(request.headers);
    headers.set("x-lab", JSON.stringify({ set: { speed: 1 } }));
    const line = new AbortController();
    leaveAt = stage;
    const call = this.ctx.exports.default.fetch(request.url, { headers, signal: line.signal });
    while (leaveAt) await new Promise((done) => wait(done, 1));
    line.abort();
    return Response.json({ replied: await call.then(() => true, () => false) });
  }
  /** R2 reads the bucket received, and R2 reads in the ledger's totals. */
  async reads() {
    const ledger = this.ledger();
    let counted = 0;
    // The clock can pass midnight during a run.
    for (const ago of [0, 86_400_000]) {
      const day = new Date(Date.now() - ago).toISOString().slice(0, 10);
      const body = JSON.stringify({ op: "report", day });
      const reply = await ledger.fetch("https://ledger.internal/command", { method: "POST", body });
      counted += (await reply.json()).class_b;
    }
    return Response.json({ received: lab.reads, counted });
  }
  /**
   * Hears length bytes of a reply that then waits, and hangs up. The simulator's HTTP server notices
   * a closed connection only when it writes. A Worker that calls itself is told at once. With late,
   * it hangs up once the ledger has run that command and before the Worker hears so.
   */
  async hangUp(request, length, late) {
    const headers = new Headers(request.headers);
    headers.set("x-lab", "{}");
    const line = new AbortController();
    const { method } = request;
    const body = method === "POST" ? await request.text() : undefined;
    lab.late = late;
    const call = this.ctx.exports.default.fetch(request.url, { method, body, headers, signal: line.signal });
    if (length > 0) {
      const reader = (await call).body.getReader();
      for (let heard = 0; heard < length;) heard += (await reader.read()).value.length;
    }
    do await new Promise((done) => wait(done, late ? 5 : 100)); while (late && lab.late);
    line.abort();
    return Response.json({ replied: await call.then(() => true, () => false) });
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
  maximum_bit_depth: 24, maximum_sampling_rate: 96, maximum_channel_count: 2,
  hires: true, hires_streamable: true,
};
const dates = {
  release_date_original: "2021-01-01", release_date_download: "2021-01-02",
  release_date_stream: "2021-01-03",
};
const performer = { id: 5, name: "Performer" };
const credits = {
  artist: performer, performer, composer: { id: 7, name: "Writer" },
  artists: [
    { ...performer, roles: ["main-artist"] },
    { id: 6, name: "Guest", roles: ["featured-artist"] },
  ],
  performers: "Performer, MainArtist - Writer, Composer",
};
const shortAlbum = (id) => ({
  id, title: "Synthetic release", version: "Deluxe", ...credits, ...quality, ...dates,
  upc: "0035100000004", label: { id: 9, name: "Label" }, genre: { id: 2, name: "Jazz" },
  copyright: "2021 Example", duration: 400, parental_warning: true, tracks_count: 2,
  media_count: 1, image: image("a"),
  goodies: [{ name: "Booklet", url: "https://images.example/booklet.pdf" }],
  awards: [{ name: "Award", awarded_at: 1609459200 }, { name: "Other", awarded_at: "2021-02-01" }],
});
const track = (id, number = 1, album = "alb1") => ({
  id: /^\d+$/.test(id) ? Number(id) : id, title: `Song ${id}`, version: "Live", ...credits, ...quality,
  isrc: `QZABC${String(Number(id) % 10_000_000 || 0).padStart(7, "0")}`, work: "Suite",
  copyright: "2021 Example", media_number: 1, track_number: number, duration: 200,
  parental_warning: false,
  audio_info: { replaygain_track_gain: -5.5, replaygain_track_peak: 1 },
  ...album && { album: shortAlbum(album) },
});
// Album "a100" holds tracks 100 and 101, so a job can name both.
const album = (id) => {
  const first = Number(String(id).replace(/\D/g, "") || 21);
  const items = [track(first, 1, null), track(first + 1, 2, null)];
  return { ...shortAlbum(id), tracks: page(...items) };
};
const artist = (id = 5) => ({
  id, name: "Performer", albums_count: 1, image: image("p"), similar_artist_ids: [6, 7],
  biography: { summary: "Short", content: "Long", source: "Example", language: "en" },
  albums: page(shortAlbum("alb1")),
});
const playlist = (id = 42) => ({
  id, name: "Mix", is_public: true, description: "Picks", owner: { id: 3, name: "Curator" },
  duration: 400, tracks_count: 2, images300: ["https://images.example/p1_300.jpg"],
  tracks: page(track(301), track(302)),
});
const label = (id = 9) => ({
  id, name: "Label", description: "Independent", albums_count: 1, image: image("l"),
  albums: page(shortAlbum("alb1")),
});
const tag = { featured_tag_id: "51", slug: "hi-res", name_json: '{"en":"Hi-Res"}', color: "#123456" };
const listing = (...items) => ({ has_more: false, items });
const box = (...items) => ({ data: listing(...items) });

const catalog = {
  "album/get": (q) => album(q.get("album_id")),
  "track/get": (q) => track(q.get("track_id")),
  "artist/get": () => artist(),
  "playlist/get": () => playlist(),
  "label/get": () => label(),
  "catalog/search": () => ({
    albums: page(shortAlbum("alb1")), tracks: page(track(21)), artists: page(artist()),
    playlists: page(playlist(), { ...playlist(43), is_public: false }),
    stories: page({
      id: "S1", title: "Story", description_short: "Words", authors: [{ id: "a", name: "Writer" }],
      image: "https://images.example/s.jpg", display_date: 1700000000, section_slugs: ["news"],
    }),
    most_popular: page(
      { type: "artists", content: artist() }, { type: "albums", content: shortAlbum("alb1") },
      { type: "tracks", content: track(21) },
    ),
  }),
  "track/search": () => ({ tracks: page(track(21)) }),
  "album/search": () => ({ albums: page(shortAlbum("alb1")) }),
  "artist/getReleasesList": () => ({ releases: page(shortAlbum("alb1")) }),
  "genre/list": () => ({
    genres: page(
      { id: 2, name: "Jazz", color: "#123456", image: image("g") },
      { id: 3, name: "Bebop", parent_id: 2 },
    ),
  }),
  "album/getFeatured": () => ({ albums: page(shortAlbum("alb1")) }),
  "catalog/count": () => ({
    albums: { total: 10 }, tracks: { total: 20 }, artists: { total: 3 }, playlists: { total: 7 },
  }),
  "artist/page": () => ({
    ...artist(), name: { display: "Performer" }, top_tracks: [track(21)],
    last_release: shortAlbum("alb1"), tracks_appears_on: [track(22)],
    releases: [{ type: "album", ...listing(shortAlbum("alb1")) }],
    similar_artists: listing(artist(6)),
  }),
  "artist/getSimilarArtists": () => ({ artists: page(artist(6)) }),
  "label/list": () => ({ labels: page(label()) }),
  "discover/index": () => ({
    containers: {
      new_releases: box(shortAlbum("alb1")), album_of_the_week: box(shortAlbum("alb1")),
      press_awards: box(shortAlbum("alb1")), ideal_discography: box(shortAlbum("alb1")),
      qobuzissims: box(shortAlbum("alb1")), most_streamed: box(shortAlbum("alb1")),
      playlists: box(playlist()), playlists_tags: box(tag),
    },
  }),
  "catalog/getFeatured": () => ({
    albums: page(shortAlbum("alb1")), artists: page(artist()), playlists: page(playlist()),
  }),
  "catalog/getFeaturedTypes": () => ({
    types: [{ slug: "new-releases", name: "New", description: "Newest" }],
  }),
  "playlist/getFeatured": () => ({ playlists: page(playlist()) }),
  "playlist/getTags": () => ({ tags: [tag] }),
  "user/get": () => ({
    id: 42, display_name: "Owner", country_code: "US", language_code: "en",
    subscription: {
      offer: "studio", periodicity: "monthly", start_date: "2026-01-01", end_date: "2027-01-01",
      is_canceled: false,
    },
    credential: {
      label: "Studio", description: "Studio plan",
      parameters: { lossy_streaming: true, hires_streaming: true, included_format_group_ids: [1, 2] },
    },
    store_features: { download: true, streaming: true },
  }),
  "user/login": () => ({ user_auth_token: "fixture-session", user: { id: 42, credential: { id: 1 } } }),
  "favorite/getUserFavorites": () => ({
    albums: page(shortAlbum("alb1")), tracks: page(track(21)), artists: page(artist()),
  }),
  "favorite/getUserFavoriteIds": () => ({ albums: ["alb1"], tracks: [21], artists: [5], labels: [9] }),
  "playlist/getUserPlaylists": () => ({ playlists: page(playlist()) }),
  "purchase/getUserPurchases": () => ({ albums: page(shortAlbum("alb1")), tracks: page(track(21)) }),
  "track/getFileUrl": (q) => {
    const format = Number(q.get("format_id"));
    return {
      track_id: Number(q.get("track_id")), format_id: format, bit_depth: 24, sampling_rate: 96,
      url: `https://audio.example/${q.get("track_id")}.${format === 5 ? "mp3" : "flac"}`,
      restrictions: [{ code: "TrackRestrictedByFormat" }],
    };
  },
};

/** The provider, its file host and the caller's callback address. Nothing else is reachable. */
class Upstream {
  overrides = [];
  standing = [];
  callbacks = [];
  strangers = [];
  calls = 0;
  gate = null;
  /** Zero bytes added to the end of each audio file. */
  padding = 0;
  /** Bytes after which each audio file breaks off, or null to send all of it. */
  cut = null;

  /** Holds audio bodies open after their first `sent` bytes until `release` is called. */
  hold(sent = 1) {
    const reached = Promise.withResolvers();
    const released = Promise.withResolvers();
    this.gate = { sent, reached: reached.resolve, released: released.promise };
    return { reached: reached.promise, release: () => { this.gate = null; released.resolve(); } };
  }

  async answer(request) {
    this.calls += 1;
    const url = new URL(request.url);
    const target = url.host === "www.qobuz.com"
      ? url.pathname.replace("/api.json/0.2/", "") : url.host + url.pathname;
    const override = [...this.overrides, ...this.standing].find(([pattern]) => pattern.test(target))?.[1];
    if (override) {
      const reply = typeof override === "function" ? override(url) : override;
      if (reply === "hang") return new Promise(() => {});
      if (reply === "drop") return new Response(null, { headers: { "x-fixture-drop": "1" } });
      const { status = 200, headers, body = {} } = reply;
      return new Response(typeof body === "string" ? body : JSON.stringify(body), { status, headers });
    }
    if (url.host === "www.qobuz.com" && catalog[target]) {
      return Response.json(catalog[target](url.searchParams));
    }
    switch (url.host) {
      case "play.qobuz.com":
        return new Response(url.pathname === "/login"
          ? '<script src="/resources/fixture-v2/bundle.js"></script>'
          : `production:{api:{appId:"222222222"}}`);
      case "pq.cloudflareresearch.com":
        return new Response("tls=TLSv1.3\nkex=X25519MLKEM768\nhttp=http/2\n");
      case "images.example":
        return url.pathname.endsWith(".pdf")
          ? new Response("%PDF-1.4", { headers: { "Content-Type": "application/pdf" } })
          : new Response(cover, { headers: { "Content-Type": "image/png" } });
      case "audio.example": return this.audio(url);
      case "callback.example":
        this.callbacks.push({ headers: request.headers, body: await request.text() });
        return new Response(null, { status: 204 });
      default:
        this.strangers.push(url.href);
        return new Response(null, { status: 599 });
    }
  }

  audio(url) {
    const type = url.pathname.endsWith(".mp3") ? "audio/mpeg" : "audio/flac";
    const bytes = Buffer.concat([audio[type], Buffer.alloc(this.padding)]);
    const headers = { "Content-Type": type, "Content-Length": String(bytes.length) };
    if (this.cut !== null) {
      return new Response(bytes.subarray(0, this.cut), {
        headers: { "Content-Type": type, "x-fixture-length": String(bytes.length) },
      });
    }
    if (!this.gate) return new Response(bytes, { headers });
    const { sent, reached, released } = this.gate;
    reached();
    return new Response(new ReadableStream({
      async start(controller) {
        controller.enqueue(bytes.subarray(0, sent));
        await released;
        controller.enqueue(bytes.subarray(sent));
        controller.close();
      },
    }), { headers });
  }
}

const deref = (node) =>
  node?.$ref ? deref(node.$ref.slice(2).split("/").reduce((at, key) => at[key], spec)) : node;

/** Closes every object, so a field the contract does not name is a mismatch. */
function closed(node) {
  if (Array.isArray(node)) return node.map(closed);
  if (!node || typeof node !== "object") return node;
  if (node.allOf) {
    const parts = node.allOf.map((part) => closed(deref(part)));
    const { allOf, ...rest } = node;
    return {
      ...rest, type: "object", additionalProperties: false,
      properties: Object.assign({}, ...parts.map((part) => part.properties)),
      required: parts.flatMap((part) => part.required ?? []),
    };
  }
  const result = Object.fromEntries(Object.entries(node).map(([key, value]) => [key, closed(value)]));
  const isObject = [node.type].flat().includes("object") && node.properties
    && typeof node.properties === "object";
  if (isObject && !("additionalProperties" in node)) result.additionalProperties = false;
  return result;
}

// An OpenAPI document may have more members than this schema lists.
const { OpenApiDocument } = spec.components.schemas;
const ajv = formats(new Ajv({ strict: false, allErrors: true, validateFormats: true }));
const schemas = { ...closed(spec.components.schemas), OpenApiDocument };
ajv.addSchema({ $id: "contract", components: { schemas } });
const compiled = new Map();
function schemaErrors(schema, value) {
  const text = JSON.stringify(closed(schema)).replaceAll('"#/', '"contract#/');
  if (!compiled.has(text)) compiled.set(text, ajv.compile(JSON.parse(text)));
  const validate = compiled.get(text);
  return validate(value) ? [] : validate.errors.map((e) => `${e.instancePath || "/"} ${e.message}`);
}

const operations = Object.entries(spec.paths).flatMap(([path, methods]) =>
  Object.entries(methods).map(([method, operation]) => ({
    id: `${method.toUpperCase()} ${path}`, method: method.toUpperCase(), path, ...operation,
    parameters: (operation.parameters ?? []).map(deref),
  })));
const operationIds = new Map(operations.map((operation) => [operation.id, operation]));
// The contract describes unknown paths in prose.
operationIds.set("unknown path", {
  id: "unknown path", method: "GET", path: "/v1/not-a-route", parameters: [],
  responses: Object.fromEntries([401, 404].map((status) =>
    [status, { $ref: `#/components/responses/Error${status}` }])),
});
const methodsOf = (path) => Object.keys(spec.paths[path]).map((method) => method.toUpperCase());
/** Set by HTTP, by the simulator, or on every reply. The contract need not list them. */
const unlisted = [
  "cache-control", "connection", "content-length", "content-type", "keep-alive", "mf-content-encoding",
  "transfer-encoding",
];

const headerValue = (schema, text) =>
  (schema.type === "integer" || typeof schema.const === "number") && /^-?\d+$/.test(text)
    ? Number(text) : text;

/** Everything about one response that the published document does not allow. */
function compare(operation, method, response, bytes) {
  const problems = [];
  const { status, headers } = response;
  const documented = deref(operation.responses[status]);
  const head = method === "HEAD";
  if (!documented) return [`status ${status} is not documented`];
  for (const [name, header] of Object.entries(documented.headers ?? {})) {
    // A description beside a $ref replaces the shared one.
    const shared = deref(header);
    const { schema } = shared;
    const description = header.description ?? shared.description ?? "";
    const text = headers.get(name);
    if (text === null) {
      if (!description.startsWith("When present")) problems.push(`header ${name} is missing`);
    } else {
      const errors = schemaErrors(schema, headerValue(schema, text));
      problems.push(...errors.map((e) => `header ${name}: "${text}" ${e}`));
    }
  }
  const names = Object.keys(documented.headers ?? {}).map((name) => name.toLowerCase());
  const listed = new Set([...unlisted, ...names]);
  // The contract describes these two in its introduction.
  if (head && status >= 400) listed.add("x-error-code");
  if (headers.get("X-Catalog-Cache") === "stale") listed.add("x-catalog-cache");
  for (const name of headers.keys()) {
    if (!listed.has(name)) problems.push(`header ${name} is not documented here`);
  }
  const length = headers.get("Content-Length");
  if (length !== null && !head && status !== 304 && Number(length) !== bytes.length) {
    problems.push(`Content-Length ${length} for ${bytes.length} bytes`);
  }

  const type = headers.get("Content-Type")?.split(";")[0] ?? null;
  const content = documented.content;
  let body;
  if (head || !content) {
    if (bytes.length > 0) problems.push(`a body of ${bytes.length} bytes is not documented`);
  } else if (!content[type]) {
    problems.push(`content type ${type} is not documented`);
  } else if (type === "application/json") {
    try {
      body = JSON.parse(bytes);
      problems.push(...schemaErrors(content[type].schema, body).map((e) => `body ${e}`));
    } catch {
      problems.push("the body is not JSON");
    }
  } else if (bytes.length === 0) {
    problems.push("the documented body is empty");
  }

  if (status >= 400) {
    const code = head ? headers.get("X-Error-Code") : body?.error?.code;
    const entry = spec["x-error-codes"][code];
    if (!entry?.statuses.includes(status)) problems.push(`code ${code} is not cataloged for ${status}`);
    if (!head && entry) {
      if (body.error.message !== entry.meaning) problems.push(`message differs for ${code}`);
      if (body.error.retryable !== entry.retryable) problems.push(`retryable differs for ${code}`);
      if (body.error.request_id !== headers.get("X-Request-Id")) problems.push("request_id differs");
    }
    if ([429, 503].includes(status) && !headers.has("Retry-After")) problems.push("Retry-After is missing");
    if (status === 405) {
      const allow = headers.get("Allow")?.split(", ").sort().join();
      if (allow !== methodsOf(operation.path).sort().join()) problems.push(`Allow lists ${allow}`);
    }
  }
  return problems;
}

class Rig {
  upstream = new Upstream();
  rows = [];
  mismatches = [];
  count = 0;
  /** Lab settings of each request that brings none. */
  set = undefined;

  async start({ cache = false } = {}) {
    const module = (type, name, contents) => ({ type, path: here(`build/${name}`), contents });
    const options = {
      modulesRoot: here("build"),
      modules: [
        module("ESModule", "fixture-entry.js", entry), module("ESModule", "index.js"),
        module("CompiledWasm", "index_bg.wasm"),
      ],
      compatibilityDate: /^compatibility_date = "(.+)"$/m.exec(wrangler)[1],
      compatibilityFlags: JSON.parse(/^compatibility_flags = (.+)$/m.exec(wrangler)[1]),
      cacheAPI: cache, cf: false, log: new Log(LogLevel.NONE), handleStructuredLogs() {},
      outboundService: (request) => this.upstream.answer(request),
      bindings: {
        APP_NAME: "Fixture Catalog", DEPLOY_COMMIT: "0123456789abcdef0123456789abcdef01234567",
        QOBUZ_MAX_CONCURRENCY: "1", OWNER_API_KEY: OWNER, API_KEYS: READER,
        KEY_POLICIES: JSON.stringify(policies), QOBUZ_USER_AUTH_TOKEN: "fixture-token",
        QOBUZ_APP_ID: "111111111", QOBUZ_APP_SECRET: "fixture-app-secret",
      },
      durableObjects: { JOB_LEDGER: { className: "JobLedger", useSQLite: true } },
      kvNamespaces: ["CREDENTIALS"],
      r2Buckets: ["DOWNLOADS"],
      ratelimits: { REQUEST_LIMIT: { namespace_id: "1", simple: { limit: 60, period: 60 } } },
      queueProducers: { JOBS: "jobs", JOBS_COPY: "copy", JOBS_LIVE: "live", JOBS_LIVE_2: "live-2" },
      queueConsumers: Object.fromEntries(["jobs", "copy", "live", "live-2"].map((name) =>
        [name, { maxBatchSize: 1, maxBatchTimeout: 0, maxRetries: 100 }])),
      analyticsEngineDatasets: { COST_DAILY: { dataset: "costs" } },
    };
    this.runtime = new Miniflare(convertV4MiniflareOptions(options));
    await this.runtime.ready;
  }

  async job(body, key = SERVICE) {
    return (await this.send("POST /v1/jobs", 202, { body, key, advance: 30_000 })).json.id;
  }

  async settled(id, key = SERVICE, ready = (job) => job.finished_at_ms !== null) {
    for (let i = 0; i < 3_000; i += 1) {
      const up = this.upstream.overrides;
      const { json } = await this.send("GET /v1/jobs/{id}", 200, { params: { id }, key, up });
      if (ready(json)) return json;
      await delay(10);
    }
    throw new Error(`job ${id} did not settle`);
  }

  /** Waits until R2 reads stop. Returns those the bucket received and those in the ledger's totals. */
  async readsStopped(after) {
    const init = { headers: { "x-lab": '{"reads":true}' } };
    const read = async () => (await this.runtime.dispatchFetch(ORIGIN, init)).json();
    let last = await read();
    // A route that waits for a part asks again every 10 ms here.
    for (let quiet = 0, i = 0; quiet < 4; i += 1) {
      assert.ok(i < 12, `R2 reads continue after ${after}`);
      await delay(50);
      const now = await read();
      quiet = now.received === last.received && now.counted === last.counted ? quiet + 1 : 0;
      last = now;
    }
    return last;
  }

  async readsCounted(after) {
    const { received, counted } = await this.readsStopped(after);
    assert.equal(counted, received, `R2 reads counted after ${after}`);
  }

  stop() {
    return this.runtime?.dispose();
  }

  /**
   * Sends one request and compares the reply. `expect` is a status, or an error code from the
   * catalog, that the documented trigger must produce.
   */
  async send(id, expect, options = {}) {
    const operation = operationIds.get(id);
    const {
      params = {}, query = {}, headers = {}, body, key = SERVICE, via = operation.method, url,
      set = this.set, up = [], advance = 1_000,
    } = options;
    const path = operation.path.replace(/\{(\w+)\}/g, (_, name) => encodeURIComponent(params[name] ?? "1"));
    const search = new URLSearchParams(query).toString();
    const target = url ?? ORIGIN + path + (search && `?${search}`);
    this.upstream.overrides = up;
    const ray = `ray-${++this.count}`;
    const init = {
      method: via, redirect: "manual",
      headers: {
        ...key && { Authorization: `Bearer ${key}` }, "cf-ray": ray, ...headers,
        "x-lab": JSON.stringify({ set, advance }),
      },
    };
    if (body !== undefined) {
      init.body = typeof body === "string" || body instanceof ReadableStream ? body : JSON.stringify(body);
      if (body instanceof ReadableStream) init.duplex = "half";
    }
    const response = await this.runtime.dispatchFetch(target, init);
    const bytes = Buffer.from(await response.arrayBuffer());
    const problems = compare(operation, via, response, bytes);
    const type = response.headers.get("Content-Type")?.split(";")[0] ?? "none";
    const json = type === "application/json" && bytes.length ? JSON.parse(bytes) : undefined;
    const code = via === "HEAD" ? response.headers.get("X-Error-Code") : json?.error?.code ?? null;
    if (response.headers.get("X-Request-Id") !== ray) problems.push("X-Request-Id does not echo the request");
    const wanted = typeof expect === "string" ? code === expect : response.status === expect;
    if (expect !== undefined && !wanted) {
      problems.push(`expected ${expect}, got ${response.status}${code ? ` ${code}` : ""}`);
    }
    const { status } = response;
    this.rows.push({ id, status, code, type });
    const reply = [`${via} ${target.slice(ORIGIN.length)}`, status, code].filter(Boolean).join(" ");
    this.mismatches.push(...problems.map((problem) => `${reply}: ${problem}`));
    return { status, headers: response.headers, json, bytes };
  }
}

const withoutLength = () => new ReadableStream({
  start(controller) { controller.enqueue(Buffer.from("{}")); controller.close(); },
});
const keyFor = { public: null, "any-key": SERVICE, catalog: SERVICE, download: SERVICE, owner: OWNER };
const API = /^[a-z]+\/(?!login)/i;
const JOB = "00000000-0000-4000-8000-000000000000";
const ISRC = "QZABC2100001";

const minimal = {
  "GET /v1/search": { query: { q: ISRC } },
  "GET /v1/search/count": { query: { q: "words" } },
  "GET /v1/match": { query: { isrc: ISRC } },
  "GET /v1/resolve": { query: { url: "https://open.qobuz.com/album/alb1" } },
  "POST /v1/match/batch": { body: { items: [{ isrc: ISRC }] } },
};
const stateful = /^\w+ \/v1\/(jobs|starts|keys\/(rotate|\{id\}|callback)|ops\/smoke-canary)/;
const plain = operations.filter(({ id }) => !stateful.test(id));

const today = (offset = 0) => new Date(Date.now() - offset * 86_400_000).toISOString().slice(0, 10);
const valid = {
  id: ["1", "A_b-9", "x".repeat(80)], release_type: ["album", "EPSINGLE", "live"], parent_id: ["2"],
  isrc: [ISRC, "qz-abc-21-00001"], upc: ["035100000004", "0035100000004"], q: ["a", "\u00e9".repeat(128)],
  url: ["https://play.qobuz.com/track/21", "https://open.qobuz.com/playlist/42"],
  from: [today()], to: [today()], key: ["service"],
};
const invalid = {
  isrc: ["bad"], upc: ["123"], q: ["", "   ", "\u00e9".repeat(129)], cursor: ["bad"],
  url: ["https://example.com/album/1", "nope", `https://play.qobuz.com/album/${"x".repeat(2048)}`],
  from: ["2026-02-30", today(40)], to: ["tomorrow", today(-2)],
};
function valuesOf({ name, schema: raw }, operation) {
  const schema = deref(raw);
  const digits = operation.path.startsWith("/v1/tracks/{id}/");
  if (name === "id" && digits) return [["1", "4294967296"], ["0", "abc", "1.5"]];
  const good = valid[name] ?? schema.enum
    ?? (schema.type === "boolean" ? ["true", "false"] : [schema.minimum, schema.maximum, schema.default]);
  const bad = [...invalid[name] ?? []];
  if (schema.enum) bad.push("unsupported", "");
  if (schema.pattern) bad.push("bad.id!", "x".repeat(81));
  if (schema.type === "integer") bad.push("x", "", "1.5", "-1", String(schema.maximum + 1));
  if (schema.type === "integer" && schema.minimum > 0) bad.push(String(schema.minimum - 1));
  if (schema.type === "boolean") bad.push("maybe");
  if (schema.maxLength && !invalid[name]) bad.push("", "x".repeat(schema.maxLength + 1));
  return [[...new Set(good.filter((value) => value !== undefined).map(String))], [...new Set(bad)]];
}

const success = (operation) => Number(Object.keys(operation.responses)[0]);

async function parameters(rig) {
  for (const operation of plain) {
    const { id } = operation;
    const key = keyFor[operation["x-access"]];
    const base = { key, ...minimal[id] };
    await rig.send(id, success(operation), base);
    for (const parameter of operation.parameters) {
      const place = parameter.in === "path" ? "params" : "query";
      const [good, bad] = valuesOf(parameter, operation);
      // An album or a track has no pages, so only the other links read limit and offset.
      const link = id === "GET /v1/resolve" && parameter.name !== "url" ? { url: valid.url[1] } : {};
      const others = id === "GET /v1/match" && ["isrc", "upc", "artist", "title"].includes(parameter.name)
        ? { ...["artist", "title"].includes(parameter.name) && { artist: "a", title: "b" } }
        : { ...base[place], ...link };
      const owner = id === "GET /v1/usage" && ["key", "all"].includes(parameter.name) ? { key: OWNER } : {};
      for (const value of good) {
        const options = { ...base, ...owner, [place]: { ...others, [parameter.name]: value } };
        await rig.send(id, success(operation), options);
      }
      for (const value of bad) {
        await rig.send(id, 400, { ...base, ...owner, [place]: { ...others, [parameter.name]: value } });
      }
      if (place === "query") {
        const query = new URLSearchParams({ ...others, [parameter.name]: good[0] });
        query.append(parameter.name, good[0]);
        const url = `${ORIGIN}${operation.path.replace("{id}", "1")}?${query}`;
        await rig.send(id, "duplicate_query_parameter", { ...base, ...owner, url });
      }
    }
    if (operation.parameters.some((parameter) => parameter.in === "query")) {
      await rig.send(id, "query_too_long", { ...base, query: { ...base.query, pad: "x".repeat(4096) } });
    }
  }
}

async function gates(rig) {
  for (const operation of operations) {
    const { id, path } = operation;
    const access = operation["x-access"];
    const base = {
      ...minimal[id], key: keyFor[access],
      params: { id: path.startsWith("/v1/jobs") ? JOB : "1", name: "01-01.flac" },
    };
    if (access === "public") {
      await rig.send(id, "internal_error", { ...base, set: { faults: ["headers"] } });
    } else {
      const denied = ["owner", "download"].includes(access) ? "forbidden" : "unauthorized";
      const wrong = {
        "any-key": [], catalog: ["fixture-bare-key"], owner: [SERVICE, READER], download: [READER],
      };
      for (const key of [null, "unknown", REVOKED, `owner_${"0".repeat(64)}`, ...wrong[access]]) {
        await rig.send(id, denied, { ...base, key });
      }
      await rig.send(id, denied, { ...base, key: null, headers: { Authorization: "Basic abc" } });
      await rig.send(id, "rate_limit_exceeded", { ...base, set: { limiter: "closed" } });
      await rig.send(id, "rate_limit_unavailable", { ...base, set: { faults: ["REQUEST_LIMIT.limit"] } });
      await rig.send(id, "key_registry_unavailable", { ...base, set: { faults: ["/credentials"] } });
      await rig.send(id, "internal_error", { ...base, set: { env: { KEY_POLICIES: "{" } } });
    }
    for (const via of ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]) {
      if (!methodsOf(path).includes(via) && operation.method !== "HEAD") {
        await rig.send(id, "method_not_allowed", { ...base, via, body: undefined });
      }
    }
  }
  await rig.send("unknown path", "unauthorized", { key: null });
  await rig.send("unknown path", "not_found");
}

/** The error code each kind of route gives a provider failure: catalog, owner, then file routes. */
const failures = [
  [{ status: 400, body: { message: "No such filter" } },
    "upstream_rejected_query", "upstream_rejected_query", "upstream_error"],
  [{ status: 401, body: { message: "Sign in" } },
    "upstream_authentication_required", "session_expired", "session_expired"],
  [{ status: 404 }, "not_found", "not_found", "not_found"],
  [{ status: 429, headers: { "Retry-After": "7" } },
    "upstream_rate_limited", "upstream_rate_limited", "upstream_rate_limited"],
  [{ status: 500 }, "upstream_unavailable", "upstream_error", "upstream_error"],
  [{ status: 302, headers: { Location: "https://elsewhere.example/" } },
    "upstream_error", "upstream_error", "upstream_error"],
  [{ status: 200, body: "<html>" }, "upstream_error", "upstream_error", "upstream_error"],
  ["drop", "upstream_unavailable", "upstream_error", "upstream_error"],
];

async function providerFailures(rig) {
  for (const operation of plain.filter(({ responses }) => responses[502])) {
    const { id } = operation;
    if (/session|tls/.test(id)) continue;
    const access = operation["x-access"];
    const kind = ["catalog", "owner", "download"].indexOf(access);
    for (const [reply, ...codes] of failures) {
      // Each file route signs a URL first, and only the download reads track details.
      const target = access === "download" ? /getFileUrl/ : API;
      const login = reply.status === 401 ? [[/^user\/login/, reply]] : [];
      await rig.send(id, codes[kind], {
        key: keyFor[access], ...minimal[id], up: [[target, reply], ...login], advance: 120_000,
        set: { env: { QOBUZ_USER_AUTH_TOKEN: `fixture-token-${rig.count}` } },
      });
    }
  }
}

async function sessions(rig) {
  const token = (reply) => ({
    key: OWNER, advance: 120_000, set: { env: { QOBUZ_USER_AUTH_TOKEN: `fixture-token-${rig.count}` } },
    up: [[/^user\/login/, reply]],
  });
  const status = "GET /v1/session/status";
  for (const id of [status, "GET /v1/me", "GET /v1/tracks/{id}/file", "GET /v1/tracks/{id}/download"]) {
    await rig.send(id, "session_expired", token({ status: 401 }));
    await rig.send(id, "session_upstream_error", token({ status: 500 }));
    await rig.send(id, "session_upstream_rate_limited",
      token({ status: 429, headers: { "Retry-After": "9" } }));
    await rig.send(id, "session_upstream_error", token({ body: "{}" }));
    await rig.send(id, "session_unconfigured", { key: OWNER, set: { env: { QOBUZ_USER_AUTH_TOKEN: null } } });
    await rig.send(id, "session_unavailable", {
      key: OWNER, set: { faults: ["/refresh"], env: { QOBUZ_USER_AUTH_TOKEN: `cold-${rig.count}` } },
    });
  }
  await rig.send(status, 200, { key: OWNER });
  await rig.send(status, "session_upstream_error", { key: OWNER, up: [[/^user\/get/, { status: 500 }]] });

  const trace = "GET /v1/ops/tls";
  await rig.send(trace, 200, { key: OWNER });
  await rig.send(trace, 200, { key: OWNER, up: [[/trace$/, { body: "nothing useful" }]] });
  for (const reply of ["drop", { status: 500 }, { body: "x".repeat(5000) }]) {
    await rig.send(trace, "upstream_error", { key: OWNER, up: [[/trace$/, reply]] });
  }

  const search = "GET /v1/search";
  const query = { q: ISRC };
  await rig.send(search, "upstream_credentials_unavailable", {
    query, up: [[/^play\.qobuz\.com/, { status: 500 }]], set: { env: { QOBUZ_APP_ID: "" } },
  });
  await rig.send(search, 200, { query, advance: 120_000 });
  await rig.send(search, "upstream_catalog_timeout", {
    query, up: [[API, "hang"]], set: { faults: ["deadline"] }, advance: 120_000,
  });
  await rig.send(search, 200, { query, advance: 120_000 });
  for (let i = 0; i < 3; i += 1) {
    await rig.send(search, "upstream_unavailable", { query, up: [[API, "drop"]], advance: 0 });
  }
  await rig.send(search, "upstream_circuit_open", { query, advance: 0 });
  await rig.send(search, 200, { query, advance: 120_000 });
  await rig.send(search, "job_ledger_unavailable", { query, set: { faults: ["upstream_pace"] } });
  await rig.send("GET /v1/artists/{id}/albums", "invalid_release_type", {
    query: { release_type: "unheard-of" },
  });
  await rig.send("GET /v1/match", "invalid_match_query", {});
  await rig.send("GET /v1/match", "invalid_match_query", { query: { isrc: ISRC, upc: "035100000004" } });
  await rig.send("GET /v1/match", 200, { query: { isrc: "QZABC9999999" } });
  for (const [limit, served, matches] of [["3", "0035100000011", 0], ["4", "0000000000000", 2]]) {
    const { json } = await rig.send("GET /v1/match", 200, {
      query: { upc: "035100000004", limit },
      up: [[/album\/get/, { body: { ...album("alb1"), upc: served } }]],
    });
    assert.equal(json.items.length, matches);
  }
  await rig.send("GET /v1/usage", "not_found", { key: OWNER, query: { key: "nobody" } });
  await rig.send("GET /v1/usage", "forbidden", { query: { all: "true" } });
  await rig.send("GET /v1/usage", "job_ledger_unavailable", { set: { faults: ["key_history"] } });
  for (const id of ["GET /v1/keys/self", "GET /v1/keys/usage"]) {
    await rig.send(id, "job_ledger_unavailable", { key: OWNER, set: { faults: ["key_request"] } });
  }
}

async function trackFiles(rig) {
  const [link, download] = ["GET /v1/tracks/{id}/file", "GET /v1/tracks/{id}/download"];
  const params = { id: "21" };
  const signed = (reply) => ({ params, advance: 30_000, up: [[/getFileUrl/, reply]] });
  for (const id of [link, download]) {
    for (const quality of ["27", "7", "6", "5"]) await rig.send(id, 200, { params, query: { quality } });
    const restrictions = [{ code: "TrackRestrictedByPurchaseCredentials" }];
    await rig.send(id, "track_restricted", signed({ body: { restrictions } }));
    await rig.send(id, "track_restricted", signed({ body: { sample: true } }));
    const conflict = { status: 409, body: { code: "SessionConflict" } };
    await rig.send(id, "session_conflict", signed(conflict));
    await rig.send(id, "session_conflict", signed({ ...conflict, headers: { "Retry-After": "11" } }));
    await rig.send(id, "job_ledger_unavailable", { params, set: { faults: ["slot"] } });
  }
  await rig.send(download, "upstream_error", {
    params, advance: 30_000, up: [[/track\/get$/, { body: track(22) }]],
  });
  const file = (reply) => ({ params, advance: 30_000, up: [[/^audio\.example/, reply]] });
  await rig.send(download, "file_unavailable", file({ status: 404 }));
  await rig.send(download, "file_unavailable", file("drop"));
  await rig.send(download, "upstream_error", file({ status: 500 }));
  await rig.send(download, "upstream_rate_limited", file({ status: 429 }));
  await rig.send(download, "unsupported_file", file({ body: "not audio at all, just words" }));
  await rig.send(download, "file_unavailable", file("hang"));

  const { reached, release } = rig.upstream.hold();
  const held = rig.send(download, 200, { params, advance: 30_000 });
  await reached;
  await rig.send(link, "transfers_busy", { params });
  await rig.send(download, "transfers_busy", { params });
  release();
  await held;

  // The slot is free again as soon as a caller hangs up. Its lease alone would hold it for 20 minutes.
  const hangUp = async (id, control) => {
    const response = await rig.runtime.dispatchFetch(ORIGIN + operationIds.get(id).path.replace("{id}", "21"), {
      headers: { Authorization: `Bearer ${SERVICE}`, "x-lab": JSON.stringify(control) },
    });
    assert.deepEqual(await response.json(), { replied: control.hangUp > 0 });
    rig.upstream.standing = [];
    rig.upstream.gate = null;
    const { status } = await rig.send(download, 200, { params });
    assert.equal(status, 200, `a download after ${JSON.stringify(control)} on ${id}`);
  };
  for (const id of [link, download]) {
    rig.upstream.standing = [[/getFileUrl/, "hang"]];
    await hangUp(id, { hangUp: 0 });
    await hangUp(id, { leave: "reply" });
  }
  await hangUp(download, { leave: "audio" });
  // A reply that fails after the audio is ready frees it too.
  await rig.send(download, "internal_error", { params, set: { faults: ["headers X-Format-Id"] } });
  await rig.send(download, 200, { params });
  rig.upstream.padding = 8 * MIB;
  rig.upstream.hold(2 * MIB);
  await hangUp(download, { hangUp: MIB });
}

async function batches(rig) {
  const id = "POST /v1/match/batch";
  const items = [
    { isrc: ISRC }, { upc: "035100000004", limit: 50 }, { artist: "Performer", title: "Song 21 (Live)" },
    { artist: "a", title: "b", duration: 1, explicit: true, limit: 1 },
  ];
  await rig.send(id, 200, { body: { items }, advance: 30_000 });
  await rig.send(id, 200, { body: { items: Array(50).fill(items[0]) }, advance: 30_000 });
  for (const [body, code] of [
    ["[]", "invalid_json"], ["{", "invalid_json"], [{ items: "x" }, "invalid_json"],
    [{ items, extra: 1 }, "invalid_json"], [{ items: [] }, "invalid_match_batch_size"],
    [{ items: Array(51).fill(items[0]) }, "invalid_match_batch_size"],
  ]) await rig.send(id, code, { body, advance: 30_000 });
  await rig.send(id, "body_too_large", { body: { items: [{ isrc: "x".repeat(97 * 1024) }] } });
  // One bad item is reported in place and leaves the response at 200.
  const broken = [
    { isrc: "bad" }, { upc: "bad" }, { artist: "a" }, { artist: "", title: "b" }, "x",
    { isrc: ISRC, limit: 0 }, { isrc: ISRC, duration: 0 }, { isrc: ISRC, explicit: "x" },
    { isrc: ISRC, extra: 1 },
  ];
  await rig.send(id, 200, { body: { items: broken } });
  for (const [reply] of failures) {
    await rig.send(id, 200, { body: { items: [{ isrc: ISRC }] }, up: [[API, reply]], advance: 120_000 });
  }
  await rig.send(id, 200, { body: { items }, set: { faults: ["upstream_pace"] }, advance: 120_000 });
}

async function jobRequests(rig) {
  const id = "POST /v1/jobs";
  const one = { type: "track", id: "100" };
  const whole = { type: "album", id: "a100" };
  for (const body of [
    { ...one, id: 100 }, { ...one, quality: null, priority: null, callback_url: null },
    { ...one, quality: 27, priority: "normal", max_retries: 0 }, { ...one, quality: "7", max_retries: 6 },
    { ...one, quality: 6 }, { ...one, quality: "5" }, whole, { ...whole, track_ids: [100] },
    { ...whole, track_ids: ["101", 100] }, { ...whole, callback_url: CALLBACK },
  ]) await rig.settled(await rig.job(body));
  for (const [body, code] of [
    ["{", "invalid_json"], ["[]", "invalid_json"], [{ ...whole, extra: 1 }, "unknown_field"],
    [{ id: "1" }, "invalid_job_type"], [{ type: "artist", id: "1" }, "invalid_job_type"],
    [{ type: "track" }, "invalid_identifier"], [{ ...one, id: "bad id" }, "invalid_identifier"],
    [{ ...one, quality: 9 }, "invalid_quality"], [{ ...one, quality: "9" }, "invalid_quality"],
    [{ ...one, callback_url: 5 }, "invalid_callback_url"], [{ ...one, priority: "now" }, "invalid_priority"],
    [{ ...one, max_retries: 7 }, "invalid_max_retries"], [{ ...one, max_retries: null }, "invalid_max_retries"],
    [{ ...one, track_ids: [100] }, "invalid_track_ids"], [{ ...whole, track_ids: [] }, "invalid_track_ids"],
    [{ ...whole, track_ids: [0] }, "invalid_track_ids"],
    [{ ...whole, track_ids: [100, 100] }, "invalid_track_ids"],
    [{ ...whole, track_ids: Array.from({ length: 201 }, (_, i) => i + 1) }, "invalid_track_ids"],
  ]) await rig.send(id, code, { body });

  // These are well formed. The catalog, the key or the service's state refuses them.
  const make = (code, body, options) => rig.send(id, code, { body, advance: 30_000, ...options });
  const answer = (pattern, body) => ({ up: [[pattern, { body }]] });
  await make("live_track_only", { ...whole, priority: "live" });
  await make("callback_url_not_allowed", { ...whole, callback_url: "https://elsewhere.example/" });
  await make("forbidden", { type: "playlist", id: "42" });
  await make("body_too_large", "x".repeat(8193));
  await make("length_required", withoutLength());
  await make("not_found", whole, { up: [[/album\/get/, { status: 404 }]] });
  await make("track_not_in_album", { ...whole, track_ids: [999] });
  await make("album_has_no_tracks", { type: "album", id: "a200" }, answer(/album\/get/, shortAlbum("a200")));
  await make("album_too_large", { type: "album", id: "a200" }, answer(/album\/get/, {
    ...shortAlbum("a200"), tracks_count: 201, tracks: { ...page(track(200)), total: 201 },
  }));
  await make("track_unavailable", one, answer(/track\/get/, { ...track(100), id: "bad id" }));
  await make("upstream_error", { type: "album", id: "a200" }, answer(/album\/get/, album("a300")));
  await make("upstream_error", { type: "track", id: "200" }, answer(/track\/get/, track(300)));
  await make("upstream_rejected_query", whole, { up: [[/album\/get/, { status: 400 }]] });
  await make("upstream_authentication_required", whole, { up: [[/album\/get/, { status: 401 }]] });
  await make("upstream_rate_limited", whole, { up: [[/album\/get/, { status: 429 }]] });
  await make("job_ledger_unavailable", { type: "track", id: "400" }, { set: { faults: ["create"] } });
  await make("queue_unavailable", { type: "track", id: "401" }, {
    set: { faults: ["/start", ...["JOBS", "JOBS_COPY", "JOBS_LIVE"].map((name) => `${name}.sendBatch`)] },
  });

  const named = (name) => ({ headers: { "Idempotency-Key": name } });
  const first = await make(202, one, named("fixture-key-1"));
  const again = await make(202, one, named("fixture-key-1"));
  assert.equal(again.json.id, first.json.id);
  await make("idempotency_conflict", { ...one, id: "101" }, named("fixture-key-1"));
  for (const name of ["a,b", "x".repeat(129), "a b"]) {
    await make("invalid_job_idempotency_key", one, named(name));
  }
  await abandonedRequests(rig);
}

/** The caller hangs up while the ledger's answer to `late` is on its way. */
async function abandonedRequests(rig) {
  const create = "POST /v1/jobs";
  const hangUp = async (path, late, body) => {
    const response = await rig.runtime.dispatchFetch(ORIGIN + path, {
      method: "POST", body: JSON.stringify(body),
      headers: { Authorization: `Bearer ${SERVICE}`, "x-lab": JSON.stringify({ hangUp: 0, late }) },
    });
    assert.deepEqual(await response.json(), { replied: false });
  };
  const track = (id) => ({ type: "track", id });
  // Before the job is saved, nothing starts.
  await hangUp("/v1/jobs", "upstream_pace", track("410"));
  await delay(500);
  const { json } = await rig.send("GET /v1/jobs", 200, { query: { limit: "100" } });
  assert.ok(json.items.every((job) => job.catalog_id !== "410"), "a job for a caller that hung up first");
  // Once it is saved its work starts, and the same request finds it running.
  for (const body of [track("411"), { ...track("412"), priority: "live" }]) {
    await hangUp("/v1/jobs", "create", body);
    const again = await rig.send(create, 202, { body, advance: 30_000 });
    assert.equal((await rig.settled(again.json.id)).status, "done");
  }
  rig.upstream.standing = [[/getFileUrl/, { status: 404 }]];
  const failed = await rig.job(track("413"));
  assert.equal((await rig.settled(failed)).status, "failed");
  rig.upstream.standing = [];
  await hangUp(`/v1/jobs/${failed}/retry`, "retry");
  assert.equal((await rig.settled(failed)).status, "done");
  const start = (await rig.send("POST /v1/starts", 201)).json.id;
  await hangUp(`/v1/starts/${start}`, "create_with_ticket", track("414"));
  const again = await rig.send("POST /v1/starts/{id}", 202, {
    params: { id: start }, body: track("414"), advance: 30_000,
  });
  assert.equal((await rig.settled(again.json.id)).status, "done");
}

async function starts(rig) {
  const [open, create, close] = ["POST /v1/starts", "POST /v1/starts/{id}", "DELETE /v1/starts/{id}"];
  const track = { type: "track", id: "100" };
  const opened = async () => (await rig.send(open, 201)).json.id;
  const make = (id, code, options) =>
    rig.send(create, code, { params: { id }, body: track, advance: 30_000, ...options });
  const state = async (id) => (await rig.send(close, 200, { params: { id } })).json.state;

  const used = await opened();
  const { release } = rig.upstream.hold();
  const job = await make(used, 202);
  assert.equal(await state(used), "running");
  assert.equal((await make(used, 202)).json.id, job.json.id);
  await make(used, "idempotency_conflict", { body: { ...track, id: "101" } });
  assert.equal(await state(used), "running");
  release();
  await rig.settled(job.json.id);
  assert.equal(await state(used), "closed");
  await make(used, "start_closed");

  const unused = await opened();
  const other = { type: "album", id: "a200" };
  for (const [code, body, up] of [
    ["invalid_json", "{"], ["length_required", withoutLength()], ["body_too_large", "x".repeat(8193)],
    ["track_not_in_album", { type: "album", id: "a100", track_ids: [999] }],
    ["upstream_error", other, [[/album\/get/, { body: album("a300") }]]],
  ]) await make(unused, code, { body, up });
  for (const id of [JOB, "not-a-start"]) {
    await make(id, "not_found");
    await rig.send(close, "not_found", { params: { id } });
  }
  const broken = (op) => ({ set: { faults: [op] } });
  await rig.send(open, "job_ledger_unavailable", broken("open_ticket"));
  await make(unused, "job_ledger_unavailable", broken("create_with_ticket"));
  await rig.send(close, "job_ledger_unavailable", { params: { id: unused }, ...broken("close_ticket") });
  assert.equal(await state(unused), "closed");
}

/** One service needs starts, from the first deploy of its settings until it no longer does. */
async function startsRequired(rig) {
  const needed = { env: { STARTS_ONLY: "service", LEDGER_RESTORE: "first" } };
  const over = { env: { LEDGER_RESTORE: "first" } };
  const body = { type: "track", id: "100" };
  const self = async (set, minutes = 0) => {
    const { json } = await rig.send("GET /v1/keys/self", 200, { set, advance: minutes * 60_000 });
    return [json.starts_required, json.jobs_without_start, json.starts_ended];
  };

  // The first value counts as a restore, so the ledger waits for 20 minutes.
  assert.deepEqual(await self(needed), [true, undefined, undefined]);
  await rig.send("POST /v1/jobs", "start_required", { body, set: needed });
  const { id } = (await rig.send("POST /v1/starts", 201, { set: needed })).json;
  const close = async (set) =>
    (await rig.send("DELETE /v1/starts/{id}", 200, { params: { id }, set })).json.state;
  await rig.send("POST /v1/starts/{id}", "jobs_in_flight_limit", { params: { id }, body, set: needed });
  assert.equal(await close(needed), "running");
  assert.deepEqual(await self(needed, 21), [true, 0, undefined]);

  assert.deepEqual(await self(over), [true, 0, undefined]);
  assert.equal(await close(over), "closed");
  // The 20 minutes begin with the first request that finds everything over.
  assert.deepEqual(await self(over), [true, 0, undefined]);
  assert.deepEqual(await self(over, 21), [undefined, undefined, true]);
}

/**
 * The ledger goes back to an older copy, and a new `LEDGER_RESTORE` value says so. Meanwhile the
 * service was told that its starts are closed, so nothing that they started may run again.
 */
async function restoredLedger(rig) {
  const HOUR = 3_600_000;
  const announce = (LEDGER_RESTORE) => { rig.set = { env: { STARTS_ONLY: "service", LEDGER_RESTORE } }; };
  const ledger = async (action, set, advance = 0) => {
    const control = { ledger: action, set: { ...rig.set, ...set }, advance };
    const headers = { "x-lab": JSON.stringify(control) };
    return (await rig.runtime.dispatchFetch(ORIGIN, { headers })).json();
  };
  const wait = async () => {
    const { json } = await rig.send("GET /v1/keys/self", 200, { advance: HOUR });
    assert.equal(json.jobs_without_start, 0);
  };
  const opened = async () => (await rig.send("POST /v1/starts", 201)).json.id;
  const make = async (id, track, code, set) => (await rig.send("POST /v1/starts/{id}", code, {
    params: { id }, body: { type: "track", id: track }, advance: 30_000, set: { ...rig.set, ...set },
  })).json.id;
  const states = async (...ids) => {
    const found = [];
    for (const id of ids) found.push((await rig.send("DELETE /v1/starts/{id}", 200, { params: { id } })).json.state);
    return found;
  };

  announce("first");
  await rig.send("GET /v1/keys/self", 200);
  await wait();
  const [started, unused] = [await opened(), await opened()];
  const audio = rig.upstream.hold();
  const job = await make(started, "100", 202);
  await audio.reached;
  await ledger("/copy");
  audio.release();
  await rig.settled(job);
  await rig.settled(await make(unused, "101", 202));
  const newer = await opened();
  const all = [started, unused, newer];
  assert.deepEqual(await states(...all), ["closed", "closed", "closed"]);

  // The second time, the ledger stops halfway through ending the earlier work.
  for (const [value, faults, alarm] of [["second", [], "ran"], ["third", ["save job"], "stopped"]]) {
    announce(value);
    assert.deepEqual(await ledger("/restore", { faults }, 13 * HOUR), { alarm });
    const { json } = await rig.send("GET /v1/jobs/{id}", 200, { params: { id: job } });
    assert.deepEqual([json.status, json.failure_reason], ["cancelled", "ledger_restored"], value);
    await make(unused, "101", "start_closed");
    assert.deepEqual(await states(...all), ["running", "running", "running"]);
    await wait();
    assert.deepEqual(await states(...all), ["closed", "closed", "closed"]);
    await rig.send("POST /v1/jobs/{id}/retry", "job_not_retryable", { params: { id: job } });
    await make(unused, "101", "start_closed");
  }

  // A key can lose its right or its limit while its request is on the way to the ledger.
  const again = await make(await opened(), "102", 202);
  await rig.send("DELETE /v1/jobs/{id}", 200, { params: { id: again } });
  const { release } = rig.upstream.hold();
  const last = await make(await opened(), "103", 202);
  const { service, ...others } = policies;
  for (const now of [
    { ...others, service: { ...service, max_jobs_in_flight: 1 } },
    { ...others, service: { ...service, revoked: true } },
    { ...others, renamed: service },
  ]) {
    const deploy = (op) => ({ deploy: { op, env: { KEY_POLICIES: JSON.stringify(now) } } });
    await make(await opened(), "104", "jobs_in_flight_limit", deploy("create_with_ticket"));
    await rig.send("POST /v1/jobs/{id}/retry", "jobs_in_flight_limit", {
      params: { id: again }, set: { ...rig.set, ...deploy("retry") },
    });
  }
  release();
  assert.equal((await rig.settled(last)).status, "done");
}

async function playlistJobs(rig) {
  const id = "POST /v1/jobs";
  const wrapped = (tracks) => ({ up: [[/playlist\/get/, { body: { ...playlist(), tracks } }]] });
  const make = (code, options, body = { type: "playlist", id: "42" }) =>
    rig.send(id, code, { key: OWNER, body, advance: 30_000, ...options });
  await make("playlist_has_no_tracks", wrapped({ offset: 0, total: 0, items: null }));
  await make("playlist_too_large", wrapped({ ...page(track(301)), total: 201 }));
  await make("playlist_pagination_invalid", wrapped({ ...page(track(301)), offset: 7 }));
  await make("upstream_error", { up: [[/playlist\/get/, { body: playlist(43) }]] });
  await make("playlist_track_unavailable", wrapped(page({ ...track(301), id: "bad id" })));
  await make("not_found", { up: [[/playlist\/get/, { status: 404 }]] });
  await make("session_expired", {
    up: [[/^user\/login/, { status: 401 }]], set: { env: { QOBUZ_USER_AUTH_TOKEN: "expired" } },
  });
  const { json } = await make(202, {}, { type: "playlist", id: "https://play.qobuz.com/playlist/42" });
  await rig.settled(json.id, OWNER);
  await rig.send("GET /v1/jobs", 200, { key: OWNER });
}

async function jobStates(rig) {
  const [create, read, cancel, retry] =
    ["POST /v1/jobs", "GET /v1/jobs/{id}", "DELETE /v1/jobs/{id}", "POST /v1/jobs/{id}/retry"];
  const missing = [[/getFileUrl/, (url) => url.searchParams.get("track_id") === "101" ? { status: 404 }
    : { body: catalog["track/getFileUrl"](url.searchParams) }]];

  const done = await rig.settled(await rig.job({ type: "album", id: "a500" }));
  rig.upstream.standing = missing;
  const partial = await rig.settled(await rig.job({ type: "album", id: "a100" }));
  const failed = await rig.settled(await rig.job({ type: "track", id: "101" }, OWNER), OWNER);
  assert.deepEqual([done, partial, failed].map((job) => job.status), ["done", "partial", "failed"]);
  await rig.send(cancel, "job_not_cancellable", { params: { id: done.id } });
  await rig.send(retry, "job_not_retryable", { params: { id: done.id } });
  await rig.send(retry, 202, { params: { id: partial.id } });
  rig.upstream.standing = [];
  await rig.settled(partial.id);

  // One owner job waits on held audio, so the owner's single slot is taken.
  const { release } = rig.upstream.hold();
  const open = await rig.job({ type: "track", id: "600" }, OWNER);
  await rig.send(read, 200, { key: OWNER, params: { id: open } });
  await rig.send(create, "jobs_in_flight_limit", { key: OWNER, body: { type: "track", id: "601" } });
  await rig.send(retry, "jobs_in_flight_limit", { key: OWNER, params: { id: failed.id } });
  for (let i = 0; i < 2; i += 1) await rig.send(cancel, 200, { key: OWNER, params: { id: open } });
  release();
  await rig.send(retry, 202, { key: OWNER, params: { id: failed.id } });
  await rig.settled(failed.id, OWNER);

  for (const status of spec.components.schemas.JobListStatus.enum) {
    for (const key of [SERVICE, OWNER]) await rig.send("GET /v1/jobs", 200, { key, query: { status } });
  }
  const first = await rig.send("GET /v1/jobs", 200, { query: { limit: "1" } });
  await rig.send("GET /v1/jobs", 200, { query: { limit: "1", cursor: first.json.next_cursor } });
  for (const since of ["2026-01-01T00:00:00Z", "2026-01-01T00:00:00.123+02:00"]) {
    await rig.send("GET /v1/jobs", 200, { query: { since } });
  }
  for (const [query, code] of [
    [{ status: "open" }, "invalid_job_status"], [{ since: "yesterday" }, "invalid_since"],
    [{ since: "2026-01-01" }, "invalid_since"], [{ cursor: "bad" }, "invalid_cursor"],
    [{ limit: "0" }, "invalid_pagination"], [{ limit: "101" }, "invalid_pagination"],
  ]) await rig.send("GET /v1/jobs", code, { query });
  await rig.send("GET /v1/jobs", 200, { query: { limit: "100" } });

  const files = "GET /v1/jobs/{id}/files";
  for (const [id, op] of [[read, "status"], [cancel, "cancel"], [retry, "retry"], [files, "get"]]) {
    await rig.send(id, "not_found", { params: { id: JOB } });
    await rig.send(id, "not_found", { params: { id: "not-a-job" } });
    await rig.send(id, "not_found", { params: { id: open } });
    await rig.send(id, "job_ledger_unavailable", { params: { id: done.id }, set: { faults: [op] } });
  }
  await rig.send("GET /v1/jobs", "job_ledger_unavailable", { set: { faults: ["list"] } });
}

async function storedFiles(rig) {
  const [listing, get, head] =
    ["GET /v1/jobs/{id}/files", "GET /v1/jobs/{id}/files/{name}", "HEAD /v1/jobs/{id}/files/{name}"];
  const job = await rig.job({ type: "album", id: "a700" });
  const files = [];
  for (const id of [job, await rig.job({ type: "track", id: "710", quality: 5 })]) {
    await rig.settled(id);
    files.push(...(await rig.send(listing, 200, { params: { id } })).json.files);
  }
  assert.deepEqual([...new Set(files.map((file) => file.content_type))].sort(),
    ["application/pdf", "audio/flac", "audio/mpeg", "image/jpeg"]);

  for (const { url, bytes } of files) {
    const whole = await rig.send(get, 200, { url });
    assert.equal(whole.bytes.length, bytes);
    const etag = whole.headers.get("ETag");
    await rig.send(get, 206, { url, headers: { Range: "bytes=0-3" } });
    await rig.send(get, 206, { url, headers: { Range: "bytes=-2", "If-Range": etag } });
    await rig.send(get, 200, { url, headers: { Range: "bytes=0-3", "If-Range": '"other"' } });
    await rig.send(get, "range_not_satisfiable", { url, headers: { Range: `bytes=${bytes}-` } });
    for (const tag of ["*", etag, `W/${etag}`]) {
      for (const id of [get, head]) await rig.send(id, 304, { url, headers: { "If-None-Match": tag } });
    }
    const inspected = await rig.send(head, 200, { url });
    assert.equal(Number(inspected.headers.get("Content-Length")), bytes);
  }
  const { url, name } = files[0];
  for (const id of [get, head]) {
    await rig.send(id, "link_invalid_or_expired", { url: url.replace(/signature=./, "signature=z") });
    await rig.send(id, "link_invalid_or_expired", { params: { id: job, name } });
    await rig.send(id, "duplicate_query_parameter", { url: `${url}&expires=1` });
    await rig.send(id, "not_found", { params: { id: JOB, name: "bad name" } });
    await rig.send(id, "job_ledger_unavailable", { url, set: { faults: ["get"] } });
    await rig.send(id, "storage_unavailable", { url, set: { faults: ["DOWNLOADS.get", "DOWNLOADS.head"] } });
  }
  await rig.send(listing, "storage_unavailable", {
    params: { id: job }, set: { faults: ["DOWNLOADS.list"] },
  });
  const bucket = await rig.runtime.getR2Bucket("DOWNLOADS");
  for (const file of files) await bucket.delete(`jobs/${job}/${file.name}`);
  for (const id of [get, head]) await rig.send(id, "files_expired", { url });
  await rig.send(listing, "files_expired", { params: { id: job } });
  for (const id of [get, head]) await rig.send(id, "link_invalid_or_expired", { url, advance: 16 * 60_000 });
}

async function liveJobs(rig) {
  const live = "GET /v1/jobs/{id}/live";
  const make = (id, quality) => rig.job({ type: "track", id, priority: "live", quality });
  for (const quality of [27, 5]) {
    const id = await make("800", quality);
    await rig.settled(id);
    const params = { id };
    const { bytes } = await rig.send(live, 200, { params });
    await rig.send(live, 206, { params, headers: { Range: "bytes=0-3" } });
    await rig.send(live, 206, { params, headers: { Range: "bytes=-3" } });
    await rig.send(live, "range_not_satisfiable", { params, headers: { Range: `bytes=${bytes.length}-` } });
    await rig.send(live, "storage_unavailable", { params, set: { faults: ["DOWNLOADS.get"] } });
    await rig.send(live, "job_ledger_unavailable", { params, set: { faults: ["get"] } });
  }
  // A finished job without live parts is served from its stored file.
  const params = { id: await rig.job({ type: "track", id: "810" }) };
  await rig.settled(params.id);
  const { bytes } = await rig.send(live, 200, { params });
  await rig.send(live, 206, { params, headers: { Range: "bytes=0-3" } });
  await rig.send(live, "range_not_satisfiable", { params, headers: { Range: `bytes=${bytes.length}-` } });
  await rig.send(live, 304, { params, headers: { "If-None-Match": "*" } });

  await rig.send(live, "not_found", { params: { id: JOB } });
  const { release } = rig.upstream.hold();
  const cancel = (id) => rig.send("DELETE /v1/jobs/{id}", 200, { params: { id } });
  const cancelled = await make("820");
  await cancel(cancelled);
  await rig.send(live, "live_failed", { params: { id: cancelled } });
  const open = [];
  for (const track of ["821", "822", "823", "824"]) open.push(await make(track));
  const another = { type: "track", id: "825", priority: "live" };
  await rig.send("POST /v1/jobs", "live_jobs_in_flight_limit", { body: another });
  await rig.send("POST /v1/jobs/{id}/retry", "live_jobs_in_flight_limit", { params: { id: cancelled } });
  await rig.send(live, "live_stalled", { params: { id: open[0] } });
  for (const id of open) await cancel(id);
  release();
}

const MIB = 1024 * 1024;
const LIVE = "GET /v1/jobs/{id}/live";
/** Plays a live stream and hangs up after `length` bytes. Calls `playing` when audio arrives. */
async function listen(rig, id, length, control = {}, playing = () => {}) {
  const response = await rig.runtime.dispatchFetch(`${ORIGIN}/v1/jobs/${id}/live`, {
    headers: { Authorization: `Bearer ${SERVICE}`, "x-lab": JSON.stringify(control) },
  });
  assert.equal(response.status, 200);
  const chunks = [];
  let heard = 0;
  for await (const chunk of response.body) {
    playing("playing");
    chunks.push(chunk);
    heard += chunk.length;
    if (heard >= length) break;
  }
  return Buffer.concat(chunks);
}

async function liveReads(rig) {
  rig.upstream.padding = 8 * MIB;
  const id = await rig.job({ type: "track", id: "830", priority: "live" });
  await rig.settled(id);
  const params = { id };
  const { bytes } = await rig.send(LIVE, 200, { params });
  await rig.readsCounted("a full stream");
  await rig.send(LIVE, 206, { params, headers: { Range: `bytes=${MIB - 5}-${3 * MIB}` } });
  await rig.readsCounted("a partial stream");
  await listen(rig, id, bytes.length);
  await rig.readsCounted("a hang-up on the last byte");
  const heard = await listen(rig, id, 2 * MIB);
  await rig.readsCounted("a hang-up after 2 MiB");
  const rest = await rig.send(LIVE, 206, { params, headers: { Range: `bytes=${heard.length}-` } });
  assert.ok(Buffer.concat([heard, rest.bytes]).equals(bytes), "the retried stream has other bytes");
  await rig.readsCounted("a retried stream");
  await rig.send(LIVE, "storage_unavailable", { params, set: { faults: ["DOWNLOADS.get"] } });
  await rig.readsCounted("a failed read");

  // The first run breaks off after two parts. Another job then stores the track, and a retry copies it.
  rig.upstream.cut = 2 * MIB;
  const one = { type: "track", id: "831" };
  const broken = await rig.job({ ...one, priority: "live", max_retries: 0 });
  assert.equal((await rig.settled(broken)).status, "failed");
  rig.upstream.cut = null;
  await rig.settled(await rig.job(one));
  await rig.send("POST /v1/jobs/{id}/retry", 202, { params: { id: broken }, advance: 30_000 });
  const [stored] = (await rig.settled(broken)).tracks;
  assert.equal(stored.status, "done");
  const played = await rig.send(LIVE, 200, { params: { id: broken } });
  assert.equal(played.bytes.length, stored.bytes, "the retried job plays other bytes than its file");
}

/** The transfer reports its own reads when it ends, so each case ends it before it compares. */
async function openLiveReads(rig) {
  const make = (id) => rig.job({ type: "track", id, priority: "live" });
  rig.upstream.padding = 8 * MIB;
  for (const [track, sent, heard, after] of [
    ["840", 3 * MIB, 3 * MIB, "a hang-up while the next part is missing"],
    ["841", 1, 0, "a hang-up before the reply"],
  ]) {
    const { reached, release } = rig.upstream.hold(sent);
    const id = await make(track);
    await reached;
    const response = await rig.runtime.dispatchFetch(`${ORIGIN}/v1/jobs/${id}/live`, {
      headers: { Authorization: `Bearer ${SERVICE}`, "x-lab": JSON.stringify({ hangUp: heard }) },
    });
    assert.deepEqual(await response.json(), { replied: heard > 0 });
    await rig.readsStopped(after);
    release();
    await rig.settled(id);
    await rig.readsCounted(after);
  }

  const { release } = rig.upstream.hold(3 * MIB);
  const id = await make("842");
  const ended = assert.rejects(listen(rig, id, Infinity));
  await delay(200);
  await rig.send("DELETE /v1/jobs/{id}", 200, { params: { id } });
  await ended;
  release();
  await rig.settled(id);
  await rig.readsCounted("the job was cancelled");

  // A retry starts another run while a listener waits for a part of this one. Waits are real here:
  // the reader checks the job after a second, so it never sees it cancelled, and stalls after 25.
  const first = rig.upstream.hold(MIB);
  // A listener who hears nothing yet joins the retry instead, so the cancel waits for this one's audio.
  const params = { id: await make("843") };
  const real = { set: { speed: 1 }, advance: 0 };
  const audio = Promise.withResolvers();
  const cut = assert.rejects(listen(rig, params.id, Infinity, real, audio.resolve)).then(() => "ended");
  assert.equal(await Promise.race([cut, audio.promise]), "playing", "a stream of the first run");
  await rig.send("DELETE /v1/jobs/{id}", 200, { params, ...real });
  await rig.send("POST /v1/jobs/{id}/retry", 202, { params, ...real });
  const late = delay(5_000, "still open", { ref: false });
  assert.equal(await Promise.race([cut, late]), "ended", "a stream of the run before a retry");
  first.release();
  assert.equal((await rig.settled(params.id)).status, "done");
  const played = await rig.send(LIVE, 200, { params });
  assert.ok(played.bytes.length > 8 * MIB, "the retried job does not play to its end");
  await rig.readsCounted("the job was retried");
}

async function callbacks(rig) {
  const redeliver = "POST /v1/jobs/{id}/callback/redeliver";
  const told = (status) => (job) => job.callback?.status === status;
  rig.upstream.standing = [[/^callback\.example/, { status: 410 }]];
  const params = { id: await rig.job({ type: "track", id: "900", callback_url: CALLBACK, max_retries: 0 }) };
  await rig.settled(params.id, SERVICE, told("failed"));
  rig.upstream.standing = [];
  const moved = { ...policies, service: { ...policies.service, callback_urls: [] } };
  await rig.send(redeliver, "callback_url_not_allowed", {
    params, set: { env: { KEY_POLICIES: JSON.stringify(moved) } },
  });
  await rig.send(redeliver, "job_ledger_unavailable", { params, set: { faults: ["redeliver_callback"] } });
  await rig.send(redeliver, 200, { params });
  await rig.settled(params.id, SERVICE, told("delivered"));
  await rig.send(redeliver, "callback_not_redeliverable", { params });
  await rig.send(redeliver, "forbidden", { params: { id: JOB } });
  const silent = await rig.job({ type: "track", id: "901" });
  await rig.settled(silent);
  await rig.send(redeliver, "callback_not_redeliverable", { params: { id: silent } });
  await rig.send("POST /v1/keys/callback/rotate", 200, {
    key: OWNER, body: { label: "service" }, headers: { "Idempotency-Key": "a".repeat(64) },
  });
  const signed = await rig.job({ type: "track", id: "902", callback_url: CALLBACK });
  await rig.settled(signed, SERVICE, told("delivered"));
  assert.equal(rig.upstream.callbacks.length, 2);
  assert.ok(rig.upstream.callbacks[1].headers.has("X-Signature-Next"));
  const [{ post }] = Object.values(operationIds.get("POST /v1/jobs").callbacks.completion);
  const { schema } = post.requestBody.content["application/json"];
  for (const { headers, body } of rig.upstream.callbacks) {
    assert.deepEqual(schemaErrors(schema, JSON.parse(body)), []);
    for (const { name, required, schema } of post.parameters) {
      const text = headers.get(name);
      if (text === null && !required) continue;
      assert.deepEqual(schemaErrors(schema, headerValue(schema, text)), [], name);
    }
  }
}

async function keys(rig) {
  const [list, rotate, revoke, callback] =
    ["GET /v1/keys", "POST /v1/keys/rotate", "DELETE /v1/keys/{id}", "POST /v1/keys/callback/rotate"];
  const keyId = (key) => sha256(createHash("sha256").update(key).digest());
  const change = (id, expect, body, digit = "a", key = OWNER) =>
    rig.send(id, expect, { key, body, headers: { "Idempotency-Key": digit.repeat(64) } });
  await rig.send(list, 200, { key: OWNER });
  for (const [id, body] of [[rotate, {}], [callback, { label: "service" }]]) {
    await rig.send(id, "invalid_idempotency_key", { key: OWNER, body });
    await change(id, "invalid_idempotency_key", body, "A");
    await change(id, "invalid_json", "{");
    await change(id, "invalid_json", { ...body, extra: 1 });
    await change(id, "invalid_overlap", { ...body, overlap_seconds: 86_401 });
    await change(id, "body_too_large", "x".repeat(1025));
    await change(id, "length_required", withoutLength());
  }
  await change(rotate, "invalid_overlap", { overlap_seconds: 59 });
  await change(callback, "invalid_key_label", { label: "" });
  await change(callback, "invalid_key_label", { label: "x".repeat(65) });
  await change(callback, "key_not_found", { label: "nobody" });
  await change(callback, "callback_secret_not_configured", { label: "bare" });
  await change(callback, 200, { label: "service", overlap_seconds: 0 });
  for (let i = 0; i < 2; i += 1) {
    await change(callback, 200, { label: "service", overlap_seconds: 86_400 }, "b");
  }
  await change(callback, "idempotency_conflict", { label: "service" }, "b");
  await change(callback, "key_rotation_in_progress", { label: "service" }, "c");

  await rig.send(revoke, "invalid_key_id", { key: OWNER, params: { id: "bad" } });
  await rig.send(revoke, "key_not_found", { key: OWNER, params: { id: "0".repeat(64) } });
  await rig.send(revoke, "cannot_revoke_current_owner", { key: OWNER, params: { id: keyId(OWNER) } });
  for (let i = 0; i < 2; i += 1) await rig.send(revoke, 204, { key: OWNER, params: { id: keyId(READER) } });
  await rig.send("GET /v1/labels", "unauthorized", { key: READER });

  const minted = (await change(rotate, 200, {}, "d")).json.api_key;
  await change(rotate, 200, {}, "d");
  await change(rotate, "idempotency_conflict", { overlap_seconds: 60 }, "d");
  await change(rotate, "key_rotation_in_progress", { overlap_seconds: 86_400 }, "e", minted);
  await rig.send(list, "forbidden", { key: OWNER });
  await rig.send(list, 200, { key: minted });
  await rig.send("GET /v1/keys/usage", 200, { key: minted });
  await rig.send("GET /v1/usage", 200, { key: minted, query: { all: "true", from: today(29) } });
}

async function canary(rig) {
  const id = "POST /v1/ops/smoke-canary";
  const broken = (code, set) => rig.send(id, code, { key: OWNER, set });
  await broken("canary_key_unavailable", { faults: ["CREDENTIALS.get"] });
  await broken("canary_storage_unavailable", { faults: ["DOWNLOADS.put"] });
  await broken("job_ledger_unavailable", { faults: ["install_canary"] });
  await broken(200);
  await broken(200);
  await broken("canary_response_mismatch", { env: { DEPLOY_COMMIT: "dirty" } });
  await rig.send("GET /health", 200, { key: null });
  await rig.send("GET /health", 200, { key: null, set: { env: { DEPLOY_COMMIT: null } } });
  // The real limiter passes 60 requests in each clock minute, and the run may cross into a second one.
  const self = "GET /v1/keys/self";
  const limited = { set: { limiter: "real" } };
  let passed = 0;
  while (passed < 121 && (await rig.send(self, undefined, limited)).status === 200) passed += 1;
  assert.ok(passed >= 60 && passed < 121, `the limiter passed ${passed} requests`);
}

async function cached(rig) {
  for (const [id, options] of [
    ["GET /v1/albums/{id}", { params: { id: "a100" } }], ["GET /v1/labels", {}],
    ["GET /v1/resolve", minimal["GET /v1/resolve"]], ["GET /v1/match", minimal["GET /v1/match"]],
  ]) {
    // A reply is stored after it is sent, so ask until one needs no provider call.
    let before;
    do {
      before = rig.upstream.calls;
      await rig.send(id, 200, options);
    } while (rig.upstream.calls !== before);
    const advance = id === "GET /v1/match" ? 610_000 : 86_460_000;
    const { headers } = await rig.send(id, 200, { ...options, advance });
    assert.equal(headers.get("X-Catalog-Cache"), "stale", `${id} served no stale entry`);
  }
}

const stages = {
  parameters, gates, "provider failures": providerFailures, sessions, "track files": trackFiles, batches,
  "starts required": startsRequired, "restored ledger": restoredLedger,
  "job requests": jobRequests, starts, "playlist jobs": playlistJobs, "job states": jobStates,
  "stored files": storedFiles, "live jobs": liveJobs, callbacks, keys, canary, "cached replies": cached,
  "live reads": liveReads, "open live reads": openLiveReads,
};

/** Documented, and nothing here can produce them. */
const unproduced = [
  // A request whose URL does not parse never reaches the Worker.
  "400 invalid_request_url",
  // Only a job's track error carries this one.
  "502 upstream_timeout",
  // Every file a job stores today has a more exact type.
  "GET /v1/jobs/{id}/files/{name} 200 application/octet-stream",
  "GET /v1/jobs/{id}/files/{name} 206 application/octet-stream",
];

const rows = [];
describe("every response matches openapi.json", { concurrency: true, timeout: 180_000 }, () => {
  for (const [name, stage] of Object.entries(stages)) {
    test(name, async () => {
      const rig = new Rig();
      try {
        await rig.start({ cache: stage === cached });
        await stage(rig);
      } finally {
        rows.push(...rig.rows);
        await rig.stop();
      }
      assert.deepEqual(rig.mismatches, []);
      assert.deepEqual(rig.upstream.strangers, [], "the Worker called an unknown host");
    });
  }
});

test("every documented status, error code and content type was produced", () => {
  const seen = new Set(rows.flatMap(({ id, status, code, type }) =>
    [`${id} ${status}`, `${status} ${code}`, `${id} ${status} ${type}`]));
  const documented = operations.flatMap(({ id, responses }) =>
    Object.entries(responses).flatMap(([status, response]) => {
      const types = Object.keys(deref(response).content ?? {});
      return [`${id} ${status}`, ...types.map((type) => `${id} ${status} ${type}`)];
    }));
  for (const [code, { statuses }] of Object.entries(spec["x-error-codes"])) {
    documented.push(...statuses.map((status) => `${status} ${code}`));
  }
  assert.deepEqual(documented.filter((item) => !seen.has(item)).sort(), unproduced);
});
