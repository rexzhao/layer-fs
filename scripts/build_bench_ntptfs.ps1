# Run from an x64 VS developer PowerShell with a local checkout of WinFsp v2.2.
param(
    [Parameter(Mandatory)] [string] $WinFspSource,
    [Parameter(Mandatory)] [string] $BuildDir
)
$ErrorActionPreference = 'Stop'
$src = (Resolve-Path -LiteralPath $WinFspSource).Path
$nt = Join-Path $src 'tst\ntptfs'
$mem = Join-Path $src 'tst\memfs'
$dll = "${env:ProgramFiles(x86)}\WinFsp\bin\winfsp-x64.dll"
[void][IO.Directory]::CreateDirectory($BuildDir)
Push-Location -LiteralPath $BuildDir
try {
    # A runtime-only installation has no import library. Generate one locally.
    $exports = dumpbin.exe /nologo /exports $dll | ForEach-Object {
        if ($_ -match '^\s*\d+\s+[0-9A-F]+\s+[0-9A-F]+\s+(Fsp\w+)') { $Matches[1] }
    }
    if ($LASTEXITCODE -or !$exports) { throw 'Cannot read WinFsp exports' }
    @('LIBRARY winfsp-x64.dll', 'EXPORTS') + $exports | Set-Content -Encoding ascii winfsp.def
    lib.exe /nologo /machine:x64 /def:winfsp.def /out:winfsp.lib
    if ($LASTEXITCODE) { throw 'Cannot build import library' }
    cl.exe /nologo /O2 /MT /EHsc /DNDEBUG /DUNICODE /D_UNICODE /I "$src\inc" /I $nt /I $mem `
        /Fe:bench_ntptfs.exe "$PSScriptRoot\bench_ntptfs.c" "$nt\ptfs.c" "$nt\lfs.c" `
        "$mem\memfs.cpp" winfsp.lib ntdll.lib advapi32.lib
    if ($LASTEXITCODE) { throw 'Cannot build passthrough benchmark' }
} finally {
    Pop-Location
}
