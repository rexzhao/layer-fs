# P8 第一、二轮 Windows 挂载验证

在 WinFsp 2.2 上验证独立 release CLI。对照为 `1a8ab84`，第一轮加入按需诊断，第二轮缩短路径转换、父目录解析及句柄关闭路径。未改 v2 格式、持久性、校验策略或默认挂载选项。暂缓 P8-A。

## 方法

用 [bench_p8.py](../../scripts/bench_p8.py) 在本地 NTFS 工作目录生成数据。每次挂载使用新库、空闲盘符、独立 UNC 和私有 LOCALAPPDATA。默认 resident，可读写，缓存 256 MiB，信息超时 5000 ms，后台去重关闭。仅 `profile` 启用计时。进程退出后检查统计与所有 pack。Windows 系统缓存未清空，首次读指本次挂载首次访问。测试数据不代表业务项目。

例子使用预先保存在独立目录的两个版本，基线和候选都要用 release 配置构建。脚本打印新建目录，保留结果和库供核查。

```powershell
$work = (New-Item -ItemType Directory -Path "target/p8-$([guid]::NewGuid())").FullName
$env:CARGO_TARGET_DIR = "$work/build"
cargo build --locked --release -p fs-dedup --bin dedupfs
$candidate = "$work/build/release/dedupfs.exe"
python scripts/bench_p8.py $work profile $candidate
python scripts/bench_p8.py $work profile $candidate --mode sqlite
# $base 指向另存的基线 exe
python scripts/bench_p8.py $work full $base $candidate $candidate $base --ntfs
python scripts/bench_p8.py $work paired $base $candidate
python scripts/bench_p8.py $work paired $candidate $base
```

`results.jsonl` 记录批次耗时 ms、挂载子进程 CPU ms、单操作 P50/P95/P99 µs。CPU 计时分辨率有限，短批次可能为零。多线程计时含调度。读取核对内容，创建使用独占打开、无缓冲写入和关闭，在计时外读回并删除。另测覆盖、追加后同步、并发及 256 KiB 边界。

## 第一轮

### 写入基线

`writes` 每版本四次新挂载，表中为单线程 4 KiB 文件创建批次中位耗时，单位 ms。

| 文件数 | v0.2.1 | 1a8ab84 |
|---:|---:|---:|
| 100 | 250.71 | 159.42 |
| 255 | 379.77 | 369.13 |
| 256 | 403.39 | 369.61 |
| 257 | 413.75 | 360.46 |
| 1000 | 1523.51 | 1483.65 |

100 个文件的旧版结果波动尤其大。未复现之前约 14.4% 的持续回退，暂不做提交二分。首份诊断样本中 1000 次创建共约 1208 ms，Create 回调约 107 ms，其中提交约 66 ms。即使能消除这段提交时间，收益也有限。

### 诊断口径

挂载进程以 `DEDUPFS_PROFILE_IO=1` 启动时，`mounts` 的 `runtime.callbacks` 保留三列。新增 `timings` 为调用数、总耗时、最大耗时、P50、P95、P99，时间单位 ns。分位数取对数桶上界且不超过观测最大值，覆盖整个进程。只对调用数、总耗时和 `counts` 做前后差分。计时会嵌套或并发，不能直接相加解释墙钟时间。关闭诊断时不采样时钟，不输出新增字段。

- `requested_bytes` 统计送入 pack 切片读取的字节，排除 overlay。`pack_bytes` 计入记录头，表示发起的成功读取量，无法据此判断物理磁盘流量。`decoded_bytes` 统计解码路径产出的原始长度。校验耗时随现有校验策略变化。
- `dir_single` 统计一次填完的首页，`dir_snapshot` 统计请求快照的次数，`dir_resume` 表示沿快照续页。`dir_restart` 统计写过记录后重置输出缓冲区的次数，`dir_records` 只计实际返回记录。
- 512 次深路径打开用时约 280 ms，父目录查找约 1.19 ms，句柄表锁等待约 0.18 ms。没有增加跨请求父目录缓存或修改锁策略。
- 512 项目录连续枚举 8 次，发现 8 次首页部分填充后重置。1200 项目录能预判放不下，8 次走快照，7 次命中名称缓存，未发生重置。
- 32 MiB 混合内容首次读约 26.6 ms，重复读约 17.9 ms，后者复制约 5.76 ms，块定位约 0.013 ms。热缓存 1024 次随机 4 KiB 读约 18.9 ms，块定位约 0.20 ms。尚无证据支持优先重写块定位。

## 第二轮

短 ASCII 路径借用回调栈上的 256 字节缓冲区，长路径与非 ASCII 保留原转换语义。父路径先分离末级，仍在查库前校验所有分量。关闭句柄时合并重复查表，保留共享引用、删除挂起与托管链接判断。两次开启诊断的 1200 项浅路径打开中，第一轮路径转换累计为 0.96、0.96 ms，第二轮为 0.38、0.51 ms。

关闭诊断后先按 ABBA BAAB 跑完整对照，每版四次独立挂载。浅路径打开从 792.86 到 823.23 ms，深路径读从 544.36 到 461.67 ms，1000 个 4 KiB 创建从 1564.08 到 1476.07 ms。反序复测只读后，浅路径打开从 661.15 到 722.72 ms，深路径读从 363.10 到 354.28 ms。跨挂载差异大，不能将整批差异归因给代码。

为降低时间漂移，另将两版同时挂载并轮换先后顺序，再交换盘符重测。每项每轮 16 对，合计 32 对。浅路径每批 300 项，含中文深路径每批 128 项，单线程，小文件按 1、4、16 KiB 循环。按每对计算 `候选 / 基线 − 1`，负值表示耗时降低。

| 操作 | 配对中位差 | 中间 50% 范围 |
|---|---:|---:|
| 浅路径打开关闭 | −3.53% | −7.41% 至 +0.62% |
| 浅路径读全文件 | −2.38% | −8.76% 至 +5.12% |
| 深路径打开关闭 | −0.77% | −3.43% 至 +2.66% |
| 深路径读全文件 | −1.41% | −5.16% 至 +2.90% |

同一挂载内批次共享缓存，四分位区间不能当作置信区间。局部解码开销下降，端到端结果未达到打开提速 10% 或小文件读取提速 8% 的目标。单独挂载时浅路径耗时增加仍需关注。

四个相关 crate 共 362 项通过，4 项手动压力或分配探针默认忽略。Clippy 通过。35 次独立基准挂载均完成统计与 pack 校验。7 次诊断挂载包含 resident 和 SQLite，结束时文件、目录、活动引用、过期释放均为零。

## 下一步的参考

- **目录**。优先在稳定快照上避免首页重复构造。参考 [LayerFS 的 READDIRPLUS](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/engine/crates/layerfs-vfs/src/operations/kernel/directory.rs#L1-L19)，按本页实际可返回的名字批量取属性。先验证跨页并发增删改名、长名称和 marker 恢复。
- **读取**。参考 [按内容和偏移追踪读取流](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/engine/crates/layerfs-vfs/src/base/streams.rs#L1-L32) 和 [预读浪费计数](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/engine/crates/layerfs-vfs/src/base/cache.rs#L49-L70)。先测冷读、复制成本和无效预读，只在不可变数据上试验有预算的预读。
- **写入**。参考 [写回错误处理](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/engine/crates/layerfs-daemon/src/workspace/writeback.rs#L1-L35)，保留 Flush 和卸载失败可见性。暂不改事务和落盘边界。

[LayerFS 公开数据](https://layerfs.ai/benchmarks/) 为 WSL2 Docker 中的单次样本，主要对比 SQLite 和 PostgreSQL。本次仅阅读其 v2.0.0 代码，未进行跨项目同机跑分。
