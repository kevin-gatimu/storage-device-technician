#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const env = { ...process.env };
if (!env.TAURI_SIGNING_PRIVATE_KEY) {
  const defaultKey = path.join(os.homedir(), ".tauri", "storage-device-technician.key");
  if (fs.existsSync(defaultKey)) {
    env.TAURI_SIGNING_PRIVATE_KEY = defaultKey;
  }
}

const result = spawnSync("pnpm", ["tauri", "build", ...process.argv.slice(2)], {
  stdio: "inherit",
  shell: true,
  env,
});
process.exit(result.status ?? 1);
