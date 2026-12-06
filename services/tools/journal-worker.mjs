import { parentPort, workerData } from "node:worker_threads";
import { Journal } from "./common.mjs";

const journal = new Journal(workerData.directory);
const clock = new Int32Array(workerData.clock);
const expected = workerData.expected;
const value = expected === null
  ? { id: workerData.id, grant: "fixture", writer: workerData.index }
  : { ...expected, phase: "finished", result: { content: [{ type: "text", text: `writer-${workerData.index}` }] } };

parentPort.once("message", () => {
  const history = [];
  try {
    for (let i = 0; i < 8; i++) {
      const call = Atomics.add(clock, 0, 1) + 1;
      let exchanged = false, busy = false;
      try {
        exchanged = journal.compareExchange(workerData.id, expected, value);
      } catch (error) {
        if ((error.errcode & 255) !== 5) throw error;
        busy = true;
      }
      history.push({ call, return: Atomics.add(clock, 0, 1) + 1, exchanged, busy, value });
    }
  } finally {
    journal.close();
  }
  parentPort.postMessage(history);
  parentPort.close();
});
parentPort.postMessage("ready");
