import { parentPort, workerData } from "node:worker_threads";

import { Client } from "../dist/index.js";

if (parentPort === null) {
  throw new Error("worker fixture requires a parent message port");
}

const client = await Client.open(
  {
    database: { url: `sqlite://${workerData.databasePath}?mode=rwc`, poolSize: 2 },
    storage: { kind: "memory" },
    migrate: true,
  },
  workerData.workspace,
  "agent:node/worker",
);

let content;
try {
  await client.write("/worker.txt", Buffer.from("worker"));
  content = (await client.read("/worker.txt")).data.toString("utf8");
} finally {
  await client.close();
}
parentPort.postMessage({ content, closed: true });
