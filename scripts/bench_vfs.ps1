<#
.SYNOPSIS
    Reusable filesystem benchmark for comparing VFS (dedupfs/WinFsp) vs native NTFS.

.DESCRIPTION
    Runs a suite of typical developer/game-workspace filesystem benchmarks (small file I/O,
    metadata stat/enum/mtime/rename, medium loose files, large sequential/random I/O, delete)
    using compiled C# inside PowerShell for minimal harness overhead.

    Each target is tested inside an isolated temporary subdirectory (`_vfs_bench_<timestamp>`)
    that is automatically deleted afterwards unless `-Keep` is specified.

.EXAMPLE
    # Compare native NTFS (Baseline) vs VFS mount (Compare)
    pwsh -File scripts/bench_vfs.ps1 -Baseline F:\work\BossLove\test -Compare D:\vfs\BossLove_Client

.EXAMPLE
    # Quick smoke benchmark on a single directory
    pwsh -File scripts/bench_vfs.ps1 -Baseline D:\vfs\BossLove_Client -Profile quick

.EXAMPLE
    # Heavy benchmark and export JSON results for later comparison
    pwsh -File scripts/bench_vfs.ps1 -Baseline F:\work\BossLove\test -Compare D:\vfs\BossLove_Client -Profile heavy -JsonOut bench_result.json
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Baseline,

    [Parameter(Mandatory = $false)]
    [string]$Compare,

    [string]$BaselineLabel = "Native",
    [string]$CompareLabel  = "VFS",

    [ValidateSet("quick", "standard", "heavy")]
    [string]$Profile = "standard",

    [int]$Threads = 8,

    [switch]$Keep,

    [string]$JsonOut
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Profile parameters
$cfg = switch ($Profile) {
    "quick" {
        @{
            SmallDirs        = 10
            SmallFilesPerDir = 50      # 500 small files
            SmallFileBytes   = 4096
            MediumFiles      = 20
            MediumFileBytes  = 524288  # 512 KiB (10 MiB total)
            LargeFileMB      = 64
            RandReads        = 1000
            RandWrites       = 500
            EnumPasses       = 3
            StatPasses       = 2
            MetaOpsCount     = 250
        }
    }
    "standard" {
        @{
            SmallDirs        = 20
            SmallFilesPerDir = 100     # 2,000 small files
            SmallFileBytes   = 4096
            MediumFiles      = 100
            MediumFileBytes  = 524288  # 512 KiB (50 MiB total)
            LargeFileMB      = 256
            RandReads        = 4000
            RandWrites       = 2000
            EnumPasses       = 5
            StatPasses       = 3
            MetaOpsCount     = 1000
        }
    }
    "heavy" {
        @{
            SmallDirs        = 40
            SmallFilesPerDir = 250     # 10,000 small files
            SmallFileBytes   = 4096
            MediumFiles      = 200
            MediumFileBytes  = 524288  # 512 KiB (100 MiB total)
            LargeFileMB      = 512
            RandReads        = 10000
            RandWrites       = 4000
            EnumPasses       = 5
            StatPasses       = 3
            MetaOpsCount     = 2000
        }
    }
}

$csharpSource = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;
using System.Threading.Tasks;

public sealed class BenchMetric
{
    public string Name { get; set; }
    public string Category { get; set; }
    public double ElapsedMs { get; set; }
    public double Rate { get; set; }
    public string Unit { get; set; }
    public double ExtraThroughputMiBs { get; set; }
    public double P50Us { get; set; }
    public double P99Us { get; set; }
    public string Detail { get; set; }
}

public sealed class BenchConfig
{
    public int SmallDirs;
    public int SmallFilesPerDir;
    public int SmallFileBytes;
    public int MediumFiles;
    public int MediumFileBytes;
    public int LargeFileMB;
    public int RandReads;
    public int RandWrites;
    public int EnumPasses;
    public int StatPasses;
    public int MetaOpsCount;
    public int Threads;
}

public static class VfsBenchRunner
{
    private static void FillPattern(byte[] buf, ulong seed)
    {
        ulong x = seed ^ 0x9E3779B97F4A7C15UL;
        int len = buf.Length;
        int i = 0;
        while (i + 8 <= len)
        {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            buf[i]     = (byte)x;
            buf[i + 1] = (byte)(x >> 8);
            buf[i + 2] = (byte)(x >> 16);
            buf[i + 3] = (byte)(x >> 24);
            buf[i + 4] = (byte)(x >> 32);
            buf[i + 5] = (byte)(x >> 40);
            buf[i + 6] = (byte)(x >> 48);
            buf[i + 7] = (byte)(x >> 56);
            i += 8;
        }
        while (i < len)
        {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            buf[i++] = (byte)x;
        }
    }

    private static double Percentile(double[] sorted, double p)
    {
        if (sorted == null || sorted.Length == 0) return 0.0;
        int idx = (int)Math.Floor((sorted.Length - 1) * p);
        if (idx < 0) idx = 0;
        if (idx >= sorted.Length) idx = sorted.Length - 1;
        return sorted[idx];
    }

    public static List<BenchMetric> RunSuite(string rootDir, BenchConfig cfg)
    {
        var results = new List<BenchMetric>();
        Directory.CreateDirectory(rootDir);

        string smallRoot = Path.Combine(rootDir, "small");
        string mediumRoot = Path.Combine(rootDir, "medium");
        string largePath = Path.Combine(rootDir, "large.bin");
        Directory.CreateDirectory(smallRoot);
        Directory.CreateDirectory(mediumRoot);

        int totalSmall = cfg.SmallDirs * cfg.SmallFilesPerDir;
        int metaCount = Math.Min(cfg.MetaOpsCount, totalSmall);
        var smallPaths = new string[totalSmall];
        var smallDirs = new string[cfg.SmallDirs];
        for (int d = 0; d < cfg.SmallDirs; d++)
        {
            string dp = Path.Combine(smallRoot, string.Format("dir_{0:D3}", d));
            smallDirs[d] = dp;
            Directory.CreateDirectory(dp);
            for (int f = 0; f < cfg.SmallFilesPerDir; f++)
            {
                smallPaths[d * cfg.SmallFilesPerDir + f] = Path.Combine(dp, string.Format("file_{0:D4}.dat", f));
            }
        }

        // Pre-generate deterministic pseudo-random templates so CPU doesn't bottleneck I/O.
        // Use 64 distinct templates for small files so compression/dedup can't trivialize everything.
        const int TemplateCount = 64;
        var smallTemplates = new byte[TemplateCount][];
        for (int t = 0; t < TemplateCount; t++)
        {
            smallTemplates[t] = new byte[cfg.SmallFileBytes];
            FillPattern(smallTemplates[t], (ulong)(t + 1) * 0x10001UL);
        }

        // 1. Small file create + write
        {
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < totalSmall; i++)
            {
                byte[] data = smallTemplates[i % TemplateCount];
                // Stamp unique 4-byte header per file so every file's content is unique
                data[0] = (byte)(i & 0xFF);
                data[1] = (byte)((i >> 8) & 0xFF);
                data[2] = (byte)((i >> 16) & 0xFF);
                data[3] = (byte)((i >> 24) & 0xFF);
                using (var fs = new FileStream(smallPaths[i], FileMode.Create, FileAccess.Write, FileShare.None, cfg.SmallFileBytes))
                {
                    fs.Write(data, 0, data.Length);
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = (double)totalSmall * cfg.SmallFileBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Small Create+Write ({0}x{1}K)", totalSmall, cfg.SmallFileBytes / 1024),
                Category = "SmallFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalSmall / sec,
                Unit = "files/s",
                ExtraThroughputMiBs = mib / sec,
                Detail = string.Format("{0} files, {1:F1} MiB", totalSmall, mib)
            });
        }

        // 2. Small file sequential read (1 thread)
        {
            var buf = new byte[cfg.SmallFileBytes];
            long totalBytes = 0;
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < totalSmall; i++)
            {
                using (var fs = new FileStream(smallPaths[i], FileMode.Open, FileAccess.Read, FileShare.Read, cfg.SmallFileBytes))
                {
                    int n;
                    while ((n = fs.Read(buf, 0, buf.Length)) > 0)
                        totalBytes += n;
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = totalBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Small Read 1T ({0}x{1}K)", totalSmall, cfg.SmallFileBytes / 1024),
                Category = "SmallFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalSmall / sec,
                Unit = "files/s",
                ExtraThroughputMiBs = mib / sec,
                Detail = string.Format("{0:F1} MiB", mib)
            });
        }

        // 3. Small file parallel read (N threads)
        {
            long totalBytes = 0;
            var opts = new ParallelOptions { MaxDegreeOfParallelism = cfg.Threads };
            var sw = Stopwatch.StartNew();
            Parallel.For(0, totalSmall, opts, () => new byte[cfg.SmallFileBytes], (i, state, buf) =>
            {
                long local = 0;
                using (var fs = new FileStream(smallPaths[i], FileMode.Open, FileAccess.Read, FileShare.Read, cfg.SmallFileBytes))
                {
                    int n;
                    while ((n = fs.Read(buf, 0, buf.Length)) > 0)
                        local += n;
                }
                Interlocked.Add(ref totalBytes, local);
                return buf;
            }, _ => { });
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = totalBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Small Read {0}T ({1}x{2}K)", cfg.Threads, totalSmall, cfg.SmallFileBytes / 1024),
                Category = "SmallFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalSmall / sec,
                Unit = "files/s",
                ExtraThroughputMiBs = mib / sec,
                Detail = string.Format("{0} threads, {1:F1} MiB", cfg.Threads, mib)
            });
        }

        // 4. Directory tree enumeration (recursive FindFirstFile/FindNextFile with metadata)
        {
            long totalEntries = 0;
            var sw = Stopwatch.StartNew();
            for (int p = 0; p < cfg.EnumPasses; p++)
            {
                var rootInfo = new DirectoryInfo(smallRoot);
                foreach (var entry in rootInfo.EnumerateFileSystemInfos("*", SearchOption.AllDirectories))
                {
                    // Touch cached FindData fields
                    var _ = entry.Attributes;
                    totalEntries++;
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("Dir Tree Walk ({0} passes)", cfg.EnumPasses),
                Category = "Metadata",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalEntries / sec,
                Unit = "entries/s",
                Detail = string.Format("{0} entries total", totalEntries)
            });
        }

        // 5. Metadata stat (GetFileAttributesEx via FileInfo)
        {
            long totalStats = 0;
            long sumSize = 0;
            var sw = Stopwatch.StartNew();
            for (int p = 0; p < cfg.StatPasses; p++)
            {
                for (int i = 0; i < totalSmall; i++)
                {
                    var fi = new FileInfo(smallPaths[i]);
                    sumSize += fi.Length;
                    var _ = fi.LastWriteTimeUtc;
                    totalStats++;
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("Stat / Metadata ({0}x{1})", totalSmall, cfg.StatPasses),
                Category = "Metadata",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalStats / sec,
                Unit = "stats/s",
                Detail = string.Format("{0} stats (sum={1})", totalStats, sumSize)
            });
        }

        // 6. SetLastWriteTime (mtime update)
        {
            DateTime ts = new DateTime(2026, 6, 1, 12, 0, 0, DateTimeKind.Utc);
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < metaCount; i++)
            {
                File.SetLastWriteTimeUtc(smallPaths[i], ts.AddSeconds(i));
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("SetMtime ({0} files)", metaCount),
                Category = "Metadata",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = metaCount / sec,
                Unit = "ops/s",
                Detail = string.Format("{0} SetBasicInfo calls", metaCount)
            });
        }

        // 7. Small file overwrite (truncate + write)
        {
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < metaCount; i++)
            {
                byte[] data = smallTemplates[(i + 7) % TemplateCount];
                data[0] = (byte)((i ^ 0x5A) & 0xFF);
                using (var fs = new FileStream(smallPaths[i], FileMode.Create, FileAccess.Write, FileShare.None, cfg.SmallFileBytes))
                {
                    fs.Write(data, 0, data.Length);
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = (double)metaCount * cfg.SmallFileBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Small Overwrite ({0}x{1}K)", metaCount, cfg.SmallFileBytes / 1024),
                Category = "SmallFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = metaCount / sec,
                Unit = "files/s",
                ExtraThroughputMiBs = mib / sec,
                Detail = string.Format("{0} files", metaCount)
            });
        }

        // 8. File rename (in-place)
        {
            var renamedPaths = new string[metaCount];
            for (int i = 0; i < metaCount; i++)
            {
                renamedPaths[i] = smallPaths[i] + ".ren";
            }
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < metaCount; i++)
            {
                File.Move(smallPaths[i], renamedPaths[i]);
            }
            sw.Stop();
            for (int i = 0; i < metaCount; i++)
            {
                smallPaths[i] = renamedPaths[i];
            }
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("File Rename ({0} files)", metaCount),
                Category = "Metadata",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = metaCount / sec,
                Unit = "renames/s",
                Detail = string.Format("{0} renames", metaCount)
            });
        }

        // 9. Medium file create + write (>256 KiB, exercises loose overlay path on dedupfs)
        var medPaths = new string[cfg.MediumFiles];
        for (int i = 0; i < cfg.MediumFiles; i++)
            medPaths[i] = Path.Combine(mediumRoot, string.Format("med_{0:D4}.bin", i));

        {
            var medBuf = new byte[cfg.MediumFileBytes];
            FillPattern(medBuf, 0xCAFEBABEUL);
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < cfg.MediumFiles; i++)
            {
                medBuf[0] = (byte)(i & 0xFF);
                medBuf[1] = (byte)((i >> 8) & 0xFF);
                using (var fs = new FileStream(medPaths[i], FileMode.Create, FileAccess.Write, FileShare.None, 65536))
                {
                    fs.Write(medBuf, 0, medBuf.Length);
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = (double)cfg.MediumFiles * cfg.MediumFileBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Medium Create+Write ({0}x{1}K)", cfg.MediumFiles, cfg.MediumFileBytes / 1024),
                Category = "MediumFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = mib / sec,
                Unit = "MiB/s",
                ExtraThroughputMiBs = cfg.MediumFiles / sec,
                Detail = string.Format("{0:F0} files/s, {1:F1} MiB", cfg.MediumFiles / sec, mib)
            });
        }

        // 10. Medium file sequential read
        {
            var medBuf = new byte[65536];
            long totalBytes = 0;
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < cfg.MediumFiles; i++)
            {
                using (var fs = new FileStream(medPaths[i], FileMode.Open, FileAccess.Read, FileShare.Read, 65536))
                {
                    int n;
                    while ((n = fs.Read(medBuf, 0, medBuf.Length)) > 0)
                        totalBytes += n;
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = totalBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Medium Read ({0}x{1}K)", cfg.MediumFiles, cfg.MediumFileBytes / 1024),
                Category = "MediumFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = mib / sec,
                Unit = "MiB/s",
                ExtraThroughputMiBs = cfg.MediumFiles / sec,
                Detail = string.Format("{0:F0} files/s, {1:F1} MiB", cfg.MediumFiles / sec, mib)
            });
        }

        // 11. Large file sequential write (1 MiB chunks)
        long largeTotalBytes = (long)cfg.LargeFileMB * 1024L * 1024L;
        {
            var chunk = new byte[1024 * 1024];
            FillPattern(chunk, 0xDEADBEEFUL);
            var sw = Stopwatch.StartNew();
            using (var fs = new FileStream(largePath, FileMode.Create, FileAccess.Write, FileShare.None, 1024 * 1024))
            {
                for (int m = 0; m < cfg.LargeFileMB; m++)
                {
                    chunk[0] = (byte)(m & 0xFF);
                    chunk[1] = (byte)((m >> 8) & 0xFF);
                    fs.Write(chunk, 0, chunk.Length);
                }
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("Large Seq Write ({0} MiB)", cfg.LargeFileMB),
                Category = "LargeFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = cfg.LargeFileMB / sec,
                Unit = "MiB/s",
                Detail = "1 MiB chunks"
            });
        }

        // 12. Large file sequential read (1 MiB chunks)
        {
            var chunk = new byte[1024 * 1024];
            long totalBytes = 0;
            var sw = Stopwatch.StartNew();
            using (var fs = new FileStream(largePath, FileMode.Open, FileAccess.Read, FileShare.Read, 1024 * 1024))
            {
                int n;
                while ((n = fs.Read(chunk, 0, chunk.Length)) > 0)
                    totalBytes += n;
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            double mib = totalBytes / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Large Seq Read ({0} MiB)", cfg.LargeFileMB),
                Category = "LargeFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = mib / sec,
                Unit = "MiB/s",
                Detail = "1 MiB chunks"
            });
        }

        // 13. Large file random 4 KiB read
        {
            const int Block = 4096;
            long maxBlock = (largeTotalBytes / Block) - 1;
            var rng = new Random(42);
            var offsets = new long[cfg.RandReads];
            for (int i = 0; i < cfg.RandReads; i++)
                offsets[i] = ((long)rng.Next((int)maxBlock)) * Block;

            var buf = new byte[Block];
            var latUs = new double[cfg.RandReads];
            double tickToUs = 1_000_000.0 / Stopwatch.Frequency;
            var totalSw = Stopwatch.StartNew();
            using (var fs = new FileStream(largePath, FileMode.Open, FileAccess.Read, FileShare.Read, Block, FileOptions.RandomAccess))
            {
                for (int i = 0; i < cfg.RandReads; i++)
                {
                    long t0 = Stopwatch.GetTimestamp();
                    fs.Seek(offsets[i], SeekOrigin.Begin);
                    int read = fs.Read(buf, 0, Block);
                    long t1 = Stopwatch.GetTimestamp();
                    if (read != Block) throw new IOException("Short random read");
                    latUs[i] = (t1 - t0) * tickToUs;
                }
            }
            totalSw.Stop();
            Array.Sort(latUs);
            double sec = totalSw.Elapsed.TotalSeconds;
            double mib = (double)cfg.RandReads * Block / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Large Rand Read 4K ({0})", cfg.RandReads),
                Category = "LargeFile",
                ElapsedMs = totalSw.Elapsed.TotalMilliseconds,
                Rate = cfg.RandReads / sec,
                Unit = "IOPS",
                ExtraThroughputMiBs = mib / sec,
                P50Us = Percentile(latUs, 0.50),
                P99Us = Percentile(latUs, 0.99),
                Detail = string.Format("p50={0:F0}us p99={1:F0}us", Percentile(latUs, 0.50), Percentile(latUs, 0.99))
            });
        }

        // 14. Large file random 4 KiB write
        {
            const int Block = 4096;
            long maxBlock = (largeTotalBytes / Block) - 1;
            var rng = new Random(1337);
            var offsets = new long[cfg.RandWrites];
            for (int i = 0; i < cfg.RandWrites; i++)
                offsets[i] = ((long)rng.Next((int)maxBlock)) * Block;

            var buf = new byte[Block];
            FillPattern(buf, 0xFEEDFACEUL);
            var latUs = new double[cfg.RandWrites];
            double tickToUs = 1_000_000.0 / Stopwatch.Frequency;
            var totalSw = Stopwatch.StartNew();
            using (var fs = new FileStream(largePath, FileMode.Open, FileAccess.Write, FileShare.None, Block, FileOptions.RandomAccess))
            {
                for (int i = 0; i < cfg.RandWrites; i++)
                {
                    buf[0] = (byte)(i & 0xFF);
                    long t0 = Stopwatch.GetTimestamp();
                    fs.Seek(offsets[i], SeekOrigin.Begin);
                    fs.Write(buf, 0, Block);
                    long t1 = Stopwatch.GetTimestamp();
                    latUs[i] = (t1 - t0) * tickToUs;
                }
            }
            totalSw.Stop();
            Array.Sort(latUs);
            double sec = totalSw.Elapsed.TotalSeconds;
            double mib = (double)cfg.RandWrites * Block / (1024.0 * 1024.0);
            results.Add(new BenchMetric
            {
                Name = string.Format("Large Rand Write 4K ({0})", cfg.RandWrites),
                Category = "LargeFile",
                ElapsedMs = totalSw.Elapsed.TotalMilliseconds,
                Rate = cfg.RandWrites / sec,
                Unit = "IOPS",
                ExtraThroughputMiBs = mib / sec,
                P50Us = Percentile(latUs, 0.50),
                P99Us = Percentile(latUs, 0.99),
                Detail = string.Format("p50={0:F0}us p99={1:F0}us", Percentile(latUs, 0.50), Percentile(latUs, 0.99))
            });
        }

        // 15. Small file delete
        {
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < totalSmall; i++)
            {
                File.Delete(smallPaths[i]);
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("Small Delete ({0} files)", totalSmall),
                Category = "SmallFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = totalSmall / sec,
                Unit = "files/s",
                Detail = string.Format("{0} files", totalSmall)
            });
        }

        // 16. Medium file delete
        {
            var sw = Stopwatch.StartNew();
            for (int i = 0; i < cfg.MediumFiles; i++)
            {
                File.Delete(medPaths[i]);
            }
            sw.Stop();
            double sec = sw.Elapsed.TotalSeconds;
            results.Add(new BenchMetric
            {
                Name = string.Format("Medium Delete ({0} files)", cfg.MediumFiles),
                Category = "MediumFile",
                ElapsedMs = sw.Elapsed.TotalMilliseconds,
                Rate = cfg.MediumFiles / sec,
                Unit = "files/s",
                Detail = string.Format("{0} files", cfg.MediumFiles)
            });
        }

        // Cleanup remaining large file & empty subdirs (outside timed metrics)
        if (File.Exists(largePath)) File.Delete(largePath);

        return results;
    }
}
'@

if (-not ("VfsBenchRunner" -as [type])) {
    Add-Type -TypeDefinition $csharpSource -Language CSharp
}

function Invoke-TargetBench {
    param(
        [string]$RootPath,
        [string]$Label,
        [hashtable]$CfgHash,
        [int]$ThreadCount,
        [bool]$KeepDir
    )

    if (-not (Test-Path -LiteralPath $RootPath)) {
        throw "Target path does not exist: $RootPath"
    }

    $runId = "_vfs_bench_" + (Get-Date -Format "yyyyMMdd_HHmmss_") + ([Guid]::NewGuid().ToString("N").Substring(0, 6))
    $benchDir = Join-Path $RootPath $runId

    $bcfg = New-Object BenchConfig
    $bcfg.SmallDirs        = $CfgHash.SmallDirs
    $bcfg.SmallFilesPerDir = $CfgHash.SmallFilesPerDir
    $bcfg.SmallFileBytes   = $CfgHash.SmallFileBytes
    $bcfg.MediumFiles      = $CfgHash.MediumFiles
    $bcfg.MediumFileBytes  = $CfgHash.MediumFileBytes
    $bcfg.LargeFileMB      = $CfgHash.LargeFileMB
    $bcfg.RandReads        = $CfgHash.RandReads
    $bcfg.RandWrites       = $CfgHash.RandWrites
    $bcfg.EnumPasses       = $CfgHash.EnumPasses
    $bcfg.StatPasses       = $CfgHash.StatPasses
    $bcfg.MetaOpsCount     = $CfgHash.MetaOpsCount
    $bcfg.Threads          = $ThreadCount

    Write-Host ("`n=== Running [{0}] on {1} (profile={2}, threads={3}) ===" -f $Label, $RootPath, $Profile, $ThreadCount) -ForegroundColor Cyan
    $totalSw = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $metrics = [VfsBenchRunner]::RunSuite($benchDir, $bcfg)
        $totalSw.Stop()
        Write-Host ("Completed [{0}] in {1:F2}s" -f $Label, $totalSw.Elapsed.TotalSeconds) -ForegroundColor Green
        return [PSCustomObject]@{
            Label      = $Label
            Path       = $RootPath
            Profile    = $Profile
            Threads    = $ThreadCount
            TotalSec   = [math]::Round($totalSw.Elapsed.TotalSeconds, 3)
            Metrics    = $metrics
        }
    }
    finally {
        if (-not $KeepDir -and (Test-Path -LiteralPath $benchDir)) {
            try {
                Remove-Item -LiteralPath $benchDir -Recurse -Force -ErrorAction Stop
            } catch {
                Write-Warning "Failed to clean up ${benchDir}: $_"
            }
        } elseif ($KeepDir) {
            Write-Host "Kept temp benchmark dir: $benchDir" -ForegroundColor Yellow
        }
    }
}

$baseResult = Invoke-TargetBench -RootPath $Baseline -Label $BaselineLabel -CfgHash $cfg -ThreadCount $Threads -KeepDir:$Keep
$cmpResult  = $null
if (-not [string]::IsNullOrWhiteSpace($Compare)) {
    $cmpResult = Invoke-TargetBench -RootPath $Compare -Label $CompareLabel -CfgHash $cfg -ThreadCount $Threads -KeepDir:$Keep
}

Write-Host ""
if ($null -eq $cmpResult) {
    $rows = foreach ($m in $baseResult.Metrics) {
        [PSCustomObject]@{
            Benchmark  = $m.Name
            TimeMs     = [math]::Round($m.ElapsedMs, 1)
            Rate       = ("{0:N1} {1}" -f $m.Rate, $m.Unit)
            Detail     = $m.Detail
        }
    }
    $rows | Format-Table -AutoSize
} else {
    $rows = for ($i = 0; $i -lt $baseResult.Metrics.Count; $i++) {
        $a = $baseResult.Metrics[$i]
        $b = $cmpResult.Metrics[$i]
        $effPct = if ($a.Rate -gt 0) { ($b.Rate / $a.Rate) * 100.0 } else { 0.0 }
        $slowdown = if ($b.Rate -gt 0) { $a.Rate / $b.Rate } else { 0.0 }
        [PSCustomObject]@{
            Benchmark              = $a.Name
            "$BaselineLabel (ms)"  = [math]::Round($a.ElapsedMs, 1)
            "$BaselineLabel Rate"  = ("{0:N1} {1}" -f $a.Rate, $a.Unit)
            "$CompareLabel (ms)"   = [math]::Round($b.ElapsedMs, 1)
            "$CompareLabel Rate"   = ("{0:N1} {1}" -f $b.Rate, $b.Unit)
            "VFS/Native"           = ("{0:F1}%" -f $effPct)
            "Slowdown"             = ("{0:F2}x" -f $slowdown)
        }
    }
    $rows | Format-Table -AutoSize

    # Geometric mean of VFS/Native efficiency ratios
    $logSum = 0.0
    $n = $baseResult.Metrics.Count
    for ($i = 0; $i -lt $n; $i++) {
        $r = $cmpResult.Metrics[$i].Rate / $baseResult.Metrics[$i].Rate
        $logSum += [math]::Log([math]::Max($r, 1e-9))
    }
    $geoMeanPct = [math]::Exp($logSum / $n) * 100.0
    Write-Host ("Summary: {0} total={1:F2}s | {2} total={3:F2}s | Geometric mean efficiency={4:F1}% (avg slowdown {5:F2}x)" -f `
        $BaselineLabel, $baseResult.TotalSec, $CompareLabel, $cmpResult.TotalSec, $geoMeanPct, (100.0 / $geoMeanPct)) -ForegroundColor Yellow

    # Print latency details for random I/O tests
    Write-Host "`nRandom 4K I/O Latency Details:" -ForegroundColor Cyan
    for ($i = 0; $i -lt $n; $i++) {
        $a = $baseResult.Metrics[$i]
        $b = $cmpResult.Metrics[$i]
        if ($a.P50Us -gt 0 -or $b.P50Us -gt 0) {
            Write-Host ("  {0,-28} | {1}: p50={2,6:F0}us p99={3,6:F0}us | {4}: p50={5,6:F0}us p99={6,6:F0}us" -f `
                $a.Name, $BaselineLabel, $a.P50Us, $a.P99Us, $CompareLabel, $b.P50Us, $b.P99Us)
        }
    }
}

if (-not [string]::IsNullOrWhiteSpace($JsonOut)) {
    $payload = [PSCustomObject]@{
        Timestamp = (Get-Date).ToString("o")
        Machine   = $env:COMPUTERNAME
        Profile   = $Profile
        Threads   = $Threads
        Baseline  = $baseResult
        Compare   = $cmpResult
    }
    $payload | ConvertTo-Json -Depth 6 | Set-Content -Path $JsonOut -Encoding UTF8
    Write-Host ("Saved JSON report to: {0}" -f $JsonOut) -ForegroundColor Green
}
