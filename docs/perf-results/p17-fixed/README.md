# P17　固定 256 KiB 分块实验

2026-12-24，Windows x64 MSVC，基线 `a6573ca`。**固定 256 KiB 分块方案已冻结，正式版继续使用 FastCDC。** 实验工具和数据仅供复测。固定分块有可重复的导入收益，但混用两种切块方法会显著削弱现有块的复用，偏移整体改变时固定块自身也会失去大量复用机会。

## 实验设计

- 只在本次独立 Git 归档里替换 `next_cut`，固定取剩余长度与 262,144 B 的较小值。内存导入、流式导入、Slab 和 Loose 重新去重共用此逻辑。对照版和实验版使用相同的 v2 布局、BLAKE3、自适应 Zstd1、流式读取缓冲、缓存和选择性 mmap。没有重写已有 Pack，也没有修改工作区生产代码、配置文件格式或 GUI。
- 独立构建、测试库、临时目录、挂载注册目录和普通本地目录挂载。Cargo 单任务，测试进程及子进程共享两个逻辑核，低于正常优先级。两版 Release 关闭 LTO，16 个 codegen units。每次导入一个工作线程。计时含 CLI 启动及退出，CPU 取 Windows GetProcessTimes 的内核与用户时间之和，单次采样存在约 15.6 ms 的量化误差。
- 每个计时单元前使用[上一轮的低负载筛选](../p17-selective/README.md)，连续两秒检查 CPU、目标物理盘和既有 dedupfs 进程 I/O。导入前采样 CPU 最高 7.9%，挂载测试前最高 9.8%。未清空全局系统缓存，首读不能视为纯冷盘。轮换新旧顺序，变化率为逐轮耗时比减 1 后取中位数，负值表示耗时下降。表中绝对时间分别取中位数，直接相除可能得到略有差异的数值。
- 真实项目仅在原盘抽取普通文件，检查长度与修改时间，匿名副本用于导入。包含 3 个 Git Pack（157.91 MiB）、512 个 SVN pristine 文件（54.86 MiB）和 768 个项目资源（78.19 MiB）。总计 1,283 个文件、290.96 MiB，111 个文件大于 256 KiB。此为有上限的分层抽样，Git Pack 占字节数过半，不能外推全库收益。未使用已有业务库、GUI 或在运行的挂载。

## 第一阶段　边界和 v2 兼容

原巡检用例的 6 个文件各 1 MiB，只有开头 4 B 变化，固定分块后相同尾块合并，唯一块不足以触发 4 MiB 上限。初测 64 通过、1 失败。在实验副本中改为 18 个不同的 256 KiB 文件，保留原有断言，额外断言计入 48 B 记录头后首批只能装下 15 条。没有改巡检逻辑。新增空文件、边界前后、非整块尾部和每次最多 7,777 B 短读测试，核对流式和内存结果。

一次重编译时 rustc 长时间无进展，核对进程后只终止了该实验编译进程。分开执行后，65 项单元测试和 21 项 Resident 集成测试通过，3 项原有长跑测试保持忽略。后续固定与混合库均由原版执行 fsck，挂载测试还覆盖原版 GC、回挂与内容比对。验证范围限于该 v2 基线。

## 第二阶段　导入和分支复用

[原始数据](ingest.jsonl)共 36 次独立导入，每次由原版校验统计和 Pack。初次导入、原位修改各 6 轮配对。新增分支使用原始库的独立副本，原始内容保留。混合组先用 FastCDC 建库，再由固定版导入分支。第二份内容导入新目录，未走 `--update` 跳过未变化文件的快捷路径。

| 任务 | FastCDC | 固定 256 KiB | 配对变化 | 固定更快 |
|---|---:|---:|---:|---:|
| 首次导入 ms | 1545.99 | 1328.91 | −13.93% | 6/6 |
| 首次导入 CPU ms | 1679.69 | 1484.38 | −11.52% | 6/6 |
| 原位修改分支导入 ms | 1317.96 | 1129.21 | −14.96% | 6/6 |
| 原位修改分支导入 CPU ms | 1351.56 | 1140.62 | −16.45% | 6/6 |

新库 Pack 分别为 257.804 和 257.943 MiB，固定块多约 0.054%。唯一块从 2,107 增至 2,292，多 8.78%，多块文件清单从 11,064 增至 13,500 B。压缩和去重后的真实空间差距远小于此次混用造成的影响。

| 第二份内容新增 Pack，MiB | 始终 FastCDC | 始终固定 | FastCDC → 固定 |
|---|---:|---:|---:|
| 完全相同 | 0 | 0 | **237.465** |
| 111 个大文件各在中间覆盖 4 KiB | 25.178 | 20.162 | **237.484** |
| 111 个大文件各在中间插入 1 B | 24.179 | **130.157** | **237.469** |

计入 Pack 头和记录头，不含 SQLite、文件系统分配及 Overlay。覆盖组 6 轮新增字节完全一致，相同与插入组为一次确定性空间检查。修改只在临时副本上进行，模拟字节变化，不主张变更后的 Git 或 SVN 文件仍能被对应应用解析。插入通过写出新的字节序列模拟。

相同内容混用时多出 1,128 个唯一块，相当于原 Pack 体积的 92.1%。v2 按块内容复用，算法改变使边界不同，即使文件完全相同也可能无法匹配。已有清单仍能正常读取，只有对内容重新切块时才发生这种额外成本。原位覆盖对固定块有利，插入造成后半段错位，始终固定的额外空间是始终 FastCDC 的 5.38 倍。

## 第三阶段　独立挂载、写入和重新去重

[挂载数据](daily.jsonl)采用 194 MiB 合成样本，4 个 48 MiB 大文件及 512 个 4 KiB 小文件。顺序文件使用确定性伪随机字节，其余大文件交替使用每 MiB 随机与低四位数据。该布局与固定边界对齐，压缩比不代表真实项目。普通本地 Resident 挂载，256 MiB 缓存、32 MiB 封包，关闭后台去重和自动 GC。模板复制时对 Pack 使用 NO_BUFFERING。6 轮配对和 1 轮独立 IO 诊断。另有 2 次混合库功能检查，不并入配对耗时。

| 每批毫秒 | FastCDC | 固定 256 KiB | 配对变化 |
|---|---:|---:|---:|
| 768 次随机 4 KiB，首读 / 复读 | 153.04 / 25.02 | 142.55 / 24.84 | −10.06% / +0.64% |
| 256 次随机 64 KiB | 93.86 / 17.52 | 90.43 / 17.35 | −2.40% / −5.84% |
| 8 路合计 1,536 次随机 4 KiB | 168.67 / 35.89 | 173.93 / 36.97 | −0.35% / +2.69% |
| 48 MiB 顺序，每次 1 MiB | 71.65 / 31.81 | 71.08 / 33.02 | −0.90% / +4.59% |
| 512 个小文件打开、读取、关闭 | 601.79 / 566.19 | 612.17 / 573.45 | +0.48% / +0.49% |
| 首次 4 KiB 覆盖，含物化 | 75.00 | 77.29 | +2.02% |
| 后续 128 次 4 KiB 写入及同步 | 11.71 | 11.38 | −2.50% |
| 新建 64 个 4 KiB 文件 | 107.16 | 102.13 | −5.83% |
| 卸载后重新去重 65 个文件 | 206.21 | 183.28 | −11.45% |
| 重新去重 CPU ms | 210.94 | 171.88 | −15.26% |

读取逐字节验证，三种模式的顺序读诊断每批均有 47 / 48 MiB 经映射，其他测试为零。顺序复读有小幅回退，6 轮样本不足以保证所有读写场景性能等价。没有其他副本时，两版重新去重都追加约 48.26 MiB。首次写入物化后释放旧清单引用，原本独占的块可能已离开索引。这里测量的是 GC 前物理追加量，不能直接视为长期净增长。

### 保留原副本，单独修改 4 KiB

[保留副本数据](retained.jsonl)使用库内 cp 复制 48 MiB 不可压缩文件，先核对复制本身未增加 Pack。再在其中一份的 19 MiB + 8 KiB 偏移处修改 4 KiB，执行重新去重。每种组合验证一次。旧版回挂后逐字节核对两份文件，均通过。

| 分块策略 | 新增块 | 新增 Pack 字节 |
|---|---:|---:|
| 始终 FastCDC | 1 | 382,134 |
| 始终固定 | 1 | 262,208 |
| FastCDC → 固定 | 192 | 50,340,896 |

本例说明保留旧分支时，固定分块对单点覆盖的优势依赖新旧边界一致。混合库中几乎整份内容都重新入库。三阶段共 28 次独立挂载，正常卸载，临时真实项目副本与单轮测试库已清理。

## 决策

保持现有默认值。暂不提供全局切换、自动迁移或正式新库开关。若以后有大量全新、以定点覆盖为主的独立库，再考虑创建时选择并在库级持久化分块策略。旧库缺省 FastCDC，所有写入端必须遵守同一策略。仅靠可读的 v2 清单不能防止旧写入端改回 FastCDC，需先解决旧客户端写入约束。取消压缩和重新切分历史数据均不在本轮范围。

## 复测

从仓库根目录在单独的 PowerShell 中运行，使用 [P17 的独立目录及限核配置](../../../scripts/p17/README.md)，选择全新的 `$t` 和匹配本机的处理器掩码。需要 Windows x64、MSVC、WinFsp、Python 3.13、psutil 和既有 Cargo 依赖。下面的磁盘名按测试目录实际设备填写。每一步非零退出时停止。归档只含基线源码，实验工具来自当前工作区。

```powershell
$env:P17_QUIET_DISK = 'PhysicalDrive2'
$env:RUST_TEST_THREADS = '1'
$env:CARGO_TARGET_DIR = "$t/build"
git archive -o "$t/src.tar" a6573ca Cargo.toml Cargo.lock crates upstream
python -c "import sys,tarfile;tarfile.open(sys.argv[1]).extractall(sys.argv[2],filter='data')" "$t/src.tar" "$t/src"
$manifest = "$t/src/Cargo.toml"
$base = "$t/base.exe"
$fixed = "$t/fixed.exe"
cargo build --manifest-path $manifest --locked --offline --release -j1 -p fs-dedup --bin dedupfs
Copy-Item "$t/build/release/dedupfs.exe" $base
python scripts/p17/fixed_build.py $t
cargo test --manifest-path $manifest --locked --offline --release -j1 -p fs-dedup --lib -- --test-threads=1
cargo build --manifest-path $manifest --locked --offline --release -j1 -p fs-dedup --bin dedupfs
Copy-Item "$t/build/release/dedupfs.exe" $fixed
cargo test --manifest-path $manifest --locked --offline --release -j1 -p fs-dedup --test resident -- --test-threads=1
python scripts/p17/fixed.py ingest "$t/ingest" $base $fixed 6 $worktree
python scripts/p17/fixed.py mounted "$t/daily" $base $fixed 6
python scripts/p17/fixed_shared.py "$t/retained" "$t/daily" $base $fixed
python scripts/p17/fixed_summary.py "$t/ingest/results.jsonl" "$t/daily/results.jsonl"
```

`$worktree` 为原盘工作树，本样本依赖其 Assets/_Res、上一级 .git/objects/pack 和上两级 .svn/pristine/00。其他项目可调整 [抽样规则](../../../scripts/p17/fixed.py)。合成挂载和保留副本测试可独立于真实导入运行。只核查现有结果可直接对本目录 ingest.jsonl 和 daily.jsonl 运行 fixed_summary.py。
