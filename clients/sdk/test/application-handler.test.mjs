import assert from "node:assert/strict";
import test from "node:test";
import { createApplicationHandler } from "../dist/index.js";

const credential = "x".repeat(32);
const descriptor = {
  name: "read",
  description: "Read",
  input_schema: { type: "object", properties: {}, additionalProperties: false },
  output_schema: { type: "integer" },
};
const invocation = () => ({
  tenant_id: "tenant",
  session_id: "session",
  call_id: "call",
  tool: descriptor,
  arguments: {},
  deadline_at_ms: Date.now() + 20000,
  completion: { url: `https://api.example/v1/tool-completions/${"a".repeat(64)}` },
});
const request = (signal, body = JSON.stringify(invocation())) => new Request("https://app.example/tools", {
  method: "POST",
  headers: { authorization: `Bearer ${credential}` },
  body,
  signal,
  duplex: "half",
});
const handlerFor = run => createApplicationHandler({
  credential,
  gatewayOrigin: "https://api.example",
  tools: [{ ...descriptor, run }],
});

test("already cancelled application requests do not start a tool", { timeout: 5000 }, async () => {
  let runs = 0;
  const handler = handlerFor(() => { runs++; return 42; });
  const response = await handler(request(AbortSignal.abort()));
  assert.equal((await response.json()).unknown_outcome, true);
  assert.equal(runs, 0);
  const healthy = await handler(request());
  assert.equal((await healthy.json()).structured_content, 42);
  assert.equal(runs, 1);
});

test("cancelling an incomplete application body retires the pending read", { timeout: 5000 }, async t => {
  const controller = new AbortController();
  const reading = Promise.withResolvers();
  let source;
  let cancellations = 0;
  let runs = 0;
  const body = new ReadableStream({
    start(value) { source = value; },
    pull() { reading.resolve(); },
    cancel() { cancellations++; },
  }, { highWaterMark: 0 });
  const pending = handlerFor(() => { runs++; return 42; })(request(controller.signal, body));
  let timer;
  t.after(async () => {
    clearTimeout(timer);
    controller.abort();
    if (!cancellations) source.close();
    await pending;
  });
  await reading.promise;
  controller.abort();
  const settled = await Promise.race([
    pending.then(() => true),
    new Promise(resolve => { timer = setTimeout(() => resolve(false), 1000); }),
  ]);
  assert.equal(settled, true, "request cancellation left the body read pending");
  assert.equal(cancellations, 1);
  assert.equal(runs, 0);
  assert.equal((await (await pending).json()).unknown_outcome, true);
});

test("an oversized application body does not wait for external stream cleanup", { timeout: 5000 }, async t => {
  const cancelling = Promise.withResolvers();
  const cleanup = Promise.withResolvers();
  let runs = 0;
  const body = new ReadableStream({
    start(controller) { controller.enqueue(new Uint8Array(131073)); },
    cancel() { cancelling.resolve(); return cleanup.promise; },
  }, { highWaterMark: 0 });
  const pending = handlerFor(() => { runs++; return 42; })(request(undefined, body));
  let timer;
  t.after(async () => {
    clearTimeout(timer);
    cleanup.resolve();
    await pending;
  });
  await cancelling.promise;
  const settled = await Promise.race([
    pending.then(() => true),
    new Promise(resolve => { timer = setTimeout(() => resolve(false), 1000); }),
  ]);
  assert.equal(settled, true, "external cleanup kept the rejected handler pending");
  assert.equal(runs, 0);
  assert.equal((await (await pending).json()).unknown_outcome, true);
});

test("a started application tool still receives cooperative cancellation", { timeout: 5000 }, async t => {
  const controller = new AbortController();
  const started = Promise.withResolvers();
  let runs = 0;
  let observed = false;
  t.after(() => controller.abort());
  const handler = handlerFor(async (_input, context) => {
    runs++;
    const stopped = new Promise(resolve => context.signal.addEventListener("abort", () => {
      observed = true;
      resolve();
    }, { once: true }));
    started.resolve();
    await stopped;
    return 42;
  });
  const pending = handler(request(controller.signal));
  await started.promise;
  controller.abort();
  assert.equal((await (await pending).json()).unknown_outcome, true);
  assert.equal(runs, 1);
  assert.equal(observed, true);
});
