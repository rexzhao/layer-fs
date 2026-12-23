# dedupfs

A streamlined **multi-workspace, deduplicating WinFsp filesystem** for large repositories
(Unity/Unreal/LFS-heavy game workspaces), backed by a content-addressed chunk store.

## Architecture

- **`crates/fs-dedup` (binary `dedupfs`)** — the store, the mount, and the CLI:
  - **Chunk store**: variable-size chunking, BLAKE3 hashing, `zstd1`/`lz4`/`none` codecs
    (8 KiB incompressibility probe, automatic fallback to raw), sealed ~128 MiB packs with
    per-chunk extents, pack pinning, dead-byte accounting.
  - **Metadata**: a single SQLite database (`meta.v2.sqlite`) holding inodes, dentries,
    manifests, packs and workspace records; WAL checkpoints and dirty-metadata flushes run
    on a dedicated maintenance thread so long sweeps never starve foreground writes.
  - **Workspaces**: `main` plus arbitrary named workspaces; `clone` shares chunk manifests
    instead of copying bytes, `cp` is a store-internal zero-copy copy.
  - **Mount**: WinFsp adapter driven through `fs-winfsp`, 16 dispatcher threads, true parallel
    positional I/O on `FILE_FLAG_OVERLAPPED` handles, bounded RAM via byte-budgeted streaming.
  - **Background dedup**: every `--dedup-interval` seconds, idle (> `--dedup-idle`) overlay
    files are re-chunked and moved into shared packs, reclaiming overlay bytes.
- **`crates/fs-winfsp`** — native WinFsp filesystem callbacks, NTSTATUS mapping, handle and
  delete-on-close semantics, kernel share-mode enforcement, directory buffers, mount
  admission control.
- **`crates/fs-windows`** — Win32 FFI layer: FILETIME conversion, file identity, volume info.
- **`crates/fs-semantics`** — OS-independent filesystem semantics (dispositions, share modes,
  path rules) shared by the crates above.
- **`upstream/crates/layerfs-win32-host`** — minimal safe Win32 host primitives
  (sparse-file marking, volume capacity) used by the pack writer.

## Requirements

- Windows 10 / 11 x64
- [WinFsp](https://winfsp.dev/) 2.x (`C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll`)
- Rust 1.85+

## Build

```powershell
cargo build --release -p fs-dedup
# Binary: target\release\dedupfs.exe
```

## Windows releases and updates

Only pushing a new tag runs Windows CI. Branch pushes and pull requests skip it.
Use a version tag such as `v1.2.3` for a stable release or `v1.2.3-rc.1` for
a prerelease. Non-version tags also produce a prerelease, with the fallback
binary version `0.0.0-tag.<run number>`. After testing, CI signs a Windows x64
manifest and publishes `dedupfs-gui.exe`, `dedupfs.exe`, `release.json`,
`release.json.sig` and the legacy `SHA256SUMS.txt` on
[GitHub Releases](https://github.com/rexzhao/layer-fs/releases).

The GUI embeds trusted Ed25519 public keys from
`crates/fs-dedup-gui/release-keys.json` (JWK `x` values, base64url without
padding). GitHub Actions holds the matching PKCS#8 PEM in the
`release-signing` environment secret `DEDUPFS_SIGNING_KEY`. Only the
signing step receives it. A missing key or a key outside the trust list
blocks publication. Keep the environment restricted to protected tags.
Only tag reviewed commits, including the workflow and the signing script.

For rotation, first ship a build trusting both public keys, signed with
the previous key. Allow clients to upgrade before switching signers.
Clients without the new pin need a trusted manual upgrade after rotation.

The GUI checks at startup, every 12 hours and on manual request. It uses
the latest release redirect if GitHub rate-limits the REST API. Installation
requires a newer stable version and an Ed25519 signature over the exact
manifest bytes. The signed repository, platform, tag, version, GUI size
and SHA-256 must match. Older clients still rely on `SHA256SUMS.txt` for the
first upgrade. Verify the first trusted build independently.
The running GUI waits up to 60 seconds for the new GUI to confirm startup
before exiting. On failure it attempts to restore the previous executable
and reports the error. A backup in use can remain beside the executable.
Existing mounts keep their original binary until remounted.

### Start and mount at Windows sign-in

In **设置与规则**, check **登录时自动挂载此库** for each desired store and
click **保存设置**. The first selected store enables background startup for the
current Windows user. Clearing or removing the last selected store disables it.
There is no separate startup switch. The login worker opens no main window,
including when invoked by an older login task. Saved mount options are reused.

The GUI registers a least-privilege logon task with no added delay. If task
registration is refused, the GUI can use the current user's Run entry, which
Windows may delay. Keep the executable at the registered path. These options
apply at interactive sign-in. Manual launches and update restarts leave
mounts alone.

The worker starts independent stores in parallel without waiting for WebView2.
It waits up to 30 seconds for missing store configuration or the WinFsp DLL.
Existing mounts and occupied locations are skipped. Mount Manager still needs
same-account UAC approval. Use ordinary disk or network mode for unattended
mounts. See **上次自动挂载结果** or `%LOCALAPPDATA%\dedupfs-gui\startup.log`
for the last run.

## Quick start

```powershell
# Create a store (defaults: zstd1 codec, 128 MiB packs, Unity-aware excludes)
dedupfs init F:\my-store --unity-preset

# Import an existing tree into workspace `main`
dedupfs --store F:\my-store import D:\proj\game

# Mount it, with periodic background dedup
dedupfs --store F:\my-store mount main Z: --cache 256M --dedup-interval 60 --dedup-idle 30

# ... edit files on Z: ...

dedupfs umount Z:
```

## Store upgrade

New stores use v2. Close all v1 clients before running `dedupfs migrate <store> --dry-run`.
Use `--to <new-dir>` to keep an independent v1 store. In-place rollback expires on
the first writable open. See the [upgrade and recovery guide](docs/store-v2.md).

## Commands

```
STORE DISCOVERY (except init and migrate):
  1. `--store <dir>` (anywhere on the command line)
  2. Current directory or nearest ancestor store
  3. `DEDUPFS_STORE` environment variable

dedupfs init [dir] [--codec zstd1|lz4|none] [--pack-size 128M] [--exclude <pat>] [--no-dedup <pat>] [--unity-preset]
dedupfs migrate <store> [--dry-run | --to <new-dir> | --status | --rollback]
dedupfs config [--add-exclude <pat>] [--rm-exclude <pat>] [--add-no-dedup <pat>] [--rm-no-dedup <pat>] [--unity-preset]
dedupfs import <source_dir> [target_path] [--name <ws>] [--to <target_path>] [--update] [--exclude <pat>] [--threads N]
dedupfs cp <src> <dst> [--ws <name>] [--into] [-k] [--allow-self]   (store-internal zero-copy)
dedupfs create <ws>
dedupfs clone [src_ws] <new_ws>
dedupfs rm <ws>
dedupfs list
dedupfs stats [--rebuild]
dedupfs cache [--pid N] clear | trim-handles | resize <size>
dedupfs dedup [ws] [--idle 0]
dedupfs gc [--threshold 30]
dedupfs scrub [--status | [--restart] [--batches N]]
dedupfs fsck [--fix] [--verify-packs] [--verify-stats]
dedupfs mount [ws] <mount_point> [-d|--daemon] [--net | --mount-manager] [--unc \\server\share]
               [--cache 256M] [--dedup-interval 60] [--dedup-idle 30]
               [--meta-mode sqlite|resident] [--auto-gc | --no-auto-gc]
               [--info-timeout 5000|infinite] [--fast-read] [--post-cleanup-modified-only]
dedupfs mounts
dedupfs umount <mount_point> [--force]
```

### Managed file hard links (Windows)

Use these commands on workspace-relative paths. Close all mounts and writers
for this store before editing links. The first link requires explicit approval
of the SQLite upgrade. Try it on a separate store first.

```powershell
dedupfs --store F:\my-store link --upgrade Assets\config.json Shared\config.json
dedupfs --store F:\my-store link Assets\config.json Third.json
dedupfs --store F:\my-store links Shared\config.json
dedupfs --store F:\my-store links --all
dedupfs --store F:\my-store unlink Third.json
```

- `--ws <name>` selects one workspace (default `main`). Only regular files
  qualify. The destination parent must exist and the new name must be free.
  `links` prints the inode ID and stored path of each name.
- All names share data and attributes. In-place writes and truncation are
  visible when opening another name. Replacing a name with a temporary file
  breaks that name away from the group. Renaming a name keeps it linked.
  **`unlink` deletes a name, including the last one.** Open file objects
  retain the data until their final close. Unreferenced pack space is
  reclaimed through the usual GC process.
- `clone` preserves link groups inside the independent clone. `cp` creates
  independent files. Import treats host files as separate names. Changed
  entries in `import --update` split away from other names.
- Files appear as regular files. Use the CLI for link management. WinFsp
  does not expose native hard-link creation or accurate Windows link counts.
  Its caches and locks are per name. An upgraded store therefore permits one
  mount at a time, overrides kernel info timeout to zero and keeps Cleanup
  enabled even with `--fast-read`. While one name has live file objects
  (including mappings), opening another name returns a sharing violation,
  even for readers. Close the first before switching names.

`link --upgrade` verifies the namespace and commits the first link and SQLite
user_version 3 together. The v2 container, database filename, packs and
overlay layout stay unchanged. Earlier clients reject the database. To restore
v2 compatibility, first keep only one name per file in **every** workspace.
With all mounts stopped, run `dedupfs --store F:\my-store links --downgrade`.
This refuses to discard any shared names.

### Windows symbolic links and junctions

Both SQLite and resident mounts support file and directory symlinks and directory
junctions. For example, in Command Prompt on a mounted workspace containing
`Assets\hello.txt`, run `mklink greeting.txt Assets\hello.txt` or
`mklink /D Shared Assets`. Use `mklink /J` for a directory junction.
Hard links and other reparse tags are outside this feature.

`import` (including `--update`) preserves links encountered inside a Windows
source tree. `cp` and `clone` copy the link itself. Relative targets resolve
from the new parent. Absolute targets retain their original paths and may point
outside the workspace. Review links before opening untrusted projects. Deleting
a link leaves its target intact. `fsck` checks the stored link data without
following targets, so dangling links are allowed.

Windows can return error 1005 when tools request the final DOS path on
an ordinary WinFsp disk. For SVN and imports from another mounted workspace,
try `--net`. SVN client behavior also matters.
In local tests with SVN 1.14.0 on Windows, a committed file symlink checked
out as a plain file containing `link <target>`. Committing a directory
symlink or adding a junction failed. Keep shared directory links outside
SVN version control.

The first writable open adds an `inode_reparse` table and triggers to v2.
No pack rewrite or format migration is required. Once a store contains links,
use link-aware clients for all writes. Older versions cannot preserve links
during operations such as copying a workspace.

### Renaming a file or directory

In **虚拟盘与目录**, click the pencil or focus a row and press **F2**.
Press **Enter** to confirm or **Esc** to cancel. Enter a single name in the
same directory. Existing targets are never replaced. Mounted stores use a
Windows handle so sharing restrictions apply. Offline renames require an
exclusive store writer lock. Neither operation walks the renamed subtree or
rewrites packs. See the [P13 measurements](docs/perf-results/p13-rename.md).

### Choosing a Windows mount mode

Use the arrow **to the right of the mount button** in the GUI to select
本地磁盘 (Disk), 增强本地磁盘 (Mount Manager) or 网络磁盘 (Net). The button
shows the selected action. Click it to save the choice for this store and
start mounting. Existing settings keep their previous mode. A custom UNC
prefix is used only in Net mode.

For Git LFS and pnpm on a local volume, try Mount Manager with WinFsp 2.2.
Use a free drive letter or a new directory under an existing, writable
local parent. For example, to mount and later unmount a workspace:

```powershell
dedupfs --store F:\my-store mount main R: --mount-manager --daemon
dedupfs umount R:
```

Use a normal path such as `R:` or `F:\work\new-directory`. Device paths,
UNC paths, `--net` and `--unc` are incompatible with this mode. Start the
GUI or CLI normally. Approve UAC for the same account and a trusted executable.
Only the helper registering and removing the mount needs elevation. Drive
letters are globally visible. The mounted files and control pipe grant
access to the mounting account and SYSTEM. No v2 migration is needed.

On Mount Manager volumes, the mounting user's `$RECYCLE.BIN\<SID>` directory
reports a Shell-compatible security descriptor when queried by handle.
Access checks still use the private mount ACL. If an older build reports a
corrupt Recycle Bin, decline the prompt and remount with the updated build
before considering any deletion. See the [P14 tests and limits](docs/perf-results/p14-recycle.md).

For CommonJS on either disk mode, keep the entry script and modules in a
subdirectory such as `R:\app`. On Node.js 25.2.1 and WinFsp 2.2, relative
`require()` at the drive root can report `MODULE_NOT_FOUND` even when
direct reads succeed. A Mount Manager directory mount passed the
[root lookup and pnpm tests](docs/perf-results/p8-f3.md). Net also passed
the [root lookup test](docs/perf-results/p8-e44-e55a.md).

### Online empty-pack collection (Windows)

Resident mounts enable automatic collection by default. SQLite mounts keep it
off by default so multiple workspaces can still be mounted. Use `--auto-gc` or
`--no-auto-gc` to override the default. Enabling collection requires exclusive
writer access to the entire store. In the GUI, change **自动回收空 Pack** in
advanced mount settings for the next mount. This uses the existing v2 format.

Every 60 seconds the mount checks pack metadata, even with `--dedup-interval 0`.
Only sealed, fully accounted packs with no chunk rows qualify. The highest pack
ID is retained to prevent ID reuse. After two matching checks and completion of
earlier reads, a batch can remove up to four packs totaling at most 512 MiB.
Busy mounts may defer a check. `dedupfs stats` estimates eligible space.
`dedupfs mounts` reports pending and reclaimed bytes for the current session
under `runtime.maintenance.auto_gc`.

For partially live packs, oversized packs or orphan files left by interrupted
deletion, unmount and use `dedupfs gc`. See the [P9 validation report](docs/perf-results/p9.md).

`dedupfs stats` and **空间与维护 → 刷新统计** also group partially dead,
sealed packs by dead bytes divided by total pack size. The estimate covers
packs with consistent accounting, at least 90% dead space and at most 16 MiB
of live records each. It shows the total and the single largest potential
recovery. It reads pack metadata only. Offline GC still uses its own
`--threshold` and verifies records before moving them. A mismatch between
a live record's codec and its database entry causes GC to skip that pack.
Use `fsck --verify-packs` to check for these mismatches.

### Incremental Pack verification on Windows

`dedupfs --store <dir> scrub` starts or resumes one pass, even during a
resident mount. By default it checks one batch and exits. Use `--batches 10`
for up to ten batches, `--status` to read saved progress, or `--restart` to
start over with the current highest chunk ID. Newly appended IDs above
the saved upper bound wait for the next pass. The IDs may have gaps.
A completed pass stays complete until explicitly restarted.

Each batch selects up to 256 rows and budgets 4 MiB of decoded data plus
headers. Suspect records get one additional check against the current
location under the Pack lock. A busy lock or transient I/O error stops the
batch without advancing the checkpoint. Confirmed errors are counted,
the latest error is retained, and the CLI exits with a nonzero status.
There is no repair or automatic scheduling. Use `fsck --verify-packs`
for the full reference and chunk audit.

Only `scrub` creates `scrub.lock` and `scrub-progress.json` in the store.
It publishes a checkpoint by syncing and renaming a temporary file after
each batch. An interruption can cause the current batch to run again.
Use `--restart` after copying or replacing a database or if saved progress
is damaged. The checkpoint checksum detects accidental changes.

### Resident metadata on Windows (experimental)

SQLite is the default. For repeated scans of large trees, add `--meta-mode resident`
or select the metadata mode under advanced mount settings in the GUI. The choice
applies at the next mount. The mount builds a compact workspace index plus the
shared chunk table after recovery. This takes extra startup time and RAM. The
decoded chunk `--cache` budget is independent. Modified entries fall back to
the existing SQLite and dirty-overlay path until remount. The disk format stays v2.

Resident mode needs exclusive writer access to the **entire store**. Close older
clients first and keep them closed while mounted. Older binaries and third-party
SQLite writers do not honor the new guard. Use the mounted workspace for live
copy, removal and deduplication. Unmount before offline maintenance or config edits.
An unavailable exclusive guard or an invalid index fails the mount. Select
`--meta-mode sqlite` to return to the default.

`dedupfs mounts` lists active mounts and per-mount statistics as JSON. Resident
hits and fallbacks count inode probes. Index and name-cache sizes are estimates,
excluding process overhead and directory snapshots held by open handles.
See the [read-write measurements](docs/perf-results/2026-12-17-p3-ghi/README.md).

Set `DEDUPFS_PROFILE_STARTUP=1` in the launching process to emit a single
`[startup]` JSON line when a new mount is ready. The daemon writes this line
to its mount log. The `backend` fields break down `backend_ms` into recovery
and the three resident loading stages. The total `ready_ms` excludes parent
process startup and polling. See the [P11-A startup measurements](docs/perf-results/p11-a.md).

### Mount health and maintenance

The GUI refreshes mount health every ten seconds. Expand the status row to see
file and directory handles, decoded block cache counters, pending metadata,
WAL size, checkpoint progress and the latest deduplication sweep. These values
also appear under `runtime` in `dedupfs mounts`. Older daemons have no runtime
snapshot. A daemon with a held lock and an unavailable control pipe appears as
`responsive: false`. Retry after checking the mount log.

Use **空间与维护** or the following commands to adjust a live mount.
If the store has several mounts, add `--pid N` after `cache` using the PID
from `dedupfs mounts`.

```powershell
dedupfs --store F:\my-store cache clear
dedupfs --store F:\my-store cache trim-handles
dedupfs --store F:\my-store cache resize 128M
```

`clear` drops cached read data while keeping the budget. `trim-handles`
closes idle Pack readers. `resize 0` disables the decoded read cache.
These operations leave the resident index, dirty writes, Windows file cache
and next mount's settings alone. Ongoing reads can retain buffers until they
finish. See the [P10 validation report](docs/perf-results/p10.md).

- `--fast-read` enables persistent Windows caching and keeps Cleanup callbacks
  for read-only opens. After application close, cached references may remain
  in `runtime.handles.live_refs` while `runtime.open_files` is zero. Open files
  still block normal unmount. Explicitly adding `--post-cleanup-modified-only`
  can keep closed files counted as open until Windows sends Close. See the
  [mount comparisons](docs/perf-results/p8-e41-e51-e52.md). On unmount,
  infinite-cache mounts flush Windows write-back data before stopping the
  dispatcher. If the flush fails, the mount stays active. See the
  [fast read tests](docs/perf-results/p8-fast-read-cleanup.md).
  For diagnostics, set `DEDUPFS_PROFILE_IO=1` before starting a new mount and
  inspect `runtime.handles` and `runtime.callbacks` in `dedupfs mounts`.
- Dirty bytes sum the logical sizes of files awaiting size updates. Overlay
  totals include busy and excluded files. A busy snapshot may omit these sizes.
- Cache counts cover decoded block lookups within this daemon. Windows can
  serve reads without making a lookup. Maintenance errors count failed flush,
  checkpoint and deduplication jobs since startup.
- Online deduplication runs inside the requested workspace's mount. A live
  lock blocks offline deduplication even when the control pipe is unavailable.
- `umount` waits up to 60 seconds after acknowledgement for the daemon to
  exit. A timeout leaves shutdown unconfirmed. The GUI skips automatic GC
  on failure. Use `--force` only after saving changes and closing applications.
- FSCK distinguishes metadata differences from missing or corrupt chunks.
  Enable `--verify-packs` for payload checks. After a metadata repair the GUI
  repeats the metadata check and retains the original payload findings.

## Store layout

```
<store>/
  store.json          format version, metadata location and options
  writers.guard       Windows writer coordination (the open handle holds the lock)
  meta.v2.sqlite      inodes, dentries, manifests, packs, workspaces and statistics
  packs/NNNNNNNN.pack sealed chunk packs (plus .lock)
  overlay/            per-workspace uncommitted (loose) file payloads
  mounts/             mount liveness locks + per-mount logs
  pack.lock           serialises pack writes across concurrent processes
```

`--no-dedup <pat>` keeps matched paths as loose overlay files (never packed); `--exclude <pat>`
keeps them out of the store entirely. `gc` reclaims dead bytes above `--threshold` percent and
`fsck [--fix]` verifies metadata / pack integrity.

## Notes

- Mounts hold a liveness lock under `<store>/mounts`; a second mount of the same workspace is
  refused, and stale locks from dead processes are reclaimed.
- Background dedup is skipped while the target workspace has open handles or dirty files, and
  is serialised against a pipe-triggered `dedup` through a busy guard.
- Durability: packs are `sync_data`'d before the metadata commit; overlay writes are flushed
  every 2 s and WAL checkpoints run every 5 s on the maintenance thread.
