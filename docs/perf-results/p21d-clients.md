# P21-D　日常操作中，延迟去重能避免多少还原

基线 [fb6facb](https://github.com/rexzhao/layer-fs/commit/fb6facb)，2026-12-30，Windows x64。**建议保留现有策略，暂缓自适应延迟去重。** [上一轮](p21.md) 的单文件小写提速可以复现，但本轮真实客户端很少在去重后继续原地修改同一份旧内容。没有修改业务代码、v2 格式或默认参数。

## 能回答什么

- 用 Unity 2019.4.25f1、SVN 1.14.0 和 Git 2.52.0.windows.1 对新建项目执行真实操作。F 盘独立构建、目录挂载、注册信息和 v2 库。单任务构建，限制两个逻辑处理器和低于正常的优先级，Unity 指定一个 job worker，串行执行。无需 UAC。没有访问业务库、业务挂载或运行中的 GUI。
- [原项目清点](p17-0/README.md)涉及 326 万个文件，记录的是存量和分块分布，没有写入时序。[真实数据库复测](p18-plain.md)中的 ArtifactDB 和 SourceAssetDB 分别为 2 GiB 和 512 MiB。这两个名称及 SVN 的 wc.db 已由 [is_hot_db_name](../../crates/fs-dedup/src/meta.rs) 排除，普通策略下不会被反复转入 Pack。不能把这 2.5 GiB 当作本方案每次可省的流量。
- 生产挂载日志只有每轮文件数、回收量和新增存储量，无法推算同一 inode 再写的间隔。旧报告没有逐文件还原轨迹，本轮也未对业务进程采样。结论限于下列工作流，不能量化真实项目每天能省几秒。

## 方法

1. 仅在独立导出的测试副本中给 materialize_overlay_unlocked 增加计时，记录 inode、复制长度和纳秒数。涵盖创建 Overlay、读取旧块并写回所需前缀，未含随后同步、元数据提交或调用者新写入。原程序读写路径没有新增插桩、分支或常驻状态。
2. 每库先将一个 1 MiB 对照文件去重，再原地写 4 字节。确认首次记录完整 1 MiB 还原，第二次为零。每轮客户端退出后只读快照独立 SQLite，核对固定文件、存储转换和去重结果。同一 inode 在测试扫描后的 300 秒内还原标记为近期命中。对照文件及准备阶段不计入结果。
3. 两组均先完成初始化去重。eager 在每轮操作后立即执行 dedup 0，defer 仅末轮执行。两者刻意拉开差异，eager 模拟每次操作之间都有机会发生扫描，defer 模拟整段时间内保留私有文件。实际默认每 60 秒扫描，需空闲 30 秒，短间隔连续操作通常不会每次都被去重。此处没有更改生产调度器。
4. 每个客户端组分别测试内置固定文件规则（plain）和附加 Unity 预设（preset）。Unity 预设按路径组件匹配 Logs，忽略大小写，也覆盖 Git 的 .git/logs。preset 的 Git 日志保持在 Overlay，靠路径过滤，pinned_overlay 位仍为 0。
5. SVN 与 Git 各创建 256 个文件，每轮在本地仓库更新 16 个文件，依次运行 svn update + status 和 git checkout --detach + status，再校验文件内容。五轮后运行 git fsck 并在回挂后验证 wc.db 完整性。Unity 使用 -adb2，在 256 个文本资源的独立项目中每轮覆盖 16 个，三轮逐次启动编辑器并检查实际导入数、退出状态和数据库。修改资源在编辑器计时前完成。每组均正常卸载、重挂读回、fsck --verify-stats --verify-packs。

## 结果

共 8 个独立库。耗时为每次操作中位数，单位 ms。Unity 行为整个进程，括号内为 Unity 日志的 Refresh 合计中位数。SVN、Git 各每组 5 次，Unity 每组 3 次增量刷新。还原次数列从每轮去重到末轮去重，包含准备去重后的首次还原。

| 应用 | 规则 | 每轮去重 | 末轮去重 | 还原次数 |
|---|---|---:|---:|---:|
| Unity | preset | 3993.08（176.52） | 3983.36（164.67） | 0 → 0 |
| Unity | plain | 4086.36（172.81） | 4121.10（178.60） | 0 → 0 |
| SVN | preset | 179.84 | 192.72 | 0 → 0 |
| SVN | plain | 202.79 | 203.75 | 0 → 0 |
| Git | preset | 212.23 | 207.77 | 0 → 0 |
| Git | plain | 203.29 | 206.84 | 5 → 1 |

- 12 次增量刷新与 20 次 SVN 更新均未命中。已验证 Unity 两个数据库和 SVN wc.db 在各自操作结束时均为固定 Overlay。截断、删除替换和新建可直接生成私有文件，单看 Overlay 数量或存储状态变化会高估还原。Unity 两种配置下的计时变化方向相反，样本不支持稳定的前台提速。
- 20 次 Git 操作中只有 plain 出现还原。核对 inode 的父目录后定位为 `.git/logs/HEAD`。每轮去重下共复制 3624 B，耗时 2.139 ms。首轮 288 B 在两种调度下都存在。可避免的后 4 次总计 **3336 B、1.6745 ms**，占对应 4 次 Git 操作 805.402 ms 的 **0.21%**。这是复制函数耗时占比，未覆盖状态提交和其他间接开销。Unity 预设下该日志保留在 Overlay，普通组样本不能外推至多年累积的大日志。
- 提交到 Pack 的后台工作确实减少。Unity 预设组 3 次增量之后各扫一次合计 607911 B、28.78 ms，合并成末次扫描为 455405 B、10.99 ms。SVN 与 Git 预设组 5 次扫描合计 984540 B、56.39 ms，末次一次为 432108 B、17.72 ms。逻辑量取扫描后完成转换的文件长度，不等于物理 I/O 或节省空间。这里测的是一并延后所有文件的差别。扫描在前台计时外串行执行，按热点选择性延后也不一定能节省这些工作。
- 本次没有测试长时间运行的编辑器、真实构建产物、长日志或并发后台竞争。仅当后续有非固定大文件在扫描后频繁原地修改、并造成可见等待的实例，再复查该文件和时序。暂不增加日常读写开销或拉长所有文件的空闲时间。

## 复现

[匿名记录](p21d-clients.jsonl) 包含 116 行。run 标识应用、预设和扫描策略。copies 每项依次为独立库内 inode、折叠后的文件名、还原字节数、函数纳秒数、是否在上次去重后 300 秒内。flips 是前后快照中同一 inode 从 Pack 到 Overlay 的次数，含零长度截断。sweep 的 trial −1 和 0 为校准与初始化。

在 F 盘工作区、普通账号下用两个可用逻辑核运行，示例掩码按本机调整。测试目录须为全新目录。构建时可复用 P21 独立构建缓存，测试镜像另用专用 feature。以 [准备脚本](../../scripts/prepare_p21d.py) 和 [测试脚本](../../scripts/bench_p21d.py) 复现。

```powershell
$p = [Diagnostics.Process]::GetCurrentProcess()
$p.ProcessorAffinity = [IntPtr]1088
$p.PriorityClass = 'BelowNormal'
$env:RAYON_NUM_THREADS = '1'
$env:CARGO_PROFILE_RELEASE_LTO = 'false'
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
$d = (New-Item -ItemType Directory target/p21-d-repeat).FullName
$env:CARGO_TARGET_DIR = "$d/build"
python -B scripts/prepare_p21d.py $d
cargo build --offline --locked --release -j1 --manifest-path "$d/probe/Cargo.toml" -p fs-dedup --bin dedupfs --features p21d-probe
Copy-Item "$d/build/release/dedupfs.exe" "$d/stock.exe"
foreach ($policy in 'eager','defer') {
    python -B scripts/bench_p21d.py $d --rounds 5 --policy $policy
    python -B scripts/bench_p21d.py $d --rounds 5 --policy $policy --plain
    python -B scripts/bench_p21d.py $d --editor F:/unity/Unity2019/Unity.exe --rounds 3 --policy $policy
    python -B scripts/bench_p21d.py $d --editor F:/unity/Unity2019/Unity.exe --rounds 3 --policy $policy --plain
}
```

实测各应用的 preset 顺序为 eager、defer，plain 反序。首次 VCS 预试的扫描前长度存在延迟回写，改为读取扫描后长度并重跑。首次 Unity 沙箱预试不能创建校准时间戳的缓存临时目录，退出码为零但有断言。两次预试均排除。正式 Unity 批处理使用普通账号，不需要管理员权限。核实 16 次均为 2019.4.25f1，导入数正确、成功退出且无同类断言。
