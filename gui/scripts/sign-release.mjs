import { createHash, createPrivateKey, createPublicKey, sign, verify } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { join } from "node:path";

export function signRelease(directory, tag, version, pem, trustedKeys) {
  if (!pem || !tag || !version || !Array.isArray(trustedKeys) || !trustedKeys.length) {
    throw new Error("Missing release signing key, trust list, tag or version");
  }
  const key = createPrivateKey(pem);
  const pub = createPublicKey(key);
  if (key.asymmetricKeyType !== "ed25519" ||
      !trustedKeys.includes(pub.export({ format: "jwk" }).x)) {
    throw new Error("Signing key does not match the GUI trust list");
  }
  const files = {};
  let sums = "";
  for (const name of ["dedupfs.exe", "dedupfs-gui.exe"]) {
    const bytes = readFileSync(join(directory, name));
    if (!bytes.length) throw new Error("Empty release asset");
    const sha256 = createHash("sha256").update(bytes).digest("hex");
    files[name] = { size: bytes.length, sha256 };
    sums += sha256 + "  " + name + "\n";
  }
  const body = Buffer.from(JSON.stringify({
    schema: 1, repo: "rexzhao/layer-fs", platform: "windows-x64", tag, version, files,
  }) + "\n");
  const signature = sign(null, body, key);
  if (!verify(null, body, pub, signature)) throw new Error("Release signature self-check failed");
  writeFileSync(join(directory, "release.json"), body);
  writeFileSync(join(directory, "release.json.sig"), signature);
  // Older installed GUIs still check this file.
  writeFileSync(join(directory, "SHA256SUMS.txt"), sums);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const keys = new URL("../../crates/fs-dedup-gui/release-keys.json", import.meta.url);
  signRelease(process.argv[2], process.env.GITHUB_REF_NAME, process.env.DEDUPFS_VERSION,
    process.env.DEDUPFS_SIGNING_KEY, JSON.parse(readFileSync(keys, "utf8")));
}
