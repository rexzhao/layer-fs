import assert from "node:assert/strict";
import test from "node:test";
import { copyPercent, renameSelectionEnd, filterEntries, probeBranches, probePaths, rowHeight, visibleRange } from "../src/directory.ts";

test("copy progress uses overlay bytes, falls back to file count and waits for commit", () => {
  const mixed = { files: 100, overlay_bytes: 1024 };
  const current = { files: 1, overlay_bytes: 512 };
  assert.equal(copyPercent(mixed, current), 50);
  assert.equal(copyPercent(mixed, mixed), 99);
  assert.equal(copyPercent(mixed, null), null);
  assert.equal(copyPercent(null, current), null);
  assert.equal(copyPercent(mixed, { ...current, overlay_bytes: 1025 }), null);
  const packed = { files: 100, overlay_bytes: 0 };
  assert.equal(copyPercent(packed, current), null);
  assert.equal(copyPercent(packed, { files: 30, overlay_bytes: 0 }), 30);
  assert.equal(copyPercent({ ...packed, files: 0 }, packed), null);
});

test("rename selects the stem of files and the full name of folders and dotfiles", () => {
  for (const [name, is_dir, selected] of [
    ["game.tar.gz", false, "game.tar"], [".gitignore", false, ".gitignore"],
    ["README", false, "README"], ["测试😀.目录", true, "测试😀.目录"],
  ]) {
    assert.equal(name.slice(0, renameSelectionEnd({ name, is_dir })), selected);
  }
});

test("virtual list stays bounded and reaches the last row after resizing", () => {
  for (const height of [100, 600, 2160]) {
    const n = 100_000;
    for (const pos of [0, 0.5, 1]) {
      const top = Math.floor(pos * (n * rowHeight - height));
      const { start, end } = visibleRange(n, top, height);
      assert.ok(start >= 0 && end <= n && end - start <= Math.ceil(height / rowHeight) + 11);
      assert.ok(start * rowHeight <= top && end * rowHeight >= top + height);
    }
  }
  assert.deepEqual(visibleRange(0, 999999, 600), { start: 0, end: 0 });
  assert.deepEqual(visibleRange(1, 999999, 600), { start: 0, end: 1 });
});

test("offscreen branch search, negative caching and bounded batches", async () => {
  const items = Array.from({ length: 100 }, (_, i) =>
    ({ name: "Dir" + i, rel_path: String(i), vcs_candidate: i % 2 === 1 }));
  const known = new Map();
  assert.deepEqual(probePaths(items, 0, 4, known), ["1", "3"]);
  const batches = [];
  const detect = async paths => {
    batches.push(paths.length);
    return paths.map(p => p === "99" ? { kind: "svn", branch: "branches/Release" } : null);
  };
  await probeBranches(probePaths(items, 0, 100, known), detect, known, new AbortController().signal, () => {});
  assert.deepEqual(batches, [32, 18]);
  assert.deepEqual(probePaths(items, 0, 100, known), []);
  assert.deepEqual(filterEntries(items, "release", known), [items[99]]);
  assert.deepEqual(filterEntries(items, " DIR0 ", known), [items[0]]);
});

test("changing directory drops stale results and stops subsequent probes", async () => {
  const controller = new AbortController();
  const known = new Map();
  let calls = 0;
  await probeBranches(Array(100).fill("x"), async () => {
    calls++;
    controller.abort();
    return [{ branch: "stale" }];
  }, known, controller.signal, () => assert.fail("stale update"));
  assert.equal(calls, 1);
  assert.equal(known.size, 0);
});
