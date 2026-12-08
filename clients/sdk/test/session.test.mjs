import assert from "node:assert/strict";
import test from "node:test";
import { z } from "zod";
import { Aex, AexSessionHandle, Brain } from "../dist/index.js";

test("session lifecycle delegates close, rebind and deletion to its owning Brain client",async()=>{
  const calls=[];const client=new Brain("https://brain.example","token",async(url,init)=>{calls.push({url:String(url),init});return Response.json({});});
  const session=new AexSessionHandle(client,{id:"s",status:"idle"});await session.close();await session.delete();assert.deepEqual(calls.map(call=>[new URL(call.url).pathname,call.init.method]),[["/sessions/s/close","POST"],["/sessions/s","DELETE"]]);await client.dispose();
});

test("Aex close aborts a typed answer read and blocks later sends", async () => {
  const reading = Promise.withResolvers();
  let messages = 0;
  const client = new Aex({ apiKey: "key", fetch: async (url, init) => {
    url=String(url);
    if (url.endsWith("/events") && init.method === "POST") {
      messages++;
      return Response.json({ id: "input", cursor: "accepted", type:"user.message", time:"2026-10-20T00:00:00Z", data:{} });
    }
    if (url.includes("/events?")) {
      reading.resolve();
      return new Promise((_, reject) => init.signal.addEventListener("abort", () => reject(init.signal.reason), { once: true }));
    }
    return Response.json({ id: "s", status: "idle" });
  } });
  const session = await client.sessions.get("s");
  const pending = assert.rejects(session.send("Extract", { output: { type: z.string() } }), { name: "AbortError" });
  await reading.promise;
  await client.close();
  await pending;
  await assert.rejects(session.send("Later"), { name: "AbortError" });
  assert.equal(messages, 1);
});

test("typed sends exclude submit and release ownership after validation", async () => {
  const validating = Promise.withResolvers();
  const release = Promise.withResolvers();
  const client = new Aex({ apiKey: "key", fetch: async (url, init) => {
    url=String(url);
    if(url.endsWith("/events") && init.method==="POST")return Response.json({id:"input",cursor:"accepted",type:"user.message",time:"2026-10-20T00:00:00Z",data:{}});
    if(url.includes("/events?"))return Response.json({events:[{id:"answer",cursor:"answer",input_id:"input",time:"2026-10-20T00:00:00Z",type:"assistant.message",data:{text:'"answer"'}},{id:"done",cursor:"done",input_id:"input",time:"2026-10-20T00:00:00Z",type:"session.status",data:{status:"idle"}}],next_cursor:"done"});
    return Response.json({ id: "s", status: "idle" });
  } });
  const session = await client.sessions.get("s");
  const pending = session.send("Extract", { output: { type: z.string().refine(async () => { validating.resolve(); await release.promise; return true; }) } });
  await validating.promise;
  await assert.rejects(session.submit("Overlap"), /exclusive sends/);
  release.resolve();
  assert.equal(await pending, "answer");
  assert.equal((await session.submit("Later")).id,"input");

  await client.close();
});

test("concurrent turn waits correlate outcomes and cancel without replaying accepted inputs", { timeout: 5000 }, async t => {
  const ready = Promise.withResolvers();
  const pending = new Map(), sent = [];
  const controllers = Array.from({ length: 32 }, () => new AbortController());
  t.after(() => controllers.forEach(controller => controller.abort()));
  let reads = 0, summaries = 0;
  const session = new AexSessionHandle({
    async send(id, input, signal) {
      signal.throwIfAborted();
      sent.push({ id, input });
      return { id: input.text, cursor: `accepted:${input.text}` };
    },
    history(id, after, limit, signal) {
      assert.equal(id, "session");
      assert.equal(limit, 1000);
      const input = after.slice("accepted:".length), result = Promise.withResolvers();
      const abort = () => result.reject(signal.reason);
      signal.addEventListener("abort", abort, { once: true });
      pending.set(input, result);
      if (++reads === controllers.length) ready.resolve();
      return result.promise.finally(() => {
        signal.removeEventListener("abort", abort);
        pending.delete(input);
      });
    },
    async get() { summaries++; return { id: "session", status: "idle" }; },
    async interrupt() { assert.fail("cancelling a wait must not replay or interrupt an accepted action"); },
  }, { id: "session", status: "idle" });
  const outcomes = controllers.map((controller, index) =>
    session.send(`input-${index}`, { signal: controller.signal, idempotencyKey: `once-${index}` })
      .then(value => ({ value }), error => ({ error })));
  await ready.promise;
  for (const [index, controller] of controllers.entries()) {
    if (index % 2 === 0) {
      controller.abort();
      continue;
    }
    const input = `input-${index}`;
    pending.get(input).resolve({ events: [
      { input_id: "unrelated", type: "session.error", data: { message: "other turn" } },
      { input_id: input, type: "assistant.message", data: { text: `answer-${index}` } },
      { input_id: input, type: "session.status", data: { status: "idle" } },
    ], next_cursor: `done:${input}` });
  }
  const results = await Promise.all(outcomes);
  for (const [index, result] of results.entries()) {
    if (index % 2 === 0) assert.equal(result.error?.name, "AbortError");
    else {
      assert.equal(result.value.input_id, `input-${index}`);
      assert.equal(result.value.output, `answer-${index}`);
      assert.equal(result.value.events.length, 2);
    }
  }
  assert.equal(pending.size, 0);
  assert.equal(reads, 32);
  assert.equal(summaries, 16);
  assert.deepEqual(sent.map(({ input }) => input.key), controllers.map((_, index) => `once-${index}`));
  assert.equal((await session.submit("after-drain", { signal: new AbortController().signal })).id, "after-drain");
  assert.equal(sent.length, 33);
});

test("retained successful outcomes survive pagination and later session termination", async t => {
  for (const status of ["closed", "interrupted", "failed"]) {
    await t.test(status, async () => {
      const cursors = [];
      let summaries = 0;
      const session = new AexSessionHandle({
        async history(id, after) {
          assert.equal(id, "session");
          cursors.push(after);
          if (!after) return {
            events: Array.from({ length: 1000 }, () => ({
              input_id: "another-input", type: "session.error", data: { message: "unrelated" },
            })),
            next_cursor: "older-page",
          };
          assert.equal(after, "older-page");
          return { events: [
            { input_id: "input", type: "assistant.message", data: { text: "retained answer" } },
            { input_id: "input", type: "session.status", data: { status: "idle" } },
          ], next_cursor: "done" };
        },
        async get() { summaries++; return { id: "session", status }; },
        async send() { assert.fail("outcome recovery must not submit an action"); },
      }, { id: "session", status });
      const result = await session.outcome("input");
      assert.equal(result.output, "retained answer");
      assert.equal(result.session.status, status);
      assert.equal(result.events.length, 2);
      assert.deepEqual(cursors, ["", "older-page"]);
      assert.equal(summaries, 1);
    });
  }
});

test("outcome catches completion between history and terminal session status", async () => {
  let completed = false, summaries = 0;
  const cursors = [];
  const session = new AexSessionHandle({
    async history(id, after) {
      cursors.push(after);
      return { events: completed ? [
        { input_id: "input", type: "assistant.message", data: { text: "raced answer" } },
        { input_id: "input", type: "session.status", data: { status: "idle" } },
      ] : [], next_cursor: completed ? "done" : "" };
    },
    async get() { completed = true; summaries++; return { id: "session", status: "closed" }; },
    async send() { assert.fail("catch-up must not replay accepted input"); },
  }, { id: "session", status: "running" });
  assert.equal((await session.outcome("input")).output, "raced answer");
  assert.deepEqual(cursors, ["", ""]);
  assert.equal(summaries, 2);
});

test("missing terminal evidence fails after one final catch-up", async () => {
  let histories = 0, summaries = 0;
  const session = new AexSessionHandle({
    async history() { histories++; return { events: [], next_cursor: "" }; },
    async get() { summaries++; return { id: "session", status: "closed" }; },
    async send() { assert.fail("missing evidence must not trigger resubmission"); },
  }, { id: "session", status: "closed" });
  await assert.rejects(session.outcome("input"), /turn outcome unavailable/);
  assert.equal(histories, 2);
  assert.equal(summaries, 1);
});

test("the final outcome catch-up remains cancellable", { timeout: 5000 }, async t => {
  const controller = new AbortController(), reading = Promise.withResolvers();
  t.after(() => controller.abort());
  let histories = 0;
  const session = new AexSessionHandle({
    async history(id, after, limit, signal) {
      if (++histories === 1) return { events: [], next_cursor: "" };
      return new Promise((resolve, reject) => {
        const abort = () => reject(signal.reason);
        signal.addEventListener("abort", abort, { once: true });
        reading.resolve();
        if (signal.aborted) abort();
      });
    },
    async get() { return { id: "session", status: "closed" }; },
    async send() { assert.fail("cancellation must not replay accepted input"); },
  }, { id: "session", status: "running" });
  const result = assert.rejects(session.outcome("input", { signal: controller.signal }), { name: "AbortError" });
  await reading.promise;
  controller.abort();
  await result;
  assert.equal(histories, 2);
});

test("a full history page without cursor progress fails instead of looping", async () => {
  const session = new AexSessionHandle({
    async history() { return {
      events: Array.from({ length: 1000 }, () => ({
        input_id: "another-input", type: "session.status", data: { status: "idle" },
      })),
      next_cursor: "stalled",
    }; },
    async get() { assert.fail("a stalled full page is not an authoritative status snapshot"); },
  }, { id: "session", status: "running" });
  await assert.rejects(session.outcome("input", { after: "stalled" }), /history did not advance/);
});

test("outcome rejects stalled short pages without replaying and permits later recovery", async t => {
  for (const stallFirst of [true, false]) {
    await t.test(stallFirst ? "first page" : "later page", async () => {
      const cursors = [];
      let recovered = false;
      const answer = { id: "answer", cursor: "first", input_id: "input",
        type: "assistant.message", time: "2026-10-20T00:00:00Z", data: { text: "answer" } };
      const done = { id: "done", cursor: "done", input_id: "input",
        type: "session.status", time: "2026-10-20T00:00:00Z", data: { status: "idle" } };
      const client = new Brain("http://127.0.0.1", "fixture", async (url, init) => {
        assert.equal(init.method ?? "GET", "GET", "outcome recovery must remain passive");
        const request = new URL(url);
        if (request.pathname === "/sessions/session/events") {
          assert.equal(request.searchParams.get("limit"), "1000");
          const after = request.searchParams.get("after") ?? "";
          cursors.push(after);
          // Bound the old loop independently of the progress assertion.
          if (recovered || cursors.length === 3) {
            return Response.json({ events: [answer, done], next_cursor: "done" });
          }
          return Response.json({ events: [answer], next_cursor: stallFirst ? after : "first" });
        }
        assert.equal(request.pathname, "/sessions/session");
        return Response.json({ id: "session", status: recovered ? "idle" : "running" });
      });
      try {
        const session = new AexSessionHandle(client, { id: "session", status: "running" });
        await assert.rejects(session.outcome("input"), /session history did not advance/);
        assert.deepEqual(cursors, stallFirst ? [""] : ["", "first"]);
        recovered = true;
        const result = await session.outcome("input");
        assert.equal(result.output, "answer");
        assert.deepEqual(result.events, [answer, done]);
        assert.equal(cursors.length, stallFirst ? 2 : 3);
      } finally { await client.dispose(); }
    });
  }
});

test("outcome permits empty-page waits and retained terminal evidence without cursor progress", async () => {
  let histories = 0, summaries = 0;
  const session = new AexSessionHandle({
    async history(id, after) {
      assert.equal(after, "accepted");
      histories++;
      return { events: histories === 1 ? [] : [
        { input_id: "input", type: "assistant.message", data: { text: "retained answer" } },
        { input_id: "input", type: "session.status", data: { status: "idle" } },
      ], next_cursor: "accepted" };
    },
    async get() { return { id: "session", status: ++summaries === 1 ? "running" : "idle" }; },
    async send() { assert.fail("outcome recovery must not submit an action"); },
  }, { id: "session", status: "running" });
  assert.equal((await session.outcome("input", { after: "accepted" })).output, "retained answer");
  assert.equal(histories, 2);
  assert.equal(summaries, 2);
});

test("transcript drains short pages in order and stops at an empty page", async t => {
  for (const empty of [false, true]) {
    await t.test(empty ? "empty history" : "multiple pages", async () => {
      const cursors = [];
      const records = ["first", "second"].map(id => ({
        id, cursor: id, type: "assistant.message", time: "2026-10-20T00:00:00Z", data: { text: id },
      }));
      const client = new Brain("http://127.0.0.1", "fixture", async (url, init) => {
        assert.equal(init.method ?? "GET", "GET", "transcript must remain a passive read");
        const request = new URL(url), after = request.searchParams.get("after") ?? "";
        assert.equal(request.pathname, "/sessions/session/events");
        assert.equal(request.searchParams.get("limit"), "1000");
        cursors.push(after);
        const index = after ? records.findIndex(event => event.cursor === after) + 1 : 0;
        const events = empty ? [] : records.slice(index, index + 1);
        return Response.json({ events, next_cursor: events.at(-1)?.cursor ?? after });
      });
      try {
        const session = new AexSessionHandle(client, { id: "session", status: "idle" });
        assert.deepEqual(await session.transcript(), empty ? [] : records);
        assert.deepEqual(cursors, empty ? [""] : ["", "first", "second"]);
      } finally { await client.dispose(); }
    });
  }
});

test("transcript rejects a non-advancing page without retrying or poisoning later reads", async t => {
  for (const stallFirst of [true, false]) {
    await t.test(stallFirst ? "first page" : "later page", async () => {
      const cursors = [];
      let stalled = true;
      const record = {
        id: "first", cursor: "first", type: "assistant.message",
        time: "2026-10-20T00:00:00Z", data: { text: "retained answer" },
      };
      const client = new Brain("http://127.0.0.1", "fixture", async (url, init) => {
        assert.equal(init.method ?? "GET", "GET", "pagination failure must not submit an action");
        const after = new URL(url).searchParams.get("after") ?? "";
        cursors.push(after);
        if (stalled) {
          // Stop the unchanged implementation deterministically instead of hanging the test.
          if (cursors.length === 3) return Response.json({ events: [], next_cursor: after });
          return Response.json({ events: [record], next_cursor: stallFirst || after ? after : "first" });
        }
        return Response.json({ events: after ? [] : [record], next_cursor: after || "first" });
      });
      try {
        const session = new AexSessionHandle(client, { id: "session", status: "idle" });
        await assert.rejects(session.transcript(), /history did not advance/);
        assert.deepEqual(cursors, stallFirst ? [""] : ["", "first"]);
        stalled = false;
        cursors.length = 0;
        assert.deepEqual(await session.transcript(), [record]);
        assert.deepEqual(cursors, ["", "first"]);
      } finally { await client.dispose(); }
    });
  }
});

for (const method of ["transcript", "outcome"]) {
  test(`${method} rejects cyclic history and permits a fresh traversal`, async t => {
    const cases = [
      ["nonadjacent cycle", ["one", "two", "one"]],
      ["empty cursor reset", ["one", ""]],
    ];
    if (method === "outcome") cases.push(["return to accepted cursor", ["one", "accepted"]]);
    for (const [name, next] of cases) {
      await t.test(name, async () => {
        const cursors = [];
        let recovered = false;
        const answer = { id: "answer", cursor: "one", input_id: "input",
          type: "assistant.message", time: "2026-10-20T00:00:00Z", data: { text: "retained answer" } };
        const done = { id: "done", cursor: "done", input_id: "input",
          type: "session.status", time: "2026-10-20T00:00:00Z", data: { status: "idle" } };
        const client = new Brain("http://127.0.0.1", "fixture", async (url, init) => {
          assert.equal(init.method ?? "GET", "GET", "history recovery must not replay an action");
          const request = new URL(url);
          if (request.pathname === "/sessions/session") return Response.json({ id: "session", status: recovered ? "idle" : "running" });
          assert.equal(request.pathname, "/sessions/session/events");
          const after = request.searchParams.get("after") ?? "";
          cursors.push(after);
          if (recovered) {
            return Response.json(method === "outcome" ? { events: [answer, done], next_cursor: "done" } :
              { events: after ? [] : [answer], next_cursor: after || "one" });
          }
          // Terminate the old loop independently of the progress assertion.
          if (cursors.length > next.length) {
            return Response.json({ events: method === "outcome" ? [answer, done] : [], next_cursor: "done" });
          }
          return Response.json({ events: [answer], next_cursor: next[cursors.length - 1] });
        });
        try {
          const session = new AexSessionHandle(client, { id: "session", status: "running" });
          const read = () => method === "transcript" ? session.transcript() : session.outcome("input", { after: "accepted" });
          await assert.rejects(read(), /session history did not advance/);
          assert.deepEqual(cursors, [method === "transcript" ? "" : "accepted", ...next.slice(0, -1)]);
          recovered = true;
          cursors.length = 0;
          const result = await read();
          assert.deepEqual(method === "transcript" ? result : result.events, method === "transcript" ? [answer] : [answer, done]);
          assert.deepEqual(cursors, method === "transcript" ? ["", "one"] : ["accepted"]);
        } finally { await client.dispose(); }
      });
    }
  });
}

test("outcome preserves empty waits and terminal evidence at an earlier cursor", async () => {
  const cursors = [];
  let summaries = 0;
  const session = new AexSessionHandle({
    async history(id, after) {
      cursors.push(after);
      if (cursors.length === 1) return {
        events: [{ input_id: "another-input", type: "assistant.message", data: { text: "unrelated" } }],
        next_cursor: "one",
      };
      if (cursors.length === 2) return { events: [], next_cursor: "one" };
      return { events: [
        { input_id: "input", type: "assistant.message", data: { text: "retained answer" } },
        { input_id: "input", type: "session.status", data: { status: "idle" } },
      ], next_cursor: "accepted" };
    },
    async get() { return { id: "session", status: ++summaries === 3 ? "idle" : "running" }; },
    async send() { assert.fail("outcome recovery must remain passive"); },
  }, { id: "session", status: "running" });
  const result = await session.outcome("input", { after: "accepted" });
  assert.equal(result.output, "retained answer");
  assert.equal(result.events.length, 2);
  assert.deepEqual(cursors, ["accepted", "one", "one"]);
  assert.equal(summaries, 3);
});
