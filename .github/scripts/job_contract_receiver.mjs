// Shared callback verification for the disposable contract and rehearsal Workers.
const jobId = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const receiptPath = /^\/receipts\/([a-f0-9-]+)\/([12])$/;
const signatureHeader = /^sha256=([a-f0-9]{64})$/;
const encoder = new TextEncoder();
const maxBody = 4096;

async function readBody(request) {
  const reader = request.body?.getReader();
  if (!reader) return null;
  const bytes = new Uint8Array(maxBody);
  let length = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return bytes.subarray(0, length);
    if (length + value.length > maxBody) {
      await reader.cancel();
      return null;
    }
    bytes.set(value, length);
    length += value.length;
  }
}

function proofKey(id, attempt) {
  return `tmp/contract-receipts/${id}/${attempt}`;
}

async function verifies(body, signatures, secret) {
  const key = await crypto.subtle.importKey(
    "raw", encoder.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["verify"],
  );
  for (const signature of signatures) {
    const mac = Uint8Array.from(signature[1].match(/../g), (pair) => Number.parseInt(pair, 16));
    if (await crypto.subtle.verify("HMAC", key, mac, body)) return true;
  }
  return false;
}

async function receive(request, env) {
  const signature = signatureHeader.exec(request.headers.get("X-Signature") ?? "");
  const next = signatureHeader.exec(request.headers.get("X-Signature-Next") ?? "");
  const timestamp = request.headers.get("X-Signature-Timestamp") ?? "";
  const now = Date.now();
  if (!signature || !/^\d{10}$/.test(timestamp) || Math.abs(now / 1000 - Number(timestamp)) > 300) {
    return new Response(null, { status: 401 });
  }
  const body = await readBody(request);
  if (!body) return new Response(null, { status: 413 });
  const signatures = next ? [signature, next] : [signature];
  const previous = env.CALLBACK_PREVIOUS_SIGNING_KEY;
  if (!env.CALLBACK_SIGNING_KEY ||
      (!(await verifies(body, signatures, env.CALLBACK_SIGNING_KEY)) &&
      !(previous && now < Number(env.CALLBACK_PREVIOUS_EXPIRES_AT_MS) &&
        await verifies(body, signatures, previous)))) {
    return new Response(null, { status: 401 });
  }

  let event;
  try {
    event = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return new Response(null, { status: 422 });
  }
  const { event: kind, job, attempt, sent_at: sentAt } = event ?? {};
  if (sentAt !== Number(timestamp)) return new Response(null, { status: 401 });
  if (kind !== "job.finished" || typeof job?.id !== "string" || !jobId.test(job.id) ||
      !Number.isSafeInteger(attempt) || attempt < 1) {
    return new Response(null, { status: 422 });
  }
  if (env.REHEARSAL_RECEIPTS) {
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", body));
    const hex = Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join("");
    await env.REHEARSAL_RECEIPTS.put(
      `${job.id}/${hex}`,
      JSON.stringify({ signature_verified: true, callback: event }),
      { expirationTtl: 86400 },
    );
    return new Response(null, { status: 204 });
  }
  const cancelled = job?.type === "album" && job.status === "cancelled";
  const completed = job?.type === "track" && job.status === "done";
  if (!(cancelled ? attempt === 1 : completed && [1, 2].includes(attempt))) {
    return new Response(null, { status: 422 });
  }
  if (attempt === 2 && !(await env.RECEIPTS.head(proofKey(job.id, 1)))) {
    return new Response(null, { status: 422 });
  }
  const status = completed && attempt === 1 ? 503 : 204;
  await env.RECEIPTS.put(proofKey(job.id, attempt), JSON.stringify({
    job: job.id, job_status: job.status, attempt, sent_at: sentAt, status,
  }));
  return new Response(null, { status });
}

async function readRehearsalReceipts(url, kv) {
  const id = url.pathname.slice("/receipts/".length);
  if (!url.pathname.startsWith("/receipts/") || !jobId.test(id)) {
    return new Response(null, { status: 404 });
  }
  const cursor = url.searchParams.get("cursor") || undefined;
  const page = await kv.list({ prefix: `${id}/`, limit: 20, cursor });
  const receipts = await Promise.all(page.keys.map(({ name }) => kv.get(name, "json")));
  return Response.json({
    receipts: receipts.filter((receipt) => receipt !== null),
    cursor: page.list_complete ? null : page.cursor,
  }, { headers: { "Cache-Control": "no-store" } });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const path = url.pathname;
    if (request.method === "POST" && path === "/callback") return receive(request, env);
    if (request.method !== "GET") return new Response(null, { status: 404 });
    if (!env.RECEIPT_KEY || request.headers.get("Authorization") !== `Bearer ${env.RECEIPT_KEY}`) {
      return new Response(null, { status: 401 });
    }
    if (path === "/ready") return new Response(null, { status: 204 });
    if (env.REHEARSAL_RECEIPTS) return readRehearsalReceipts(url, env.REHEARSAL_RECEIPTS);
    const id = path.slice("/job-objects/".length);
    if (path.startsWith("/job-objects/") && jobId.test(id)) {
      const { objects } = await env.RECEIPTS.list({ prefix: `jobs/${id}/`, limit: 1 });
      return Response.json({ empty: objects.length === 0 });
    }
    const match = receiptPath.exec(path);
    if (!match || !jobId.test(match[1])) return new Response(null, { status: 404 });
    const object = await env.RECEIPTS.get(proofKey(match[1], match[2]));
    if (!object) return new Response(null, { status: 404 });
    return new Response(object.body, {
      headers: { "Content-Type": "application/json", "Cache-Control": "no-store" },
    });
  },
};
