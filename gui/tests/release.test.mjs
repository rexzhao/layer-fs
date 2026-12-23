import assert from "node:assert/strict";
import test from "node:test";
import { checkForUpdate, tagVersion } from "../src/release.ts";

function release(tag_name, overrides = {}) {
  return { tag_name, draft: false, prerelease: false,
    assets: ["dedupfs-gui.exe", "release.json", "release.json.sig"].map((name) => ({ name, state: "uploaded" })),
    ...overrides };
}

function check(t, current, data) {
  t.mock.method(globalThis, "fetch", async () => Response.json(data));
  return checkForUpdate(current, AbortSignal.timeout(1000));
}

test("tag normalization and prerelease versions", () => {
  assert.equal(tagVersion("v1.10.0"), "1.10.0");
  assert.equal(tagVersion("2.0.0-rc.1"), "2.0.0-rc.1");
  assert.equal(tagVersion("nightly"), null);
});

test("select the highest newer stable Windows GUI regardless of publication order", async (t) => {
  const update = await check(t, "1.9.9", [
    release("v1.10.0"), release("v1.9.0"), release("v1.10.1"), release("2.0.0-rc.1"),
    release("v3.0.0", { draft: true }), release("v4.0.0", { prerelease: true }),
    release("v5.0.0", { assets: [{ name: "dedupfs-gui.exe", state: "uploaded" }] }), release("nightly"),
  ]);
  assert.deepEqual(update, {
    version: "1.10.1",
    tag: "v1.10.1",
    url: "https://github.com/rexzhao/layer-fs/releases/tag/v1.10.1",
  });
});

test("only offer tags that the installer accepts verbatim", async (t) => {
  const next = await check(t, "1.0.0", [
    release("v4.0.0+build"), release(" 3.0.0 "), release("V2.0.0"),
  ]);
  assert.equal(next.tag, "V2.0.0");
});

test("no published release", async (t) => {
  assert.equal(await check(t, "1.0.0", []), null);
});

test("no duplicate or downgrade", async (t) => {
  assert.equal(await check(t, "2.0.0", [release("v2.0.0"), release("1.0.9")]), null);
});

test("stable supersedes the matching prerelease", async (t) => {
  assert.equal((await check(t, "2.0.0-rc.1", [release("v2.0.0")])).version, "2.0.0");
});

test("API failures are not reported as up to date", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response(null, { status: 500 }));
  await assert.rejects(checkForUpdate("1.0.0", AbortSignal.timeout(1000)), /500/);
});

test("rate limits fall back to the official latest release redirect", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response(null, { status: 403 }));
  const url = "https://github.com/rexzhao/layer-fs/releases";
  const fallback = (target) => checkForUpdate("1.0.0", AbortSignal.timeout(1000), async () => target);
  assert.equal(await fallback(url), null);
  const update = await fallback(url + "/tag/v1.1.0");
  assert.equal(update.version, "1.1.0");
  assert.equal(update.tag, "v1.1.0");
  assert.equal(await fallback(url + "/tag/v1.0.0"), null);
  await assert.rejects(fallback("https://example.org/tag/v1.1.0"));
});
