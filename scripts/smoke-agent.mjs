import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";

const dataDir = mkdtempSync(path.join(tmpdir(), "yuna-agent-smoke-"));
const agent = spawn(process.execPath, ["dist-agent/server.js"], {
  env: {
    ...process.env,
    YUNA_DATA_DIR: dataDir,
    YUNA_PORT: "0",
    YUNA_SUPERVISED: "1",
    YUNA_TOKEN: randomUUID(),
  },
  stdio: ["ignore", "pipe", "inherit"],
});
const lines = createInterface({ input: agent.stdout });
const closed = new Promise((resolve) => agent.once("close", resolve));

try {
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("The built helper did not signal readiness")), 15_000);
    lines.on("line", (line) => {
      if (line === "YUNA_SIDECAR_READY") resolve();
      else console.log(line);
    });
    agent.once("error", reject);
    agent.once("exit", (code, signal) => reject(new Error("Helper exited before readiness: " + (code ?? signal))));
    closed.then(() => clearTimeout(timer));
  });
  if (!existsSync(path.join(dataDir, "yuna.db"))) {
    throw new Error("The built helper did not create its database");
  }
  console.log("Built helper started and initialized its database");
} finally {
  agent.kill();
  await closed;
  rmSync(dataDir, { recursive: true, force: true });
}
