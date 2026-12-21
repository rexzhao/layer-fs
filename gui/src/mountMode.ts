import type { MountPrefs } from "./types";

export const modeNames = {
  disk: "本地磁盘",
  manager: "增强本地磁盘",
  net: "网络磁盘",
};
export type MountMode = keyof typeof modeNames;

export function modeOf(prefs: MountPrefs): MountMode {
  if (prefs.mountMode) return prefs.mountMode;
  // A UNC prefix or UNC mount point implicitly enabled Net in older releases.
  return prefs.net || prefs.uncPrefix?.trim() || /^(\\\\|\/\/)/.test(prefs.mountPoint) ? "net" : "disk";
}

export function withMode(prefs: MountPrefs, mode: MountMode): MountPrefs {
  return {
    ...prefs,
    net: mode === "net",
    mountMode: mode,
  };
}
