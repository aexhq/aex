import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { Worker } from "node:worker_threads";
import { Journal } from "./common.mjs";

// For a one-shot CAS, all completed mismatches must admit a point after the
// sole winner. SQLITE_BUSY is a visible failed transaction, not a successful claim.
function oneShotWitness(history) {
  const winners = history.filter((op) => op.exchanged);
  if (winners.length !== 1) return null;
  const winner = winners[0];
  if (history.some((op) => !op.busy && !op.exchanged && op.return < winner.call)) return null;
  return winner;
}

test("one-shot CAS oracle rejects double winners and impossible real-time ordering", () => {
  const winner = { call: 2, return: 5, exchanged: true };
  assert.equal(oneShotWitness([winner, { call: 1, return: 4, exchanged: false }]), winner);
  assert.equal(oneShotWitness([winner, { call: 1, return: 3, busy: true }]), winner);
  assert.equal(oneShotWitness([winner, { call: 3, return: 4, exchanged: true }]), null);
  assert.equal(oneShotWitness([{ ...winner, call: 3 }, { call: 1, return: 2, exchanged: false }]), null);
});

for (const mode of ["claim", "first-result"]) {
  test(`independent SQLite connections linearize ${mode} contention and retain the winner on reopen`, { timeout: 15_000 }, async (t) => {
    const directory = await mkdtemp(join(tmpdir(), "aex-journal-concurrency-"));
    const workers = [];
    let journal;
    t.after(async () => {
      await Promise.all(workers.map((worker) => worker.terminate()));
      journal?.close();
      await rm(directory, { recursive: true, force: true });
    });
    journal = new Journal(directory);
    const id = "application:fixture:call";
    const expected = mode === "claim" ? null : { id, grant: "fixture", verifier: "generation", phase: "dispatched" };
    if (expected) journal.set(id, expected);
    const clock = new SharedArrayBuffer(Int32Array.BYTES_PER_ELEMENT);
    for (let index = 0; index < 4; index++) {
      const worker = new Worker(new URL("./journal-worker.mjs", import.meta.url), {
        workerData: { directory, id, expected, index, clock },
      });
      workers.push(worker);
      assert.deepEqual(await once(worker, "message"), ["ready"]);
    }
    const replies = workers.map((worker) => once(worker, "message"));
    for (const worker of workers) worker.postMessage("start");
    const history = (await Promise.all(replies)).flatMap(([operations]) => operations);
    assert.equal(history.length, 32);
    const witness = oneShotWitness(history);
    assert.ok(witness, `non-linearizable CAS history: ${JSON.stringify(history)}`);
    assert.deepEqual(journal.get(id), witness.value);
    journal.close();
    journal = undefined;
    journal = new Journal(directory);
    assert.deepEqual(journal.get(id), witness.value);
    assert.equal(journal.compareExchange(id, expected, { ...witness.value, unexpected: true }), false);
  });
}
