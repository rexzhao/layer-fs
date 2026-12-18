import assert from "node:assert/strict";
import test from "node:test";
import { fsckStatus } from "../src/fsck.ts";

const clean = { missing_chunks: 0, corrupt_chunks: 0, mismatched_refcounts: 0,
  orphan_chunks: 0, pack_accounting_diffs: 0, fixed: false };

test("metadata drift never produces a green FSCK result", () => {
  assert.equal(fsckStatus(clean), "正常");
  for (const key of ["mismatched_refcounts", "orphan_chunks", "pack_accounting_diffs"]) {
    const drift = { ...clean, [key]: 1 };
    assert.equal(fsckStatus(drift), "需要维护");
    const repaired = { ...drift, fixed: true };
    assert.equal(fsckStatus(repaired), "修复后尚未完成复查");
    assert.equal(fsckStatus(repaired, drift), "需要维护");
    assert.equal(fsckStatus(repaired, clean), "正常");
  }
});

test("metadata recheck does not hide missing or corrupt payloads", () => {
  for (const key of ["missing_chunks", "corrupt_chunks"]) {
    const damaged = { ...clean, [key]: 1, fixed: true };
    assert.equal(fsckStatus(damaged, clean), "数据异常");
    assert.equal(fsckStatus(clean, damaged), "数据异常");
  }
});
