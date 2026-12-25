# P18-C1～C3 · Unity 数据库直通 Overlay 实验

[方案 B](p18-unity-library.md) 复制目录后仍会指向同一份外部 Library。本轮缩小到指定项目的两个数据库和各自的锁文件。文件内容留在工作区自己的 v2 Overlay，挂载时按 inode 临时呈现为指向本机 Loose 文件的符号链接。普通打开和 mmap 由 NTFS 处理，应用仍然能发现链接并解析出物理路径。其余 Library 文件继续走原路径。

## 实验边界

仅 Windows 实验构建 `bench-unity-db` 且进程设置 `DEDUPFS_P18_LIBRARY=project/Library` 时启用。路径相对工作区根，目录必须已存在。本轮只选一个目录，排除网络模式与硬链接格式。仅选择已固定在 Overlay 的普通可写文件，名字按现有折叠规则精确匹配 ArtifactDB、SourceAssetDB、ArtifactDB-lock 和 SourceAssetDB-lock。没有新增表、持久化重解析记录或修改库版本。Slab 转成 Loose 会改变物理布局，关闭开关后仍可直接用原版读写。

本轮仅验证受控测试库。直通句柄绕过 WinFsp 的打开计数和写入回调。挂载时校验目标路径无法防止后续替换。实验挂载暂时拒绝整个挂载的在线 cp 和递归删除，并限制投影项的改名、解除链接等操作。没有对真实业务库启用。

## 分阶段验证

| 阶段 | 验证内容 | SQLite / Resident |
| --- | --- | --- |
| C1 动态链接 | 1 MiB 原文件的最终路径及文件身份与 Loose 一致。分别用普通写入和 mmap 改写，再逐字节比对。项目外同名文件、其他数据库、只读文件保持原路径。关闭实验的基线程序能读回 | 通过 / 通过 |
| C2 物理落点 | 4 字节 Slab 和空文件转为独立 Loose，原始字节保留。不存在的锁文件不会被预建。首次创建及截断重写保留 Loose，重挂后才显示为链接，基线可读 | 通过 / 通过 |
| C3 元数据 | 扩到 4 MiB，再缩到 4096、0、16 字节，单独修改写入时间。逐步核对 stat、两次目录枚举和 SQLite。正常卸载前写入，离线模拟元数据滞后，重挂校正后用基线读回 | 通过 / 通过 |
| C3 LMDB | 两个单文件数据库各自打开，映射上限从 8 MiB 调到 32 MiB，提交 9 MiB 值并只读重开逐字节核对。两个锁文件都非空，四个文件卸载后的大小和时间与 NTFS 一致，对照文件记录不变 | 通过 / 通过 |

C2 使用同目录临时文件，写入后同步再改名，最后移除 Slab 记录。创建句柄起初已属于 WinFsp，因此整个挂载周期都走原有缓存路径，避免同时用两套缓存写同一文件。C3 以物理文件的大小和最后写入时间为准，挂载启动时校正，挂载中复用约 2 秒一次的维护循环，仅更新变化项。正常卷刷新和停机时还同步物理文件。此机制不保证仍打开的映射在任意时刻的时间戳或事务一致性。

两种元数据模式各用一个全新 v2 库，分别完成 10 次普通本地盘挂载和正常卸载。每次卸载执行 `fsck --verify-packs --verify-stats`。实验数据为 Overlay，实际内容通过脚本单独核对。默认构建 64 项库单测通过，实验构建 65 项通过。未用增强盘、Unity 编辑器或业务库，不能从这些结果推算性能收益。

测试时另有一个基线现象。只设置只读位的文件调用 Python `chmod(stat.S_IWRITE)` 后，重挂仍为只读。脚本改用 `SetFileAttributesW` 显式设置 Archive 位并检查只读位已清除。此现象未在本轮修改默认行为。

## 后续验证顺序

1. C4 先验证数据库及锁文件的生命周期。覆盖首次创建、并发打开、拒绝共享、原子替换、删除、异常退出、跨卸载句柄和路径被替换。尤其要防止通过真实路径打开同一数据库时另建一套锁。无法证明安全时回退到普通路径。
2. C5 用独立副本验证复制、删除和恢复。先确认数据库静止，再复制实际字节，副本重新生成本工作区的映射，验证双向改写、删除互不影响。
3. C6 用独立 Unity 项目和增强盘做配对对照，分别度量数据库随机读、首次触页、打开项目和增量刷新。区分缓存状态和测试顺序。
4. C7 若通过安全及收益验证，再考虑 Unity 规则、GUI 选项和停用回退。此前保留实验开关。

## 复测

在仓库根目录的独立 PowerShell 会话运行，按本机调整 CPU 掩码，最多选两个可用逻辑核。[脚本](../../scripts/bench_p18_c.py) 自动选择空闲盘符，每轮在目标目录新建独立库和本地配置目录，保留 `results.jsonl` 和挂载日志。本轮基线是 a8ce9f0 默认构建，下面也可用当前代码关闭实验功能作对照。

```powershell
$p = [Diagnostics.Process]::GetCurrentProcess()
$p.ProcessorAffinity = [IntPtr]1088
$p.PriorityClass = 'BelowNormal'
$t = Join-Path $PWD 'target\p18-c-retest'
$env:CARGO_TARGET_DIR = Join-Path $t 'build'
$env:CARGO_PROFILE_RELEASE_LTO = 'false'
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
$env:RAYON_NUM_THREADS = '1'
cargo build --locked --release -p fs-dedup --bin dedupfs -j 1
Copy-Item -LiteralPath "$t\build\release\dedupfs.exe" -Destination "$t\baseline.exe"
cargo build --locked --release -p fs-dedup --bin dedupfs --features bench-unity-db -j 1
python -m pip install --no-deps --only-binary=:all: --target "$t\deps" lmdb==3.0.0
python -B scripts\bench_p18_c.py $t --lmdb --meta sqlite
python -B scripts\bench_p18_c.py $t --lmdb --meta resident
```
