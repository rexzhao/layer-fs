# MoveFileExW comparison only. Large directory renames can be slow. The GUI uses handle-based rename.
# Same-directory Win32 rename. Use absolute paths, e.g. .\Rename-DedupItem.ps1 'T:\Old' 'New'
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][string]$LiteralPath,
    [Parameter(Mandatory)][string]$NewName
)

if ($LiteralPath -notmatch '^[A-Za-z]:[\\/].+' -or $LiteralPath -match '[\\/]$' -or
    $LiteralPath.Substring(2).Contains(':') -or $LiteralPath -match '[\\/]\.{1,2}([\\/]|$)') {
    throw 'Expected an absolute drive path to a file or directory.'
}
if (!$NewName -or $NewName.Length -gt 255 -or $NewName.IndexOfAny([IO.Path]::GetInvalidFileNameChars()) -ge 0 -or
    $NewName -match '[. ]$|^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9]) *(\.|$)') {
    throw 'Expected one valid Windows name.'
}
$destination = [IO.Path]::Combine([IO.Path]::GetDirectoryName($LiteralPath), $NewName)
if (!$PSCmdlet.ShouldProcess($LiteralPath, "Rename to $destination")) { return }
if (-not ('DedupRename' -as [type])) {
    Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
public static class DedupRename {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, ExactSpelling=true, SetLastError=true)]
    public static extern bool MoveFileExW(string from, string to, uint flags);
}
'@
}
$timer = [Diagnostics.Stopwatch]::StartNew()
if (![DedupRename]::MoveFileExW($LiteralPath, $destination, 0)) {
    throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error())
}
$timer.Stop()
$timer.Elapsed.TotalMilliseconds
