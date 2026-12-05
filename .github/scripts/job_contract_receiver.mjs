// Fixture deployed only beside a keyed test site. Receipts contain no callback data beyond proof.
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
  if (!(await verifies(body, signatures, env.CALLBACK_SIGNING_KEY)) &&
      !(previous && now < Number(env.CALLBACK_PREVIOUS_EXPIRES_AT_MS) &&
        await verifies(body, signatures, previous))) {
    return new Response(null, { status: 401 });
  }

  let event;
  try {
    event = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return new Response(null, { status: 422 });
  }
  const { event: kind, job, attempt, sent_at: sentAt } = event ?? {};
  const cancelled = job?.type === "album" && job.status === "cancelled";
  const completed = job?.type === "track" && job.status === "done";
  if (kind !== "job.finished" || !(cancelled || completed) ||
      typeof job.id !== "string" || !jobId.test(job.id) ||
      !(cancelled ? attempt === 1 : [1, 2].includes(attempt)) || sentAt !== Number(timestamp)) {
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

export default {
  async fetch(request, env) {
    const path = new URL(request.url).pathname;
    if (request.method === "POST" && path === "/callback") return receive(request, env);
    if (request.method !== "GET") return new Response(null, { status: 404 });
    if (request.headers.get("Authorization") !== `Bearer ${env.RECEIPT_KEY}`) {
      return new Response(null, { status: 401 });
    }
    if (path === "/ready") return new Response(null, { status: 204 });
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
