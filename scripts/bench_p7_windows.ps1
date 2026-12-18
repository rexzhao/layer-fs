# pwsh, disposable test directory only. For callback timings start one isolated
# mount with DEDUPFS_PROFILE_IO=1 and pass that build's CLI in -Exe.
param(
    [Parameter(Mandatory)][string]$Root,
    [string]$Exe,
    [switch]$TestRelativeOpen,
    [ValidateSet('DotNet','PowerShell')][string]$ProbeOnly,
    [ValidateRange(10,10000)][int]$Count = 100
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
if ($ProbeOnly) {
    try {
        $paths = if ($ProbeOnly -eq 'DotNet') {
            [IO.Directory]::GetFileSystemEntries($Root,'*',[IO.SearchOption]::AllDirectories)
        } else { (Get-ChildItem -LiteralPath $Root -Recurse -Force).FullName }
        @{paths=$paths} | ConvertTo-Json -Compress
    } catch { @{error=$_.Exception.GetBaseException().Message} | ConvertTo-Json -Compress }
    exit
}
New-Item -ItemType Directory -Path $Root | Out-Null
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Diagnostics;
using System.ComponentModel;
using Microsoft.Win32.SafeHandles;

public static class P7Move {
    [DllImport("kernel32", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern bool MoveFileExW(string src, string dst, uint flags);
    [DllImport("kernel32", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share,
        IntPtr sa, uint disposition, uint attrs, IntPtr template);
    [DllImport("kernel32", SetLastError=true)]
    static extern bool SetFileInformationByHandle(SafeFileHandle file, int kind, byte[] info, uint size);

    static void ByHandle(string src, string dst) {
        using var h = CreateFileW(src, 0x10000, 7, IntPtr.Zero, 3, 0, IntPtr.Zero);
        if (h.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
        var name = System.Text.Encoding.Unicode.GetBytes(dst);
        int length = IntPtr.Size * 2;
        var info = new byte[length + 4 + name.Length + 2];
        BitConverter.GetBytes(name.Length).CopyTo(info, length);
        name.CopyTo(info, length + 4);
        if (!SetFileInformationByHandle(h, 3, info, (uint)info.Length))
            throw new Win32Exception(Marshal.GetLastWin32Error());
    }

    public static double[] Measure(string dir, int n, string api) {
        var ms = new double[n];
        for (int i=0; i<n; i++) {
            string src = Path.Combine(dir, i.ToString()), dst = src+".ren";
            long start = Stopwatch.GetTimestamp();
            switch(api) {
                case "File.Move": File.Move(src, dst); break;
                case "MoveFileExW":
                    if (!MoveFileExW(src, dst, 2)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    break;
                case "ByHandle": ByHandle(src, dst); break;
                default: throw new ArgumentException(api);
            }
            ms[i] = Stopwatch.GetElapsedTime(start).TotalMilliseconds;
        }
        Array.Sort(ms);
        return ms;
    }
}
'@

function Get-CallbackSample {
    if (!$Exe) { return @{} }
    $rows = (& $Exe mounts | ConvertFrom-Json -AsHashtable -NoEnumerate)
    if ($rows.Count -ne 1 -or !$rows[0].runtime.callbacks) { throw 'Expected one profiled mount' }
    return $rows[0].runtime.callbacks
}

$tree = Join-Path $Root mini
foreach ($i in 0..9) {
    $dir = [IO.Directory]::CreateDirectory("$tree\3rd\folder$i\subdir")
    [IO.File]::WriteAllText("$dir\content.txt", "$i")
}
$stack = [Collections.Generic.Stack[string]]::new()
$stack.Push($tree)
$expected = [Collections.Generic.List[string]]::new()
while ($stack.Count) {
    foreach ($item in [IO.DirectoryInfo]::new($stack.Pop()).EnumerateFileSystemInfos()) {
        $expected.Add($item.FullName)
        if ($item -is [IO.DirectoryInfo]) { $stack.Push($item.FullName) }
    }
}
if ($expected.Count -ne 31) { throw "Explicit enumeration returned $($expected.Count)" }
$result = [ordered]@{ Explicit = $expected.Count }
foreach ($kind in 'DotNet','PowerShell') {
    if ($kind -eq 'DotNet' -and !$TestRelativeOpen) { continue }
    # A relative directory open on a network volume can wait inside the OS.
    # Bound just this read-only probe, leaving the mount and writer untouched.
    $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.CreateNoWindow = $true
    foreach ($arg in '-NoProfile','-File',$PSCommandPath,'-Root',$tree,'-ProbeOnly',$kind) {
        $info.ArgumentList.Add($arg)
    }
    $child = [Diagnostics.Process]::Start($info)
    try {
        $output = $child.StandardOutput.ReadToEndAsync()
        $errors = $child.StandardError.ReadToEndAsync()
        if (!$child.WaitForExit(10000)) {
            $child.Kill()
            $result[$kind] = 'timeout'
            continue
        }
        if ($child.ExitCode) { throw $errors.Result }
        $report = $output.Result | ConvertFrom-Json
        if ($report.error) { $result[$kind] = $report.error }
        elseif (!$report.paths -or (Compare-Object $expected $report.paths -CaseSensitive)) {
            $result[$kind] = 'different paths'
        } else { $result[$kind] = $report.paths.Count }
    } finally { $child.Dispose() }
}
foreach ($api in 'File.Move','MoveFileExW','ByHandle') {
    $dir = [IO.Directory]::CreateDirectory((Join-Path $Root $api)).FullName
    for ($i=0; $i -lt $Count; $i++) { [IO.File]::WriteAllText("$dir\$i", "$i") }
    $before = Get-CallbackSample
    $ms = [P7Move]::Measure($dir,$Count,$api)
    $after = Get-CallbackSample
    $delta = @{}
    foreach ($key in $after.Keys) {
        $calls = $after[$key][0] - $before[$key][0]
        if ($calls) { $delta[$key] = @($calls, (($after[$key][1] - $before[$key][1]) / 1e6)) }
    }
    for ($i=0; $i -lt $Count; $i++) {
        if ([IO.File]::Exists("$dir\$i") -or [IO.File]::ReadAllText("$dir\$i.ren") -cne "$i") {
            throw "Rename mismatch at $i"
        }
    }
    $result[$api] = @{
        p50=$ms[[math]::Floor($Count*0.5)]
        p95=$ms[[math]::Floor($Count*0.95)]
        mean=($ms | Measure-Object -Average).Average
        callsAndMs=$delta
    }
}
$result | ConvertTo-Json -Depth 6 -Compress
