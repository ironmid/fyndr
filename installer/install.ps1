# Fyndr installer (per-user, no admin needed).
#   - copies fyndr.exe to %LOCALAPPDATA%\Programs\Fyndr
#   - adds that folder to the user PATH
#   - creates Desktop + Start Menu shortcuts
#   - keeps the background watcher setting; -Autostart switches it on (default off)
#   - installs the AI-agent skill for agents whose skills folder exists
param(
    [switch]$Autostart,
    [switch]$Quiet
)
$ErrorActionPreference = 'Stop'

$src = $PSScriptRoot
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Fyndr'

function Find-Source([string]$name) {
    $p = Join-Path $src $name
    if (Test-Path $p) { return $p }
    throw "Missing file next to installer: $name"
}

# Stop running instances so the exes can be replaced.
Get-Process -Name 'fyndr', 'fyndr-gui' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 600

New-Item -ItemType Directory -Force -Path $dir | Out-Null
foreach ($f in 'fyndr.exe', 'uninstall.ps1') {
    Copy-Item -LiteralPath (Find-Source $f) -Destination (Join-Path $dir $f) -Force
}
# Older versions had a separate GUI exe and started the watcher through wscript.exe + a .vbs.
$oldGui = Join-Path $dir 'fyndr-gui.exe'
Remove-Item -LiteralPath (Join-Path $dir 'fyndr-watch.vbs'), $oldGui -Force -ErrorAction SilentlyContinue
$exe = Join-Path $dir 'fyndr.exe'

# --- PATH (user scope) ---
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
$cur = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
$parts = @($cur -split ';' | Where-Object { $_ })
if ($parts -notcontains $dir) {
    $key.SetValue('Path', (($parts + $dir) -join ';'), 'ExpandString')
}
$key.Close()
Add-Type -Namespace Win32 -Name Native -MemberDefinition '[DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint flags, uint timeout, out UIntPtr result);'
$res = [UIntPtr]::Zero
[void][Win32.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)

# --- Shortcuts ---
$ws = New-Object -ComObject WScript.Shell
foreach ($folder in @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('Programs'))) {
    $lnk = $ws.CreateShortcut((Join-Path $folder 'Fyndr.lnk'))
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $dir
    $lnk.IconLocation = "$exe,0"
    $lnk.Description = 'Fyndr - instant file search'
    $lnk.Save()
}
# Taskbar pins made with the old GUI exe would point at a missing file.
$pins = Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'
foreach ($pin in Get-ChildItem -Path $pins -Filter '*.lnk' -ErrorAction SilentlyContinue) {
    $lnk = $ws.CreateShortcut($pin.FullName)
    if ($lnk.TargetPath -eq $oldGui) {
        $lnk.TargetPath = $exe
        $lnk.IconLocation = "$exe,0"
        $lnk.Save()
    }
}

# --- Autostart watcher ---
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$approved = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$state = (Get-ItemProperty -Path $approved -Name 'Fyndr' -ErrorAction SilentlyContinue).Fyndr
# An odd first byte means the user switched the entry off in Windows "Startup apps".
$switchedOff = $state -and ($state[0] -band 1)
$background = $Autostart -or
    (-not $switchedOff -and $null -ne (Get-ItemProperty -Path $run -Name 'Fyndr' -ErrorAction SilentlyContinue))
if ($background) {
    Set-ItemProperty -Path $run -Name 'Fyndr' -Value "`"$exe`" --background"
}

# --- Add/Remove Programs entry ---
$version = (& $exe --version) -replace '^fyndr\s+', ''
$uk = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Fyndr'
New-Item -Path $uk -Force | Out-Null
$props = @{
    DisplayName     = 'Fyndr'
    DisplayVersion  = $version
    Publisher       = 'ironbabatekkral'
    InstallLocation = $dir
    DisplayIcon     = $exe
    UninstallString = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$dir\uninstall.ps1`""
}
foreach ($k in $props.Keys) { Set-ItemProperty -Path $uk -Name $k -Value $props[$k] }
Set-ItemProperty -Path $uk -Name 'NoModify' -Value 1 -Type DWord
Set-ItemProperty -Path $uk -Name 'NoRepair' -Value 1 -Type DWord

# --- AI agent skill ---
$skill = @((Join-Path $src 'SKILL.md'), (Join-Path $src 'skills\fyndr\SKILL.md')) | Where-Object { Test-Path $_ } | Select-Object -First 1
$agentSkillRoots = @(
    (Join-Path $HOME '.omp\agent\skills'),
    (Join-Path $HOME '.agents\skills'),
    (Join-Path $HOME '.claude\skills')
)
$installedSkills = @()
if ($skill) {
    foreach ($root in $agentSkillRoots) {
        if (Test-Path (Split-Path $root -Parent)) {
            $target = Join-Path $root 'fyndr'
            New-Item -ItemType Directory -Force -Path $target | Out-Null
            Copy-Item -LiteralPath $skill -Destination (Join-Path $target 'SKILL.md') -Force
            $installedSkills += $target
        }
    }
}

# --- Start the watcher, or just build the first index ---
$firstIndex = -not (Test-Path (Join-Path $env:LOCALAPPDATA 'fyndr\index.bin'))
if ($background) {
    Start-Process -FilePath $exe -ArgumentList '--background' -WindowStyle Hidden
} elseif ($firstIndex) {
    Start-Process -FilePath $exe -ArgumentList 'index' -WindowStyle Hidden
}

$msg = "Fyndr $version installed to:`n$dir`n`n" +
    "- Open a NEW terminal and run: fyndr search report`n" +
    "- Desktop shortcut: Fyndr`n" +
    $(if ($firstIndex) { "- The first index (about 30 s) is being built in the background.`n" } else { '' }) +
    $(if ($installedSkills.Count) { "- AI skill installed: " + ($installedSkills -join ', ') } else { '' })
if ($Quiet) {
    Write-Output $msg
} else {
    Add-Type -AssemblyName System.Windows.Forms
    [void][System.Windows.Forms.MessageBox]::Show($msg, 'Fyndr Setup', 'OK', 'Information')
}
