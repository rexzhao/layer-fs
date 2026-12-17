import { spawnSync } from "node:child_process";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const tauriBin = require.resolve("@tauri-apps/cli/tauri.js");
const tauriDir = path.resolve(__dirname, "../../crates/fs-dedup-gui");

const res = spawnSync(process.execPath, [tauriBin, ...process.argv.slice(2)], {
  cwd: tauriDir,
  stdio: "inherit",
});

process.exit(res.status ?? 1);
