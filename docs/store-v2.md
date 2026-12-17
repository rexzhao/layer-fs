# dedupfs v2 格式与离线升级

新版创建 v2 库。普通打开要求 `store.json` 的格式、版本、元数据文件名与 SQLite 的 `user_version=2` 一致。v1 只通过显式迁移读取。GUI、CLI 和挂载程序应同步更新。升级工具接受本仓库 P1 版本写出的 v1 结构。

## 推荐流程

先在独立目录验证。以下为 PowerShell 示例，路径均为占位示例。升级前停止所有访问源库的程序，包括旧版 GUI、后台任务和挂载。使用旧版正常卸载并关闭数据库，保留一份独立备份。不要手工删除 WAL、锁或脏标记来绕过检查。

```powershell
$old = 'D:\test\v1'
$new = 'D:\test\v2-copy'
dedupfs migrate $old --status
dedupfs migrate $old --dry-run
dedupfs migrate $old --to $new
dedupfs --store $new list
dedupfs --store $new stats
dedupfs --store $new fsck --verify-stats --verify-packs
```

- `migrate` 要求显式指定源路径，不走自动发现。命令选项互斥。预演在 SQLite 临时文件中完成转换，显示生成的元数据大小。预演读取 Pack 头、检查边界和记账，不解压每块内容。需要留出临时文件和排序空间。
- `--to` 要求目标目录不存在，父目录已存在且位于源库外。保留源库，生成独立可写库。复制 Pack、松散覆盖文件和 Slab，逐文件比对 BLAKE3，最后发布配置。挂载日志不复制。准备完整数据副本和元数据的空间，稀疏文件复制后可能占用其逻辑大小。中断时目标目录可能留下未发布文件，换一个空闲路径重试。
- 正式升级会读取并解压每个已索引 Chunk，核对头、长度和 BLAKE3。工作区 ID、下一个 inode、工作区序列高水位、时间戳、属性、导入状态、目录关系和覆盖文件绑定保留。转换检查原始文件名字节、每个清单引用的长度、文件总长、引用次数、目录可达性、覆盖文件长度、Slab 校验和、统计与 SQLite 完整性。松散文件没有旧版内容校验和，工具无法判断其在迁移前是否已经损坏。
- 遇到挂载锁、未关闭的 SQLite 日志、脏标记、未完成导入、待释放引用或数据不一致时停止。请用旧版完成恢复和检查。工具不会在源库自动修复或清理 Slab。转换的内存开销随唯一 Chunk 数和 Slab 索引大小增长。
- 操作完成后对副本做应用层验证。按工作区挂载，核对路径、大小、内容摘要，并确认业务应用能正常使用。副本出现新写入后，切回旧库不会带回这些写入。

## 原地升级与回滚

原地模式适合无需第二套 Pack 的场景。它保留原有 Pack 和覆盖文件，只替换元数据与配置。请预留新元数据和 SQLite 临时空间。旧元数据与新库共享数据文件，因此原地备份不能替代完整备份。

```powershell
dedupfs migrate $old --dry-run
dedupfs migrate $old
dedupfs migrate $old --status
dedupfs --store $old list
dedupfs --store $old stats
dedupfs --store $old fsck --verify-stats
# 如需放弃升级，在首次可写打开之前执行
dedupfs migrate $old --rollback
```

| 状态 | 操作 |
| --- | --- |
| `v1` | 可以预演、复制或原地升级 |
| `incomplete upgrade` | 确认升级进程已退出，保持离线，执行 `--rollback`，再检查状态 |
| `v2 (rollback available)` | `list`、`stats`、单独的 `fsck --verify-stats` 以及只读总览保留回滚资格 |
| `v2 (rollback disabled)` | 已开始可写打开，不再允许元数据回滚 |
| `v2` | 新建库或独立副本，没有原地回滚记录 |

**首次可写打开即关闭回滚窗口**，包括挂载、导入、修改配置、`stats --rebuild`、普通 `fsck` 和 `fsck --verify-packs`。即使后续操作失败，也按可能发生过写入处理。原地迁移本身已经完成 Pack 内容校验。

原地升级持有 `pack.lock`，在 `.dedupfs-upgrade` 中构建候选库，保存旧配置和元数据的校验值。先移走旧配置与数据库，再发布 v2 数据库与配置，完成后标记为 `ready`。可写打开和回滚用同一把锁串行化。回滚前先核对旧文件摘要，回滚后将候选文件保留在 `.dedupfs-retired-*` 供检查。校验失败时保留现场，使用独立备份恢复。不要自行改动这些目录或把旧元数据覆盖到有新写入的库。

GUI 在“添加 / 初始化 Store”中选择已有 v1 库，先预演，再由用户明确确认原地升级。需要独立副本时使用 CLI 的 `--to`。统计异常可先用 `fsck --verify-stats` 检测，再用 `stats --rebuild` 在事务内重算并校验。

## 格式与验证

- 配置按版本和选项分层，数据库名为 `meta.v2.sqlite`。Chunk 用单调分配的整数 ID 引用，BLAKE3 仍用于去重和内容校验。单块文件在 inode 内存 ID，长度取文件大小。多块清单按小端序保存 8 字节 ID 与 4 字节原始长度。Pack 格式保持不变。
- 目录项按 ASCII 大写折叠名查找，另存小写位置位图，非 ASCII 字节保持原值。完整的子节点反查索引仍支持改名、防环和后台去重时重建路径。
- 工作区和 Chunk 统计通过 SQLite 触发器在原事务内更新。Pack 仍按 Pack 表汇总。统计反映已提交的元数据。
- 独立测试使用 P1 发布版生成 2 个工作区，6,008 个文件，包含大小写和中文路径、空文件、重复内容、多块文件、热数据库。原地回滚后旧配置与数据库 SHA-256 一致，旧版可执行完整 Pack 检查。独立副本逐工作区通过 WinFsp 挂载，比对路径和文件 SHA-256，卸载后复查 1,315 个 Chunk。
- 另用同一批 3,004 个文件分别导入两个 Release 版本，4 个导入线程，克隆 15 次，共 48,576 个 inode。压实用 SQLite `VACUUM INTO`。查询交错运行 12 轮，去掉首轮后取含 CLI 进程启动的中位数。以下仅为这台机器上的独立样本，不能外推到业务库。

| 指标 | P1 / v1 | P2 / v2 |
| --- | ---: | ---: |
| 压实后元数据字节 | 8,212,480 | 5,959,680 |
| stats | 27.61 ms | 21.35 ms |
| list | 29.30 ms | 21.46 ms |
| 克隆中位数 | 33.48 ms | 34.82 ms |
| 单次导入 | 2.03 s | 2.03 s |

元数据缩小约 27.4%。该样本包含大量共享块，克隆中位耗时增加约 1.3 ms。单次导入数据仅用于检查数量级。
