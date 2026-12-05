import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { test } from "node:test";
import receiver from "../job_contract_receiver.mjs";

const job = { id: "00000000-0000-4000-8000-000000000001", type: "track", status: "done" };
const signingKey = "fixture-callback-signing-key";
const receiptKey = "fixture-receipt-key";

function environment() {
  const receipts = new Map();
  return {
    CALLBACK_SIGNING_KEY: signingKey,
    RECEIPT_KEY: receiptKey,
    RECEIPTS: {
      async head(key) { return receipts.has(key); },
      async get(key) { return receipts.has(key) ? { body: receipts.get(key) } : null; },
      async put(key, value) { receipts.set(key, value); },
    },
  };
}

function callback(attempt, {
  corrupt = false,
  timestamp = Math.floor(Date.now() / 1000),
  primary = signingKey,
  next,
  summary = job,
} = {}) {
  const body = JSON.stringify({ event: "job.finished", job: summary, attempt, sent_at: timestamp });
  const sign = (key) => `sha256=${createHmac("sha256", key).update(body).digest("hex")}`;
  const headers = { "X-Signature": sign(primary), "X-Signature-Timestamp": String(timestamp) };
  if (next) headers["X-Signature-Next"] = sign(next);
  return new Request("https://receiver.example/callback", {
    method: "POST",
    body: corrupt ? `${body}\n` : body,
    headers,
  });
}

function receipt(attempt, key) {
  return new Request(`https://receiver.example/receipts/${job.id}/${attempt}`, {
    headers: key ? { Authorization: `Bearer ${key}` } : {},
  });
}

test("receipts attest to a signed 503 and its successful retry", async () => {
  const env = environment();
  assert.equal((await receiver.fetch(callback(2), env)).status, 422);
  assert.equal((await receiver.fetch(callback(1), env)).status, 503);
  assert.equal((await receiver.fetch(callback(2), env)).status, 204);
  assert.equal((await receiver.fetch(receipt(1), env)).status, 401);
  for (const [attempt, status] of [[1, 503], [2, 204]]) {
    const reply = await receiver.fetch(receipt(attempt, receiptKey), env);
    assert.equal(reply.status, 200);
    const proof = await reply.json();
    assert.deepEqual(proof, { job: job.id, job_status: "done", attempt, status, sent_at: proof.sent_at });
    assert.equal(typeof proof.sent_at, "number");
  }
});

test("the cancellation receipt records the signed job status", async () => {
  const env = environment();
  const summary = { ...job, type: "album", status: "cancelled" };
  assert.equal((await receiver.fetch(callback(2, { summary }), env)).status, 422);
  assert.equal((await receiver.fetch(callback(1, { summary }), env)).status, 204);
  const reply = await receiver.fetch(receipt(1, receiptKey), env);
  assert.equal((await reply.json()).job_status, "cancelled");
});

test("a modified body or stale timestamp cannot create a receipt", async () => {
  const env = environment();
  assert.equal((await receiver.fetch(callback(1, { corrupt: true }), env)).status, 401);
  assert.equal((await receiver.fetch(callback(1, { timestamp: 1_700_000_000 }), env)).status, 401);
  assert.equal((await receiver.fetch(receipt(1, receiptKey), env)).status, 404);
});

test("the receiver accepts both secrets during overlap and only the new one afterward", async () => {
  const env = environment();
  const replacement = "replacement-fixture-callback-signing-key";
  assert.equal((await receiver.fetch(callback(1, { next: replacement }), env)).status, 503);
  env.CALLBACK_SIGNING_KEY = replacement;
  env.CALLBACK_PREVIOUS_SIGNING_KEY = signingKey;
  env.CALLBACK_PREVIOUS_EXPIRES_AT_MS = Date.now() + 60_000;
  assert.equal((await receiver.fetch(callback(1), env)).status, 503);
  assert.equal((await receiver.fetch(callback(1, { next: replacement }), env)).status, 503);
  assert.equal((await receiver.fetch(callback(1, { primary: replacement }), env)).status, 503);
  env.CALLBACK_PREVIOUS_EXPIRES_AT_MS = Date.now() - 1;
  assert.equal((await receiver.fetch(callback(1), env)).status, 401);
  assert.equal((await receiver.fetch(callback(1, { primary: replacement }), env)).status, 503);
});
