# P18-C1～C5 · Unity 数据库直通 Overlay 实验

[方案 B](p18-unity-library.md) 复制目录后仍会指向同一份外部 Library。本轮缩小到指定项目的两个数据库和各自的锁文件。文件内容留在工作区自己的 v2 Overlay，挂载时按 inode 临时呈现为指向本机 Loose 文件的符号链接。普通打开和 mmap 由 NTFS 处理，应用仍然能发现链接并解析出物理路径。其余 Library 文件继续走原路径。

## 实验边界

仅 Windows 实验构建 `bench-unity-db` 且进程设置 `DEDUPFS_P18_LIBRARY=project/Library` 时启用。路径相对工作区根，目录必须已存在。本轮只选一个目录，排除网络模式与硬链接格式。仅选择已固定在 Overlay 的普通可写文件，名字按现有折叠规则精确匹配 ArtifactDB、SourceAssetDB、ArtifactDB-lock 和 SourceAssetDB-lock。没有新增表、持久化重解析记录或修改库版本。Slab 转成 Loose 会改变物理布局，关闭开关后仍可直接用原版读写。

仅验证受控测试库。直通句柄绕过 WinFsp 的打开计数和写入回调。C1～C3 暂时关闭了整个实验挂载的在线 cp 和递归删除。C4、C5 加入句柄保护后，有限开放了这两项操作。没有对真实业务库启用。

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

## C4 · 原生句柄与卸载

实验开关仍默认关闭。仅对本机 NTFS、受信任且由测试用户独占的库目录验证。每个直通文件在挂载期间持有临时 NTFS 命名数据流，拒绝删除共享，同时保留文件本体的正常打开语义。另持有分片目录句柄。在两个数据库的物理文件名后追加 `-lock`，以独占新建、关闭即删除的方式占住可能误用的第二套锁路径。已经存在的同名文件不会被覆盖。应用应从虚拟路径打开数据库。保护项随进程句柄关闭而释放。

挂载启动和请求卸载时，对直通文件本体逐一尝试独占打开。全部成功后才继续，卸载时保持独占直到最终同步完成。WinFsp 卸载预检失败会释放独占句柄。直接文件被占用时，`--force` 也拒绝卸载。通过 WinFsp 的删除在 CanDelete 时就报告拒绝，避免到 Cleanup 才失败。所选路径及其祖先不能改名或递归删除。

| 用例 | SQLite / Resident |
| --- | --- |
| 文件与锁并发读写，普通读句柄未关，LMDB 仍打开，或只剩可写映射 | 拒绝卸载，两组通过 |
| 保留普通 WinFsp 句柄导致卸载失败，随后重新访问原生文件 | 两组通过 |
| 虚拟及物理文件删除、改名、替换入口，直接用真实路径打开 LMDB | 拒绝，两组通过 |
| 单独终止测试子进程，保留 NTFS 写句柄，实验版用同一路径重挂 | 拒绝且保留 dirty 标记，两组通过 |
| 通过存活句柄追加测试字节，关闭后重挂，校对并恢复原长度 | 两组通过 |

正常关机与进程终止测试没有模拟断电。仅剩只读映射时，Windows 可允许独占打开，不能将其计作全部视图已解除。挂载进程异常退出时，原生句柄不会自动失效。旧版、关闭实验开关、改选其他项目以及离线工具都不会执行原项目的独占检查。发生异常时先关闭使用该库的进程，再以原选择恢复。测试未覆盖手动改动存储目录、物理硬链接别名和外部应用主动绕过 LMDB 锁的情形。

## C5 · 在线复制与副本隔离

复用 v2 的复制事务。复制前要求四个文件均已直通，并以仅共享读的方式打开它们，等待所有检查都成功后才采样大小和时间。直到提交结束前，新写入打开会失败。仍有写句柄或可写映射时拒绝复制，不创建目标目录。保护范围是整个实验挂载的内部 cp，包括进度通道，不允许部分复制。复制前仍需关闭 Unity，本机制无法替代应用层事务。

目标使用独立 inode 和 Overlay。复制刚完成时目标走普通 v2 路径，下一次挂载选择副本的 Library 后才从自身 inode 生成链接。首次复测发现 Loose 副本在首次启用直通时会把 SQLite 时间改成复制时刻。现在提交前会校验新文件长度并恢复物理文件的修改时间，Slab 则在转 Loose 时恢复。

两种模式都覆盖了以下项目。

- 尚未重挂的新锁文件、活动 LMDB、打开的锁文件和仅剩的可写映射都能阻止复制。
- CLI 与进度管道各复制一次。逐文件核对源与目标的字节、独立 inode、大小及时间，重挂副本后复核元数据。两个 LMDB 都保留原先的 9 MiB 值。
- 修改源库后，副本读到复制时的值。再修改副本，重新选择源库能读到源库自身的更新。
- 递归删除临时副本不影响原项目。切换直通目标后删除旧源目录，副本数据库仍可重开，旧版也能从普通文件路径读回副本。

最终一轮每种模式各 18 次挂载，其中 17 次正常卸载并检查 Pack 和统计，另一次为预期的进程终止。两组共 34 次正常卸载检查和 2 次故障恢复。独立普通盘，不需要 UAC。没有测量 Unity 实际收益。

## 后续验证顺序

1. C6 用独立 Unity 项目和增强盘做配对对照，分别度量数据库随机读、首次触页、打开项目和增量刷新。区分缓存状态和测试顺序，检查编辑器重建 Library 时的行为。
2. C7 若通过安全及收益验证，再考虑 Unity 规则、GUI 选项和停用回退。此前保留实验开关。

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
python -B scripts\bench_p18_c.py $t --safety --copy --meta sqlite
python -B scripts\bench_p18_c.py $t --safety --copy --meta resident
```

`--safety` 包含一次强制结束脚本自身创建并核对身份的测试子进程。`--copy` 执行在线复制和删除测试。两个选项都包含 LMDB 联测。仅复测 C1～C3 时换成 `--lmdb`。运行 fs-winfsp 测试前要将 `LAYER_FS_MNT`、`LAYER_FS_MNT_Q2` 和 `LAYER_FS_MNT_SERVING` 指向空闲测试盘符，并串行执行。
