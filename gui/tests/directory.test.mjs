import assert from "node:assert/strict";
import test from "node:test";
import { formatDuration, copyMeters, deleteMeter, remainingSeconds, operationSpeedometer, renameSelectionEnd, filterEntries, probeBranches, probePaths, rowHeight, visibleRange } from "../src/directory.ts";

test("only nodes drive progress and wait for commit", () => {
  const mixed = { files: 90, dirs: 9, root_is_dir: true, overlay_bytes: 1024 };
  const current = { files: 23, dirs: 2, overlay_bytes: 512 };
  const meters = copyMeters(mixed, current);
  assert.deepEqual(meters.nodes, { done: 25, total: 100, percent: 25 });
  assert.deepEqual(meters.overlay, { done: 512, total: 1024 });
  const end = copyMeters(mixed, { files: 90, dirs: 10, overlay_bytes: 1024 });
  assert.equal(end.nodes.percent, 99);
  assert.equal(end.overlay.done, 1024);
  assert.equal(copyMeters(null, current).nodes.total, null);
  assert.deepEqual(copyMeters(mixed, { ...current, overlay_bytes: 1025 }).overlay, { done: 1025, total: null });
  assert.equal(copyMeters(mixed, { ...current, files: 99 }).nodes.percent, null);
});

test("overlay can reach its byte estimate while node counts keep advancing", () => {
  const big = 384 * 1024 * 1024;
  const summary = { files: 10003, dirs: 100, root_is_dir: true, overlay_bytes: big };
  const progress = { files: 2000, dirs: 21, overlay_bytes: big };
  const first = copyMeters(summary, progress);
  const later = copyMeters(summary, { ...progress, files: 9000 });
  assert.ok(first.nodes.percent < later.nodes.percent);
  assert.deepEqual(first.overlay, { done: big, total: big });
  assert.deepEqual(later.overlay, first.overlay);
  const pending = copyMeters({ ...summary, overlay_bytes: big + 4 }, progress);
  assert.equal(pending.overlay.total - pending.overlay.done, 4);
});

test("copy rate follows recent node counts, including idle seconds", () => {
  const rate = operationSpeedometer();
  assert.equal(rate(1, 100), 100);
  assert.equal(rate(3, 120), 40);
  assert.equal(rate(6, 150), 10);
  assert.equal(rate(11, 150), 0);
  assert.equal(operationSpeedometer()(1.5, 30), 20);
  assert.equal(formatDuration(3661.9), "01:01:01");
  assert.equal(formatDuration(0), "00:00:00");
});

test("ETA rounds up and hides missing or stale estimates", () => {
  assert.equal(remainingSeconds(25, 100, 10), 8);
  assert.equal(remainingSeconds(25, null, 10), null);
  assert.equal(remainingSeconds(25, 100, 0), null);
  assert.equal(remainingSeconds(100, 100, 10), null);
  assert.equal(remainingSeconds(101, 100, 10), null);
});

test("delete counts only the current phase and never invents legacy progress", () => {
  const summary = { files: 90, dirs: 9, root_is_dir: true };
  const scan = { phase: "scan", done: 25, total: 0 };
  assert.equal(deleteMeter(summary, null).meter, null);
  assert.equal(deleteMeter(summary, scan).meter.percent, 25);
  assert.equal(deleteMeter(null, scan).meter.percent, null);
  assert.equal(deleteMeter(summary, { ...scan, done: 101 }).meter.percent, null);
  assert.equal(deleteMeter(summary, { ...scan, total: 50 }).meter.percent, 50);
  const chunks = deleteMeter(summary, { phase: "chunks", done: 1, total: 4 });
  assert.equal(chunks.unit, "块");
  assert.deepEqual(chunks.meter, { done: 1, total: 4, percent: 25 });
  for (const phase of ["commit", "legacy"]) {
    assert.equal(deleteMeter(summary, { phase, done: 0, total: 0 }).meter, null);
  }
});

test("count directory nodes, single files and old file-only daemons correctly", () => {
  const tree = { files: 0, dirs: 3, root_is_dir: true, overlay_bytes: 0 };
  const dirs = copyMeters(tree, { files: 0, dirs: 2, overlay_bytes: 0 });
  assert.equal(dirs.nodes.percent, 50);
  assert.equal(dirs.overlay, null);
  const file = { files: 1, dirs: 0, root_is_dir: false, overlay_bytes: 0 };
  assert.equal(copyMeters(file, file).nodes.total, 1);
  const old = copyMeters({ ...tree, files: 10 }, { files: 3, dirs: null, overlay_bytes: 0 });
  assert.equal(old.nodes.percent, 30);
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
