# Embedded in the GUI. Only the settings page calls this script.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$name = 'dedupfs-gui-' + $sid
$source = 'dev.dedupfs.gui'
$exe = $env:DEDUPFS_STARTUP_EXE
$mode = $env:DEDUPFS_STARTUP_MODE
$runKey = 'Software\Microsoft\Windows\CurrentVersion\Run'
$runName = 'dedupfs-gui'
$hkcu = [Microsoft.Win32.Registry]::CurrentUser
$run = $hkcu.OpenSubKey($runKey)
$entry = if ($run) { $run.GetValue($runName); $run.Close() }
if ($entry -and $entry -notmatch '^"[^"]+" --startup(-background)?$') {
    throw 'Another program owns the dedupfs-gui Run entry.'
}

$service = New-Object -ComObject Schedule.Service
$service.Connect()
$root = $service.GetFolder('\')
$task = $null
try { $task = $root.GetTask($name) }
catch { if ($_.Exception.HResult -ne -2147024894) { throw } } # file not found
if ($task -and $task.Definition.RegistrationInfo.Source -ne $source) {
    throw 'Another program owns this scheduled task.'
}

function Remove-DedupfsRunEntry {
    if ($entry) {
        $key = $hkcu.OpenSubKey($runKey, $true)
        $key.DeleteValue($runName, $false)
        $key.Close()
    }
}

if ($mode -eq 'off') {
    if ($task) { $root.DeleteTask($name, 0) }
    Remove-DedupfsRunEntry
    'off'
} elseif ($mode -eq 'query') {
    if ($task) {
        $action = $task.Definition.Actions.Item(1)
        if (!$task.Enabled -or $action.Path -ne $exe) { 'stale' }
        elseif ($action.Arguments -eq '--startup-background') { 'task-background' }
        elseif ($action.Arguments -eq '--startup') { 'task-window' }
        else { 'stale' }
    } elseif ($entry) {
        if ($entry -eq ('"' + $exe + '" --startup-background')) { 'run-background' }
        elseif ($entry -eq ('"' + $exe + '" --startup')) { 'run-window' }
        else { 'stale' }
    } else { 'off' }
} else {
    $arg = if ($mode -eq 'background') { '--startup-background' } else { '--startup' }
    $def = $service.NewTask(0)
    $def.RegistrationInfo.Source = $source
    $def.Principal.UserId = $sid
    $def.Principal.LogonType = 3 # InteractiveToken
    $def.Principal.RunLevel = 0 # LeastPrivilege
    $def.Settings.DisallowStartIfOnBatteries = $false
    $def.Settings.StopIfGoingOnBatteries = $false
    $def.Settings.ExecutionTimeLimit = 'PT0S'
    $def.Settings.Priority = 5 # Normal priority for the mount daemons
    $trigger = $def.Triggers.Create(9) # At logon, no delay
    $trigger.UserId = $sid
    $action = $def.Actions.Create(0)
    $action.Path = $exe
    $action.Arguments = $arg
    try {
        $null = $root.RegisterTaskDefinition($name, $def, 6, $sid, $null, 3)
    } catch {
        # Some policies deny task registration. Never leave two startup sources.
        $command = '"' + $exe + '" ' + $arg
        if ($task -or $command.Length -gt 260) { throw }
        $key = $hkcu.CreateSubKey($runKey)
        $key.SetValue($runName, $command)
        $key.Close()
        'run-' + $mode
        return
    }
    Remove-DedupfsRunEntry
    'task-' + $mode
}
