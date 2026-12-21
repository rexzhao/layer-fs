import assert from "node:assert/strict";
import test from "node:test";
import { modeOf, withMode } from "../src/mountMode.ts";

test("legacy Net, UNC and Disk preferences keep their effective modes", () => {
  assert.equal(modeOf({ net: true }), "net");
  assert.equal(modeOf({ net: false, uncPrefix: "\\test\\share" }), "net");
  assert.equal(modeOf({ net: false, mountPoint: "\\\\test\\share" }), "net");
  assert.equal(modeOf({ net: false, uncPrefix: " " }), "disk");
});

test("a mode switch cannot send mutually exclusive flags", () => {
  const net = { net: true, uncPrefix: "\\test\\share", fastRead: true, mountPoint: "R:" };
  const local = withMode(net, "manager");
  assert.equal(modeOf(local), "manager");
  assert.equal(local.net, false);
  assert.equal(local.uncPrefix, net.uncPrefix);
  assert.equal(local.fastRead, true);
  assert.equal(local.mountPoint, net.mountPoint);
  assert.equal(modeOf(withMode(local, "disk")), "disk");
  assert.equal(modeOf(withMode(local, "net")), "net");
});
