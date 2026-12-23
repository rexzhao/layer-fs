import { appendFileSync } from "node:fs";
import semver from "semver";
import { tagVersion } from "../src/release.ts";

const tag = process.env.GITHUB_REF_NAME;
const version = tagVersion(tag) ?? "0.0.0-tag." + process.env.GITHUB_RUN_NUMBER;
const prerelease = semver.prerelease(version) !== null;
appendFileSync(process.env.GITHUB_ENV, [
  "TAURI_CONFIG=" + JSON.stringify({ version }),
  "DEDUPFS_VERSION=" + version,
  "",
].join("\n"));
appendFileSync(process.env.GITHUB_OUTPUT, "prerelease=" + prerelease + "\nversion=" + version + "\n");
console.log("Windows x64 build", tag, version, { prerelease });
