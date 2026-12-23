import semver from "semver";

const repo = "rexzhao/layer-fs";
const releasesUrl = "https://github.com/" + repo + "/releases";

export function tagVersion(tag: string) {
  return semver.valid(tag.replace(/^V/, "v"));
}

// Match the installer's stable tag policy without changing CI tag parsing.
function updateVersion(tag: string) {
  const version = tagVersion(tag);
  return version && tag.replace(/^[vV]/, "") === version && !semver.prerelease(version)
    ? version : null;
}

type Release = {
  tag_name: string;
  draft: boolean;
  prerelease: boolean;
  assets: { name: string; state: string }[];
};

export async function checkForUpdate(
  current: string,
  signal: AbortSignal,
  latestRedirect: () => Promise<string>,
) {
  const response = await fetch("https://api.github.com/repos/" + repo + "/releases?per_page=100", {
    signal,
    credentials: "omit",
    cache: "no-cache",
  });
  // Shared networks can exhaust GitHub's anonymous REST quota.
  if (response.status === 403 || response.status === 429) {
    const url = await latestRedirect();
    if (url === releasesUrl) return null;
    const prefix = releasesUrl + "/tag/";
    if (!url.startsWith(prefix)) throw new Error("Unexpected release redirect");
    const tag = decodeURIComponent(url.slice(prefix.length));
    const version = updateVersion(tag);
    if (!version || !semver.gt(version, current)) return null;
    return { version, tag, url: prefix + encodeURIComponent(tag) };
  }
  if (!response.ok) throw new Error("GitHub HTTP " + response.status);

  const releases: Release[] = await response.json();
  let latest = null;
  for (const release of releases) {
    if (release.draft || release.prerelease) continue;
    const version = updateVersion(release.tag_name);
    if (!version || !semver.gt(version, latest?.version ?? current)) continue;
    if (!["dedupfs-gui.exe", "release.json", "release.json.sig"].every((name) =>
      release.assets.some((a) => a.name === name && a.state === "uploaded"))) continue;
    latest = {
      version,
      tag: release.tag_name,
      url: releasesUrl + "/tag/" + encodeURIComponent(release.tag_name),
    };
  }
  return latest;
}
