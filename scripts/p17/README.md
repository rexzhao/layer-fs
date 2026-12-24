# P17-0 复测说明

仅在 Windows x64 / MSVC 和 WinFsp 下运行。依赖 Python 3.13、psutil、Rust、Git 和仓库已有的 Cargo 依赖。选空目录，留出若干 GiB 构建及样本空间。以下命令从仓库根目录在单独的 PowerShell 进程内运行，示例核号需按本机调整。只使用一个扫描线程，较大文件整文件驻留，内存峰值包括最大文件、路径列表和五张去重表。

```powershell
$ErrorActionPreference = 'Stop'
$t = Join-Path (Get-Location) 'target\p17-fresh'
New-Item -ItemType Directory -Path $t
$me = Get-Process -Id $PID
$me.ProcessorAffinity = [intptr]0x10000
$me.PriorityClass = 'Idle'
$env:LOCALAPPDATA = "$t\local"
$env:APPDATA = "$t\roam"
$env:TEMP = $env:TMP = "$t\tmp"
New-Item -ItemType Directory -Path $env:TEMP,$env:LOCALAPPDATA,$env:APPDATA
$env:CARGO_TARGET_DIR = "$t\build"
$env:CARGO_BUILD_JOBS = '1'
$env:CARGO_PROFILE_RELEASE_LTO = 'false'
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
cargo build --offline --locked --release -p fs-dedup --example p17_chunks --bin dedupfs
if ($LASTEXITCODE) { throw 'build' }
$cli = "$t\build\release\dedupfs.exe"
$scan = "$t\build\release\examples\p17_chunks.exe"
```

0A 仅接受普通本地工作树和共享元数据目录。以下变量分别代表三个真实工作树、共享 Git 目录和共享 SVN 目录。本次各工作树根的 `.git` 是指针文件。独立进程的去重表不共享。路径和内容哈希不写入结果，扫描期间请尽量保持源静止。

```powershell
$env:P17_WORKTREE_ONLY = '1'
& $scan $work1 $work2 | Set-Content -Encoding Ascii "$t\stats.jsonl"
if ($LASTEXITCODE) { throw 'worktree scan' }
Remove-Item Env:P17_WORKTREE_ONLY
& $scan $gitDir $svnDir $work3 "$work1\.git" "$work2\.git" | Set-Content -Encoding Ascii "$t\shared.jsonl"
if ($LASTEXITCODE) { throw 'VCS scan' }
python scripts/p17/rollup.py $t "$t\census.csv"
```

0B 从当前 HEAD 导出一次性副本，只在副本加入映射读路径。基线必须使用与 HEAD 一致的 fs-dedup 源码。挂载点在每轮新建的目录下，使用独立注册目录，命令行前台进程正常卸载，无需 GUI、管理员权限或系统缓存清空。若任一步报错，停止后检查本轮的日志。

```powershell
$me.ProcessorAffinity = [intptr]0x50000
$me.PriorityClass = 'BelowNormal'
python scripts/p17/prepare.py "$t\map"
if ($LASTEXITCODE) { throw 'prepare' }
$env:CARGO_TARGET_DIR = "$t\map\build"
$manifest = "$t\map\src\Cargo.toml"
cargo build --offline --release --manifest-path $manifest -p fs-dedup --bin dedupfs
if ($LASTEXITCODE) { throw 'mapped build' }
cargo test --offline --release --manifest-path $manifest -p fs-dedup --lib pack:: -- --test-threads=1
if ($LASTEXITCODE) { throw 'pack tests' }
python scripts/p17/bench.py "$t\runs" $cli "$t\map\build\release\dedupfs.exe" 8
if ($LASTEXITCODE) { throw 'bench' }
python scripts/p17/summarize.py "$t\runs\results.jsonl"
```

最后的 8 表示八轮配对测试，取 4 的倍数。脚本再跑一轮开启 IO 计数器的诊断，单独排除在计时统计外。传 0 可只做诊断试跑。每次用新目录。只在目标进程退出、自己的挂载记录及挂载目录消失且 fsck 通过后移除单轮临时库。模板、合成数据和日志留在该次测试目录。
