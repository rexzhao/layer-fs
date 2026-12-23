import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, verify } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { signRelease } from "../scripts/sign-release.mjs";

test("tag signing requires a pinned key and covers the exact Windows assets", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "dedup-release-"));
  t.after(() => rmSync(dir, { recursive: true }));
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const pin = publicKey.export({ format: "jwk" }).x;
  const pem = privateKey.export({ type: "pkcs8", format: "pem" });
  const args = [dir, "v1.2.3", "1.2.3"];
  for (const file of ["dedupfs.exe", "dedupfs-gui.exe"]) writeFileSync(join(dir, file), file);
  assert.throws(() => signRelease(...args, "", [pin]));
  assert.throws(() => signRelease(...args, pem, []));
  assert.throws(() => signRelease(...args, pem, ["wrong"]));
  signRelease(...args, pem, [pin]);
  const read = (name) => readFileSync(join(dir, name));
  const bytes = read("release.json");
  const sig = read("release.json.sig");
  assert.ok(verify(null, bytes, publicKey, sig));
  assert.ok(!verify(null, Buffer.concat([bytes, Buffer.from(" ")]), publicKey, sig));
  const manifest = JSON.parse(bytes);
  assert.equal(manifest.tag, args[1]);
  assert.equal(manifest.version, args[2]);
  for (const file of ["dedupfs.exe", "dedupfs-gui.exe"]) {
    const sha256 = createHash("sha256").update(file).digest("hex");
    assert.deepEqual(manifest.files[file], { size: file.length, sha256 });
    assert.ok(read("SHA256SUMS.txt").includes(sha256 + "  " + file + "\n"));
  }
});
