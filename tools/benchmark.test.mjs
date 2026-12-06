import assert from "node:assert/strict";
import { createServer } from "node:http";
import { performance } from "node:perf_hooks";
import { setImmediate as yieldIO } from "node:timers/promises";
import test from "node:test";
import { measure } from "./benchmark.mjs";

const limits = { durationMs: 2_000, timeoutMs: 500 };

function accounted(result) {
  assert.equal(result.requested, result.offered + result.unoffered);
  assert.equal(result.offered, result.attempted + result.generator_dropped);
  assert.equal(result.attempted, result.completed + result.failed);
  assert.equal(result.completed, result.succeeded + result.rejected + result.http_failed);
  assert.equal(result.pending, 0);
}

async function server(t, handler) {
  const instance = createServer(handler);
  await new Promise((resolve) => instance.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve, reject) => {
    instance.close((error) => error ? reject(error) : resolve());
    instance.closeAllConnections();
  }));
  return `http://127.0.0.1:${instance.address().port}`;
}

test("closed-loop measurement bounds concurrent work and accounts for HTTP outcomes", async () => {
  let active = 0, peak = 0;
  const codes = [200, 202, 429, 503, 500];
  const result = await measure("http://127.0.0.1", "fixture", {
    ...limits, requests: 40, concurrency: 4,
    request: (index) => ({ headers: { "x-index": String(index) } }),
    fetch: async (_url, init) => {
      assert.equal(init.headers.get("authorization"), "Bearer fixture");
      assert.equal(init.redirect, "manual");
      active++;
      peak = Math.max(peak, active);
      await yieldIO();
      active--;
      return new Response("ok", { status: codes[Number(init.headers.get("x-index")) % codes.length] });
    },
  });
  accounted(result);
  assert.equal(result.attempted, 40);
  assert.equal(result.succeeded, 16);
  assert.equal(result.rejected, 16);
  assert.equal(result.http_failed, 8);
  assert.equal(result.failed, 0);
  assert.equal(result.peak_in_flight, 4);
  assert.equal(peak, 4);
  assert.equal(active, 0);
  assert.equal(result.latency_ms.count, 40);
  assert.equal(result.successful_latency_ms.count, 16);
  assert.ok(result.latency_ms.p50_ms <= result.latency_ms.p95_ms);
  assert.ok(result.latency_ms.p95_ms <= result.latency_ms.p99_ms);
  assert.equal(result.stop_reason, null);
});

test("open-loop saturation sheds arrivals explicitly instead of waiting for a client slot", async () => {
  let started = 0, released = 0;
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 32, concurrency: 2, rate: 1_000_000, timeoutMs: 100,
    fetch: (_url, { signal }) => new Promise((_resolve, reject) => {
      started++;
      signal.addEventListener("abort", () => { released++; reject(signal.reason); }, { once: true });
    }),
  });
  accounted(result);
  assert.equal(result.offered, 32);
  assert.equal(started, 2);
  assert.equal(released, 2);
  assert.equal(result.generator_dropped, 30);
  assert.equal(result.generator_limited, true);
  assert.equal(result.errors.timeout, 2);
  assert.equal(result.succeeded, 0);
  assert.equal(result.scheduling_delay_ms.count, 32);
});

test("request deadlines include stalled response bodies and do not retry requests", async (t) => {
  let calls = 0;
  const url = await server(t, (_request, response) => {
    calls++;
    response.writeHead(200);
    response.write("partial");
  });
  const result = await measure(url, "", { ...limits, requests: 3, concurrency: 3, timeoutMs: 100 });
  accounted(result);
  assert.equal(calls, 3);
  assert.equal(result.completed, 0);
  assert.equal(result.succeeded, 0);
  assert.equal(result.errors.timeout, 3);
});

test("oversized responses fail without buffering the complete body", async (t) => {
  const url = await server(t, (_request, response) => response.end("too large"));
  const result = await measure(url, "", { ...limits, requests: 1, maxResponseBytes: 4 });
  accounted(result);
  assert.equal(result.errors.response_limit, 1);
  assert.equal(result.statuses[200], 1);
  assert.equal(result.completed, 0);
});

test("redirects are recorded and never followed into another operation", async (t) => {
  let destinationCalls = 0;
  const url = await server(t, (request, response) => {
    if (request.url === "/destination") destinationCalls++;
    response.writeHead(302, { location: "/destination" }).end();
  });
  const result = await measure(url, "", { ...limits, requests: 1 });
  accounted(result);
  assert.equal(destinationCalls, 0);
  assert.equal(result.http_failed, 1);
  assert.equal(result.statuses[302], 1);
});

test("network failures remain visible while independent requests continue", async () => {
  let calls = 0;
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 10, concurrency: 3,
    fetch: async () => {
      if (++calls % 2) throw new Error("injected connection loss");
      return new Response("ok");
    },
  });
  accounted(result);
  assert.equal(result.errors.network, 5);
  assert.equal(result.succeeded, 5);
  assert.equal(calls, 10);
});

test("percentiles use numeric nearest-rank samples, including the tail", async (t) => {
  let now = 0, calls = 0;
  t.mock.method(performance, "now", () => now);
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 100,
    fetch: async () => {
      now += 100 - calls++;
      return new Response("ok");
    },
  });
  assert.deepEqual(result.latency_ms, { count: 100, p50_ms: 50, p95_ms: 95, p99_ms: 99, max_ms: 100 });
  assert.deepEqual(result.successful_latency_ms, result.latency_ms);
  accounted(result);
});

test("caller cancellation aborts pending requests without scheduling the remainder", async () => {
  const controller = new AbortController();
  let calls = 0;
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 10, concurrency: 2, signal: controller.signal,
    fetch: (_url, { signal }) => new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
      if (++calls === 2) controller.abort();
    }),
  });
  accounted(result);
  assert.equal(result.stop_reason, "cancelled");
  assert.equal(result.attempted, 2);
  assert.equal(result.errors.cancelled, 2);
  assert.equal(result.unoffered, 8);
});

test("memory breach cancels in-flight work and stops further admission", async () => {
  let active = 0;
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 100, concurrency: 4, maxMemoryBytes: 100,
    memoryUsage: () => active ? 101 : 10,
    memoryScope: "fixture",
    fetch: (_url, { signal }) => new Promise((_resolve, reject) => {
      active++;
      signal.addEventListener("abort", () => { active--; reject(signal.reason); }, { once: true });
    }),
  });
  accounted(result);
  assert.equal(result.stop_reason, "memory_limit");
  assert.equal(result.attempted, 4);
  assert.equal(result.unoffered, 96);
  assert.equal(result.errors.cancelled, 4);
  assert.equal(result.peak_observed_memory_bytes, 101);
  assert.equal(active, 0);
});

test("a broken resource monitor fails closed before dispatch", async () => {
  const result = await measure("http://127.0.0.1", "", {
    ...limits, requests: 2,
    memoryUsage: () => { throw new Error("monitor unavailable"); },
    fetch: async () => assert.fail("must not dispatch without resource accounting"),
  });
  accounted(result);
  assert.equal(result.attempted, 0);
  assert.equal(result.stop_reason, "resource_monitor_failed");
  assert.equal(result.latency_ms.p99_ms, null);
});

test("global deadline bounds drain, with every unfinished request accounted for", async () => {
  const result = await measure("http://127.0.0.1", "", {
    requests: 20, concurrency: 2, durationMs: 100, timeoutMs: 100,
    fetch: (_url, { signal }) => new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    }),
  });
  accounted(result);
  assert.equal(result.stop_reason, "duration_limit");
  assert.equal(result.attempted, 2);
  assert.equal(result.unoffered, 18);
  assert.equal(result.errors.cancelled, 2);
});

test("invalid or unbounded workloads are rejected before issuing requests", async () => {
  for (const options of [
    { requests: 0 }, { requests: 100_001 }, { concurrency: 257 }, { rate: 0 },
    { durationMs: 60_001 }, { maxMemoryBytes: 2 * 1024 ** 3 + 1 }, { timeoutMs: Infinity },
    { requests: 100, rate: 1, durationMs: 1_000 }, { request: false }, { fetch: "invalid" },
  ]) {
    await assert.rejects(measure("http://127.0.0.1", "", {
      ...options, fetch: options.fetch ?? (async () => assert.fail("invalid options must not dispatch")),
    }));
  }
  for (const options of [100, null, []]) {
    await assert.rejects(measure("http://127.0.0.1", "", options), TypeError);
  }
});
