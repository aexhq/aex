import { performance } from "node:perf_hooks";
import { setImmediate as yieldIO, setTimeout as sleep } from "node:timers/promises";

const MAX_MEMORY = 2 * 1024 ** 3;

function bounded(name, value, minimum, maximum, integer = true) {
  if (!Number.isFinite(value) || value < minimum || value > maximum || (integer && !Number.isInteger(value))) {
    throw new RangeError(`${name} must be ${integer ? "an integer" : "a number"} in [${minimum}, ${maximum}]`);
  }
  return value;
}

function distribution(samples) {
  if (!samples.length) return { count: 0, p50_ms: null, p95_ms: null, p99_ms: null, max_ms: null };
  samples.sort((a, b) => a - b);
  const percentile = (q) => samples[Math.ceil(samples.length * q) - 1];
  return { count: samples.length, p50_ms: percentile(.5), p95_ms: percentile(.95), p99_ms: percentile(.99), max_ms: samples.at(-1) };
}

class ResponseLimit extends Error {}

async function consume(response, maximum) {
  if (!response.body) return 0;
  const reader = response.body.getReader();
  let bytes = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return bytes;
      bytes += value.byteLength;
      if (bytes > maximum) throw new ResponseLimit("response body exceeds measurement limit");
    }
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

// Measures HTTP completion, not accepted-turn completion. No implicit warmup or action retries.
// memoryUsage must include every owned fixture process when the fixture is not in this process.
export async function measure(url, token, options = {}) {
  if (!options || typeof options !== "object" || Array.isArray(options)) {
    throw new TypeError("benchmark options must be an object");
  }
  const requests = bounded("requests", options.requests ?? 100, 1, 100_000);
  const concurrency = bounded("concurrency", options.concurrency ?? 1, 1, 256);
  const durationMs = bounded("durationMs", options.durationMs ?? 60_000, 1, 60_000);
  const timeoutMs = bounded("timeoutMs", options.timeoutMs ?? Math.min(5_000, durationMs), 1, durationMs);
  const maxResponseBytes = bounded("maxResponseBytes", options.maxResponseBytes ?? 1024 ** 2, 1, 16 * 1024 ** 2);
  const maxMemoryBytes = bounded("maxMemoryBytes", options.maxMemoryBytes ?? MAX_MEMORY, 1, MAX_MEMORY);
  const rate = options.rate === undefined ? null : bounded("rate", options.rate, .01, 1_000_000, false);
  if (rate !== null && (requests - 1) * 1000 / rate >= durationMs) {
    throw new RangeError("scheduled arrivals must fit within durationMs");
  }
  const target = new URL(url);
  if (!["http:", "https:"].includes(target.protocol) || target.username || target.password) {
    throw new TypeError("benchmark requires an HTTP URL without embedded credentials");
  }
  const request = options.request ?? (() => ({}));
  const fetcher = options.fetch ?? fetch;
  const memoryUsage = options.memoryUsage ?? (() => process.memoryUsage().rss);
  for (const [name, value] of Object.entries({ request, fetcher, memoryUsage })) {
    if (typeof value !== "function") throw new TypeError(`${name} must be a function`);
  }

  const controller = new AbortController();
  const signal = options.signal ? AbortSignal.any([controller.signal, options.signal]) : controller.signal;
  let stopReason = null;
  let peakMemory = 0;
  let active = 0;
  let peakActive = 0;
  let next = 0;
  const counts = { requested: requests, offered: 0, attempted: 0, completed: 0, succeeded: 0, rejected: 0, http_failed: 0, generator_dropped: 0 };
  const errors = { timeout: 0, cancelled: 0, network: 0, response_limit: 0, request: 0 };
  const statuses = {};
  const latency = [], successfulLatency = [], serviceLatency = [], schedulingDelay = [];
  const start = performance.now();
  const cpuStart = process.cpuUsage();
  let lastOffered = start;
  let lastFinished = start;
  const stop = (reason) => {
    stopReason ??= reason;
    controller.abort();
  };
  const checkMemory = () => {
    try {
      const rss = memoryUsage();
      if (!Number.isFinite(rss) || rss < 0) throw new TypeError("invalid memory sample");
      peakMemory = Math.max(peakMemory, rss);
      if (rss > maxMemoryBytes) stop("memory_limit");
    } catch {
      stop("resource_monitor_failed");
    }
  };
  checkMemory();
  const deadline = setTimeout(() => stop("duration_limit"), durationMs);
  const memoryTimer = setInterval(checkMemory, 50);

  async function perform(index, scheduledAt) {
    const began = performance.now();
    const timeout = AbortSignal.timeout(timeoutMs);
    const requestSignal = AbortSignal.any([signal, timeout]);
    counts.attempted++;
    active++;
    peakActive = Math.max(peakActive, active);
    let ok = false;
    let sending = false;
    try {
      const init = request(index);
      if (!init || typeof init !== "object" || typeof init.then === "function") {
        throw new TypeError("request must return synchronous fetch options");
      }
      const headers = new Headers(init.headers);
      if (token) headers.set("authorization", `Bearer ${token}`);
      sending = true;
      const response = await fetcher(target, { ...init, headers, signal: requestSignal, redirect: "manual" });
      statuses[response.status] = (statuses[response.status] ?? 0) + 1;
      await consume(response, maxResponseBytes);
      counts.completed++;
      ok = response.ok;
      if (ok) counts.succeeded++;
      else if (response.status === 429 || response.status === 503) counts.rejected++;
      else counts.http_failed++;
    } catch (error) {
      if (!sending) {
        errors.request++;
        stop("request_generator_failed");
      } else if (error instanceof ResponseLimit) errors.response_limit++;
      else if (signal.aborted) errors.cancelled++;
      else if (timeout.aborted) errors.timeout++;
      else errors.network++;
    } finally {
      active--;
      lastFinished = performance.now();
      const elapsed = lastFinished - scheduledAt;
      latency.push(elapsed);
      serviceLatency.push(lastFinished - began);
      if (ok) successfulLatency.push(elapsed);
    }
  }

  try {
    if (rate === null) {
      await Promise.all(Array.from({ length: Math.min(concurrency, requests) }, async () => {
        while (!signal.aborted && next < requests) {
          const index = next++;
          lastOffered = performance.now();
          counts.offered++;
          await perform(index, lastOffered);
          await yieldIO();
        }
      }));
    } else {
      const pending = new Set();
      for (let index = 0; index < requests && !signal.aborted; index++) {
        const scheduledAt = start + index * 1000 / rate;
        const wait = scheduledAt - performance.now();
        if (wait > 0) await sleep(wait, undefined, { signal }).catch(() => {});
        if (signal.aborted) break;
        lastOffered = performance.now();
        counts.offered++;
        schedulingDelay.push(Math.max(0, lastOffered - scheduledAt));
        if (pending.size === concurrency) {
          // Do not turn open-loop arrivals into a hidden client queue or a closed-loop test.
          counts.generator_dropped++;
        } else {
          const operation = perform(index, scheduledAt).finally(() => pending.delete(operation));
          pending.add(operation);
        }
        if ((index + 1) % 64 === 0) await yieldIO();
      }
      await Promise.all(pending);
    }
  } finally {
    clearTimeout(deadline);
    clearInterval(memoryTimer);
    checkMemory();
  }
  if (signal.aborted) stopReason ??= "cancelled";
  const elapsed = performance.now() - start;
  const cpu = process.cpuUsage(cpuStart);
  const failed = Object.values(errors).reduce((sum, count) => sum + count, 0);
  return {
    mode: rate === null ? "closed_loop" : "open_loop",
    unit: "http_request",
    limits: { requests, concurrency, rate, duration_ms: durationMs, timeout_ms: timeoutMs, response_bytes: maxResponseBytes, memory_bytes: maxMemoryBytes },
    ...counts,
    failed,
    unoffered: requests - counts.offered,
    pending: counts.attempted - counts.completed - failed,
    // Statuses count received headers; completed counts fully consumed responses.
    statuses, errors,
    stop_reason: stopReason,
    generator_limited: counts.generator_dropped > 0,
    duration_ms: elapsed,
    drain_ms: Math.max(0, lastFinished - lastOffered),
    succeeded_per_second: counts.succeeded * 1000 / elapsed,
    attempted_per_second: counts.attempted * 1000 / elapsed,
    latency_ms: distribution(latency),
    successful_latency_ms: distribution(successfulLatency),
    service_latency_ms: distribution(serviceLatency),
    scheduling_delay_ms: distribution(schedulingDelay),
    peak_in_flight: peakActive,
    peak_observed_memory_bytes: peakMemory,
    memory_scope: options.memoryScope ?? "client_process",
    process_cpu_ms: (cpu.user + cpu.system) / 1000,
  };
}
