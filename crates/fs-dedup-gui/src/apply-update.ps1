# Embedded by update.rs. No paths or release data are interpolated into PowerShell code.
$ErrorActionPreference = 'Stop'
$target = $env:DEDUPFS_UPDATE_TARGET
$replacement = $env:DEDUPFS_UPDATE_REPLACEMENT
$backup = $env:DEDUPFS_UPDATE_BACKUP
$notice = $env:DEDUPFS_UPDATE_NOTICE
$root = [IO.Path]::GetDirectoryName($notice)
$nonce = [guid]::NewGuid().ToString('N')
$ready = [IO.Path]::Combine($root, $nonce + '.ready')
$version = $env:DEDUPFS_UPDATE_VERSION
$expected = $env:DEDUPFS_UPDATE_HASH
$info = $env:DEDUPFS_UPDATE_JSON
$parentId = [int]$env:DEDUPFS_UPDATE_PARENT
Get-ChildItem Env:DEDUPFS_UPDATE_* | Remove-Item

function Write-UpdateLog([string]$message) {
    try { Add-Content -LiteralPath (Join-Path $root 'update.log') -Value ('[{0}] {1}' -f (Get-Date -Format s), $message) } catch {}
}

$oldMoved = $false
$installed = $false
$child = $null
try {
    $parent = Get-Process -Id $parentId -ErrorAction SilentlyContinue
    if ($parent -and !$parent.WaitForExit(30000)) { throw 'GUI did not exit' }
    if ((Get-FileHash -LiteralPath $replacement -Algorithm SHA256).Hash -ne $expected) {
        throw 'Replacement checksum mismatch'
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    while ($true) {
        try { [IO.File]::Move($target, $backup); break }
        catch [IO.IOException] {
            if ([DateTime]::UtcNow -ge $deadline -or [IO.File]::Exists($backup)) { throw }
            Start-Sleep -Milliseconds 250
        }
    }
    $oldMoved = $true
    [IO.File]::Move($replacement, $target)
    $installed = $true

    # Deny writes and renames between the final hash check and process creation.
    $file = [IO.File]::OpenRead($target)
    try {
        if ((Get-FileHash -InputStream $file -Algorithm SHA256).Hash -ne $expected) {
            throw 'Installed checksum mismatch'
        }
        if ([Diagnostics.FileVersionInfo]::GetVersionInfo($target).ProductVersion -cne $version) {
            throw 'Installed version mismatch'
        }
        [IO.File]::WriteAllText($notice, $info)
        $child = Start-Process -FilePath $target -ArgumentList @('--update-health', $nonce) -PassThru
    } finally { $file.Dispose() }

    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    while (![IO.File]::Exists($ready)) {
        if ($child.HasExited -or [DateTime]::UtcNow -ge $deadline) { throw 'GUI startup failed or timed out' }
        Start-Sleep -Milliseconds 200
    }
    if ([IO.File]::ReadAllText($ready) -cne ($child.Id.ToString() + ' ' + $version) -or $child.HasExited) {
        throw 'Invalid startup confirmation'
    }
    Write-UpdateLog ('Started ' + $version)
    try { [IO.File]::Delete($backup) } catch { Write-UpdateLog ('Retained in-use backup ' + $backup) }
} catch {
    Write-UpdateLog ('Update failed: ' + $_.Exception.Message)
    if ($child -and !$child.HasExited) {
        try { $child.Kill() } catch { if (!$child.HasExited) { throw } }
        $child.WaitForExit()
    }
    if ($installed) {
        [IO.File]::Move($target, $replacement)
        try { [IO.File]::Delete($notice) } catch {}
    }
    if ($oldMoved) { [IO.File]::Move($backup, $target) }
    if (!$parent -or $parent.HasExited) { Start-Process -FilePath $target }
    exit 1
} finally {
    try { [IO.File]::Delete($ready) } catch {}
    try { [IO.File]::Delete($replacement) } catch {}
}
