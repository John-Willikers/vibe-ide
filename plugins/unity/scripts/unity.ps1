# Helper of the Vibe IDE Unity plugin, for Windows (scripts/unity.sh is the
# Linux/macOS one). Written for Windows PowerShell 5.1. It drives the Unity
# CLI (`unity`).
#
#   unity.ps1 check                      Setup: are the Editor versions the
#                                        projects in $env:VIBE_PROJECTS name installed?
#   unity.ps1 install                    Setup: install the missing ones
#   unity.ps1 auth-check                 Setup: signed in to Unity? (prints the account)
#   unity.ps1 auth-login                 Setup: sign in (opens the browser)
#   unity.ps1 license-check              Setup: does this computer have a Unity license?
#   unity.ps1 license-activate           Setup: get the free Personal license
#   unity.ps1 hub-check                  Setup: where is Unity Hub? (prints the exe)
#   unity.ps1 hub-install                Setup: install Unity Hub (winget)
#   unity.ps1 cli-install                Setup: install the Unity CLI (winget)
#   unity.ps1 lfs-install                Setup: install Git LFS (winget)
#   unity.ps1 open <project>             Run: open the project in its Editor
#   unity.ps1 play <project> [scene]     Run: open <scene> (if given) in the
#                                        running Editor, then enter Play mode
#   unity.ps1 build <project> <target> <output>
#                                        Run: build a player ("auto": Windows 64-bit)
#   unity.ps1 git-setup <project>        Run: Unity .gitignore + Git LFS rules
# $Target is build's player target, or play's scene (empty: the open one).
param(
    [Parameter(Position = 0)][string]$Command,
    [Parameter(Position = 1)][string]$Project,
    [Parameter(Position = 2)][string]$Target = '',
    [Parameter(Position = 3)][string]$Output = 'auto'
)

# Not 'Stop': Windows PowerShell 5.1 then turns a native command's
# redirected stderr into errors. Exit codes are checked instead.
$ErrorActionPreference = 'Continue'
$PluginDir = Split-Path -Parent $PSScriptRoot

function Fail([string]$Message) {
    [Console]::Error.WriteLine($Message)
    exit 1
}

# @{ Version; Changeset; Valid } from a project's ProjectVersion.txt, or
# $null when it has none. The file comes from the repository, so only a
# well-formed version (and changeset) is Valid, and only a Valid one ever
# reaches a `unity` command line or a path.
function Get-ProjectVersion([string]$Path) {
    $file = Join-Path $Path 'ProjectSettings\ProjectVersion.txt'
    if (-not (Test-Path -LiteralPath $file)) { return $null }
    $text = Get-Content -LiteralPath $file
    $v = $text | Select-String -Pattern '^m_EditorVersion:(.*)$' | Select-Object -First 1
    if (-not $v) { return $null }
    $version = $v.Matches[0].Groups[1].Value.Trim()
    if (-not $version) { return $null }
    $c = $text | Select-String -Pattern '^m_EditorVersionWithRevision:[^(]*\((.*)\)' | Select-Object -First 1
    $changeset = $null
    if ($c) { $changeset = $c.Matches[0].Groups[1].Value }
    $valid = ($version -cmatch '^[0-9]+\.[0-9]+\.[0-9]+[abfpx][0-9]+$') -and
        (-not $changeset -or ($changeset -cmatch '^[0-9a-f]{12}$'))
    [pscustomobject]@{ Version = $version; Changeset = $changeset; Valid = $valid }
}

function Assert-Cli {
    if (-not (Get-Command unity -ErrorAction SilentlyContinue)) {
        Fail 'The Unity CLI (unity) is not installed: install it in Settings > Server setup.'
    }
}

# Is Editor $Version installed? (`unity editors path` exits 11 when not.)
function Test-Editor([string]$Version) {
    & unity editors path $Version *> $null
    return $LASTEXITCODE -eq 0
}

# The projects whose ProjectVersion.txt isn't a Unity version (filled by
# Get-Needed).
$script:Unrecognised = @()

# The versions the projects enabling the plugin need ($env:VIBE_PROJECTS is
# joined like PATH), each once; unrecognised ones go to $script:Unrecognised.
function Get-Needed {
    $seen = @{}
    $list = @()
    $projects = @()
    $script:Unrecognised = @()
    if ($env:VIBE_PROJECTS) { $projects = $env:VIBE_PROJECTS -split ';' }
    foreach ($p in $projects) {
        if (-not $p) { continue }
        $pv = Get-ProjectVersion $p
        if ($pv -and -not $pv.Valid) {
            $script:Unrecognised += $p
            continue
        }
        if ($pv -and -not $seen.ContainsKey($pv.Version)) {
            $seen[$pv.Version] = $true
            $list += $pv
        }
    }
    return $list
}

function Invoke-Check {
    Assert-Cli
    $env:UNITY_NON_INTERACTIVE = '1'
    $have = @()
    $missing = @()
    $needed = Get-Needed
    if ($script:Unrecognised.Count -gt 0) {
        Write-Output ('Unrecognised Editor version in ' + ($script:Unrecognised -join ', '))
        exit 1
    }
    foreach ($pv in $needed) {
        if (Test-Editor $pv.Version) { $have += $pv.Version } else { $missing += $pv.Version }
    }
    if ($missing.Count -gt 0) {
        Write-Output ('Missing Unity Editor: ' + ($missing -join ', '))
        exit 1
    }
    if ($have.Count -gt 0) {
        Write-Output ('Unity Editor ' + ($have -join ', ') + ' installed')
    } else {
        Write-Output 'No Unity project names an Editor version yet'
    }
    exit 0
}

function Invoke-Install {
    Assert-Cli
    # No prompts (and --yes --accept-eula below): a question in the setup
    # terminal would stop the install.
    $env:UNITY_NON_INTERACTIVE = '1'
    $needed = Get-Needed
    foreach ($p in $script:Unrecognised) {
        Write-Output "Unrecognised Editor version in ${p}: skipped"
    }
    foreach ($pv in $needed) {
        if (Test-Editor $pv.Version) {
            Write-Output "Unity $($pv.Version) is installed."
            continue
        }
        Write-Output "Installing Unity $($pv.Version)..."
        Write-Output 'This downloads about 5-10 GB and can take 20 minutes or more: leave this window open until it says done.'
        if ($pv.Changeset) {
            & unity install $pv.Version -c $pv.Changeset --yes --accept-eula
        } else {
            & unity install $pv.Version --yes --accept-eula
        }
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        # The Editor's own Software Terms, so it opens without their dialog.
        & unity terms accept $pv.Version --yes
        if ($LASTEXITCODE -ne 0) {
            Write-Output "(Couldn't accept the Editor's terms here: the Editor asks when it first opens.)"
        }
        Write-Output "Unity $($pv.Version) is installed: done."
    }
    exit 0
}

# Exit codes of the Unity CLI (1.4) the account and license steps tell
# apart: 3 is "not signed in", 6 "the licensing client can't run".
$NotSignedIn = 3
$NoLicensingClient = 6

# The JSON a `unity ... --json` command printed, or $null when it isn't.
function Read-Json([object[]]$Lines) {
    $text = ($Lines | ForEach-Object { "$_" }) -join "`n"
    if (-not $text.Trim()) { return $null }
    try { return $text | ConvertFrom-Json } catch { return $null }
}

# The account to show from `unity auth status --json`'s data.account (a
# string, or an object with an email or a name).
function Get-AccountName($Json) {
    if (-not $Json -or -not $Json.data) { return $null }
    $a = $Json.data.account
    if (-not $a) { return $null }
    if ($a -is [string]) { return $a }
    foreach ($k in 'email', 'username', 'name', 'displayName', 'id') {
        if ($a.PSObject.Properties[$k] -and $a.$k) { return [string]$a.$k }
    }
    return $null
}

# Signed in: exit 0 and print the account. `unity auth status` exits 0
# signed in, 3 signed out.
function Invoke-AuthCheck {
    Assert-Cli
    $env:UNITY_NON_INTERACTIVE = '1'
    $out = & unity auth status --json 2> $null
    $code = $LASTEXITCODE
    if ($code -eq 0) {
        $who = Get-AccountName (Read-Json $out)
        if ($who) { Write-Output "Signed in as $who" } else { Write-Output 'Signed in to Unity' }
        exit 0
    }
    if ($code -eq $NotSignedIn) {
        Write-Output 'Not signed in to Unity'
    } else {
        Write-Output "The Unity CLI couldn't say whether you're signed in (exit $code)"
    }
    exit 1
}

# Opens the browser on this computer to sign in; the CLI waits for it.
function Invoke-AuthLogin {
    Assert-Cli
    Write-Output 'Signing in to Unity: your browser opens. Sign in there (or make a free account), then come back.'
    Write-Output "If no browser opens, open the link below yourself."
    & unity auth login
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Write-Output 'Signed in: done.'
    exit 0
}

# Does $Value hold a non-empty list anywhere (the licenses)?
function Test-HasEntries($Value) {
    if ($null -eq $Value) { return $false }
    if ($Value -is [string]) { return $false }
    if ($Value -is [System.Collections.IEnumerable]) {
        return @($Value).Count -gt 0
    }
    foreach ($p in $Value.PSObject.Properties) {
        if ($p.MemberType -ne 'NoteProperty') { continue }
        if (Test-HasEntries $p.Value) { return $true }
    }
    return $false
}

# A license on this computer: `unity license --json` exits 0 and its data
# lists at least one. (What it prints with no license wasn't seen yet: any
# non-empty list in data counts, an empty one or none doesn't.)
function Invoke-LicenseCheck {
    Assert-Cli
    $env:UNITY_NON_INTERACTIVE = '1'
    $out = & unity license --json 2> $null
    $code = $LASTEXITCODE
    if ($code -eq 0) {
        $json = Read-Json $out
        if ($json -and (Test-HasEntries $json.data)) {
            Write-Output 'Unity license active'
            exit 0
        }
        Write-Output 'No Unity license on this computer'
    } elseif ($code -eq $NotSignedIn) {
        Write-Output 'Sign in to Unity first'
    } elseif ($code -eq $NoLicensingClient) {
        Write-Output "The Unity licensing client can't run on this computer"
    } else {
        Write-Output "The Unity CLI couldn't list the licenses (exit $code)"
    }
    exit 1
}

$TermsUrl = 'https://unity.com/legal/editor-terms-of-service/software'

function Invoke-LicenseActivate {
    Assert-Cli
    $env:UNITY_NON_INTERACTIVE = '1'
    Write-Output 'Getting a free Unity Personal license for this computer.'
    Write-Output "By doing this you accept Unity's Personal license terms: $TermsUrl"
    & unity license activate --personal --accept-eula
    $code = $LASTEXITCODE
    if ($code -eq 0) {
        Write-Output 'Unity Personal license active: done.'
        exit 0
    }
    if ($code -eq $NotSignedIn) { Fail 'Sign in to Unity first (the Sign in to Unity button).' }
    if ($code -eq $NoLicensingClient) { Fail "The Unity licensing client can't run on this computer." }
    exit $code
}

# winget's exit codes for "nothing to do": the package is already there
# (APPINSTALLER_CLI_ERROR_PACKAGE_ALREADY_INSTALLED, 0x8A150061) or has no
# newer version (APPINSTALLER_CLI_ERROR_UPDATE_NOT_APPLICABLE, 0x8A15002B,
# what `winget install` of an installed package usually says).
$WingetAlreadyInstalled = -1978335135
$WingetNoUpgrade = -1978335189

# `winget install` package $Id, with "already installed" counted as done:
# sets $script:WingetExit to 0 then, else to winget's exit code. (Not a
# return value: winget's output would end up in it.)
$script:WingetExit = 0
function Invoke-Winget([string]$Id) {
    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        Write-Output 'winget is not on this computer: install "App Installer" from the Microsoft Store, then press Install again.'
        $script:WingetExit = 1
        return
    }
    & winget install --id $Id --exact --source winget --accept-package-agreements --accept-source-agreements
    $code = $LASTEXITCODE
    if ($code -eq $WingetAlreadyInstalled -or $code -eq $WingetNoUpgrade) {
        Write-Output "$Id is already installed."
        $code = 0
    }
    $script:WingetExit = $code
}

# The exe a registry path value points at: `"C:\x\a.exe",0` or
# `"C:\x\Uninstall a.exe" /S` -> C:\x\a.exe / C:\x\Uninstall a.exe.
function Get-ExeFromValue([string]$Value) {
    if (-not $Value) { return $null }
    $v = $Value.Trim()
    if ($v.StartsWith('"')) {
        $end = $v.IndexOf('"', 1)
        if ($end -gt 0) { return $v.Substring(1, $end - 1) }
        return $v.Trim('"')
    }
    $i = $v.ToLower().IndexOf('.exe')
    if ($i -gt 0) { return $v.Substring(0, $i + 4) }
    return $v
}

# Unity Hub.exe wherever Windows has it, or $null: first the uninstall
# entries in the registry (machine-wide, 32-bit and per-user installs, as
# winget or Unity's installer left them), then the usual folders.
function Find-UnityHub {
    $dirs = @()
    $keys = @(
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    foreach ($k in $keys) {
        $entries = Get-ItemProperty -Path $k -ErrorAction SilentlyContinue |
            Where-Object { $_.PSObject.Properties['DisplayName'] -and "$($_.DisplayName)" -like 'Unity Hub*' }
        foreach ($e in @($entries)) {
            if ($e.PSObject.Properties['InstallLocation'] -and $e.InstallLocation) {
                $dirs += "$($e.InstallLocation)".Trim().Trim('"')
            }
            foreach ($name in 'DisplayIcon', 'UninstallString') {
                if (-not $e.PSObject.Properties[$name]) { continue }
                $exe = Get-ExeFromValue "$($e.$name)"
                if ($exe) {
                    try { $dirs += Split-Path -Parent $exe } catch { }
                }
            }
        }
    }
    foreach ($base in @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramW6432)) {
        if ($base) { $dirs += Join-Path $base 'Unity Hub' }
    }
    if ($env:LOCALAPPDATA) { $dirs += Join-Path $env:LOCALAPPDATA 'Programs\Unity Hub' }
    if ($env:USERPROFILE) { $dirs += Join-Path $env:USERPROFILE 'AppData\Local\Programs\Unity Hub' }
    foreach ($d in $dirs) {
        if (-not $d) { continue }
        $exe = Join-Path $d 'Unity Hub.exe'
        if (Test-Path -LiteralPath $exe -PathType Leaf) { return $exe }
    }
    return $null
}

# Setup: Unity Hub found prints its exe (the item's detail) and exits 0.
function Invoke-HubCheck {
    $exe = Find-UnityHub
    if ($exe) {
        Write-Output $exe
        exit 0
    }
    Write-Output 'Unity Hub not found'
    exit 1
}

function Invoke-HubInstall {
    Invoke-Winget 'Unity.UnityHub'
    if ($script:WingetExit -ne 0) { exit $script:WingetExit }
    $exe = Find-UnityHub
    if ($exe) {
        Write-Output "Unity Hub is at ${exe}: done."
    } else {
        Write-Output "winget says Unity Hub is installed, but it isn't in the registry or the usual folders yet."
    }
    exit 0
}

function Invoke-WingetInstall([string]$Id) {
    Invoke-Winget $Id
    if ($script:WingetExit -eq 0) { Write-Output 'Done.' }
    exit $script:WingetExit
}

# Unity.exe of Editor $Version: from the CLI's install folder, else the
# Hub's default place; $null when not found.
function Get-EditorExe([string]$Version) {
    $dirs = @()
    $out = & unity editors path $Version 2>$null
    foreach ($line in @($out)) {
        $l = "$line".Trim()
        if ($l -and (Test-Path -LiteralPath $l)) { $dirs += $l }
    }
    $dirs += Join-Path $env:ProgramFiles "Unity\Hub\Editor\$Version"
    foreach ($d in $dirs) {
        foreach ($exe in @($d, (Join-Path $d 'Unity.exe'), (Join-Path $d 'Editor\Unity.exe'))) {
            if ($exe -like '*.exe' -and (Test-Path -LiteralPath $exe -PathType Leaf)) { return $exe }
        }
    }
    return $null
}

function Test-Pipeline([string]$Path) {
    $manifest = Join-Path $Path 'Packages\manifest.json'
    if (-not (Test-Path -LiteralPath $manifest)) { return $false }
    return [bool](Select-String -LiteralPath $manifest -SimpleMatch '"com.unity.pipeline"' -Quiet)
}

# Without the Pipeline package, the Editor has no server for `unity
# command` (and `unity mcp`) to reach.
$NoPipeline = "This project doesn't have the Unity Pipeline package, so Play and Claude's Unity tools can't reach the Editor: run the pipeline target (needs ``unity auth login``)"

function Invoke-Open {
    if (-not $Project) { Fail 'usage: unity.ps1 open <project>' }
    Assert-Cli
    $pv = Get-ProjectVersion $Project
    if (-not $pv) { Fail "$Project is not a Unity project (no ProjectSettings\ProjectVersion.txt)." }
    if (-not $pv.Valid) { Fail "Unrecognised Editor version in $Project\ProjectSettings\ProjectVersion.txt." }
    $v = $pv.Version
    if (-not (Test-Editor $v)) {
        Fail "Unity $v isn't installed. Install it in Settings > Server setup (Unity plugin), or run: unity install $v"
    }
    Write-Output "Opening $Project in Unity $v"
    # Start the Editor on its own, outside this run: the next run (Play,
    # Build...) stops this one and everything in its Job Object. A process
    # created through WMI (Win32_Process.Create) isn't in the job.
    $started = $false
    $exe = Get-EditorExe $v
    if ($exe) {
        try {
            $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
                CommandLine      = "`"$exe`" -projectPath `"$Project`""
                CurrentDirectory = $Project
            }
            if ($r.ReturnValue -eq 0) { $started = $true }
            else { Write-Output "(couldn't start $exe through WMI: error $($r.ReturnValue))" }
        } catch {
            Write-Output "(couldn't start $exe through WMI: $($_.Exception.Message))"
        }
    }
    if (-not $started) {
        Write-Output '(starting it through the Unity CLI: if the next run closes the Editor, reopen it from Unity Hub)'
        & unity open $Project
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    if (Test-Pipeline $Project) {
        Write-Output 'Waiting for the Editor to be ready...'
        & unity wait ready --project-path $Project --timeout 900
        if ($LASTEXITCODE -eq 0) {
            Write-Output "The Editor is ready: Claude's Unity tools and the play target work now."
        } else {
            Write-Output "The Editor didn't report ready (still importing?). Check its window."
        }
    } else {
        Write-Output 'The Editor is starting.'
        Write-Output "Warning: $NoPipeline"
    }
    exit 0
}

# Fails unless $Scene is a scene path the play target may open: relative,
# under Assets/, ending in .unity, no `..`, no backslash, no line break
# (Unity's asset paths use `/`), and the file exists in $Path.
function Assert-Scene([string]$Path, [string]$Scene) {
    if (-not ($Scene -clike 'Assets/*.unity')) {
        Fail "The scene must be a path under Assets/ ending in .unity, like Assets/Scenes/Main.unity (got: $Scene)."
    }
    if ($Scene.Contains('\') -or $Scene.Contains("`n") -or $Scene.Contains("`r")) {
        Fail "The scene path must use / and fit on one line (got: $Scene)."
    }
    foreach ($part in $Scene.Split('/')) {
        if ($part -eq '' -or $part -eq '.' -or $part -eq '..') {
            Fail "The scene path must not contain '..', '.' or empty parts (got: $Scene)."
        }
    }
    if (-not (Test-Path -LiteralPath (Join-Path $Path $Scene) -PathType Leaf)) {
        Fail "No scene $Scene in $Path."
    }
}

# Play mode in the Editor that has the project open, through the Unity
# Pipeline package's commands (`unity command`), after opening the scene
# ($Target) when one is given (empty: the scene already open).
#
# Confirmed in the Pipeline package's command reference (com.unity.pipeline
# 1.2, docs.unity3d.com/Packages/com.unity.pipeline@1.2/manual/commands/):
# - `scene open --path <path>` opens a scene (the path relative to the
#   project's Assets/; the Assets/ prefix and .unity are optional). It is
#   blocked in Play mode, and refuses to replace a scene with unsaved
#   changes unless --save or --discard is given: neither is passed, so the
#   user's changes are never saved or dropped behind their back.
# - `editor.playmode stop` succeeds in Edit mode too ("Already in edit
#   mode."), and `editor.playmode start` in Play mode ("Already in play
#   mode.").
# - `editor status` answers when an Editor with the Pipeline server has the
#   project open, and fails otherwise.
# Not yet run against a real Editor (see docs/plugins.md).
function Invoke-Play {
    if (-not $Project) { Fail 'usage: unity.ps1 play <project> [scene]' }
    $scene = $Target
    if ($scene) { Assert-Scene $Project $scene }
    if (-not (Test-Pipeline $Project)) { Fail "$NoPipeline." }
    Assert-Cli
    & unity command --project-path $Project editor status *> $null
    if ($LASTEXITCODE -ne 0) {
        Fail "No Unity Editor has $Project open (or its Pipeline server is off): run the editor target first."
    }
    if ($scene) {
        # A scene can't be opened in Play mode: leave it first.
        & unity command --project-path $Project editor.playmode stop
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        & unity wait ready --project-path $Project --timeout 120 *> $null
        Write-Output "Opening $scene"
        & unity command --project-path $Project scene open --path $scene
        if ($LASTEXITCODE -ne 0) {
            Fail "Couldn't open $scene (see above). If the open scene has unsaved changes, save or revert them in the Editor, then run this again."
        }
    }
    Write-Output 'Entering Play mode'
    & unity command --project-path $Project editor.playmode start
    exit $LASTEXITCODE
}

# The project's product name (Player settings), for the default output.
function Get-ProductName([string]$Path) {
    $file = Join-Path $Path 'ProjectSettings\ProjectSettings.asset'
    if (Test-Path -LiteralPath $file) {
        $m = Select-String -LiteralPath $file -Pattern '^\s*productName:\s*(.+)$' | Select-Object -First 1
        if ($m) {
            $name = $m.Matches[0].Groups[1].Value.Trim() -replace '[\\/:*?"<>|]', ''
            if ($name) { return $name }
        }
    }
    return 'Game'
}

function Invoke-Build {
    if (-not $Project) { Fail 'usage: unity.ps1 build <project> <target> <output>' }
    Assert-Cli
    $t = $Target
    if (-not $t -or $t -eq 'auto') { $t = 'StandaloneWindows64' }
    $o = $Output
    if (-not $o -or $o -eq 'auto') {
        $name = Get-ProductName $Project
        switch -Wildcard ($t) {
            'StandaloneWindows*' { $o = "Builds\$t\$name.exe" }
            'StandaloneOSX' { $o = "Builds\$t\$name.app" }
            default { $o = "Builds\$t\$name" }
        }
    }
    Write-Output "Building $t into $o"
    & unity build $Project --target $t --output $o
    exit $LASTEXITCODE
}

# Append the lines of template $Template missing from $Dest (blank lines
# and comments aside), or copy it when $Dest doesn't exist.
function Merge-Lines([string]$Template, [string]$Dest) {
    $name = Split-Path -Leaf $Dest
    if (-not (Test-Path -LiteralPath $Dest)) {
        Copy-Item -LiteralPath $Template -Destination $Dest
        Write-Output "Created $name"
        return
    }
    $have = @{}
    foreach ($l in Get-Content -LiteralPath $Dest) { $have[$l.TrimEnd()] = $true }
    $missing = @()
    foreach ($l in Get-Content -LiteralPath $Template) {
        $t = $l.TrimEnd()
        if (-not $t -or $t.StartsWith('#')) { continue }
        if (-not $have.ContainsKey($t)) { $missing += $t }
    }
    if ($missing.Count -gt 0) {
        $text = [IO.File]::ReadAllText($Dest)
        $nl = "`n"
        if ($text.Contains("`r`n")) { $nl = "`r`n" }
        $add = ''
        if ($text.Length -gt 0 -and -not $text.EndsWith("`n")) { $add += $nl }
        $add += $nl + '# Added by the Vibe IDE Unity plugin' + $nl + ($missing -join $nl) + $nl
        [IO.File]::AppendAllText($Dest, $add)
    }
    Write-Output "${name}: $($missing.Count) line(s) added"
}

function Invoke-GitSetup {
    if (-not $Project) { Fail 'usage: unity.ps1 git-setup <project>' }
    if (-not (Test-Path -LiteralPath $Project -PathType Container)) { Fail "No folder $Project" }
    Set-Location -LiteralPath $Project
    Merge-Lines (Join-Path $PluginDir 'templates\unity.gitignore') (Join-Path $Project '.gitignore')
    Merge-Lines (Join-Path $PluginDir 'templates\unity.gitattributes') (Join-Path $Project '.gitattributes')
    $lfs = $false
    if (Get-Command git -ErrorAction SilentlyContinue) {
        & git lfs version *> $null
        $lfs = ($LASTEXITCODE -eq 0)
    }
    if ($lfs) {
        & git lfs install --local *> $null
        if ($LASTEXITCODE -eq 0) { Write-Output 'Git LFS is on for this repository.' }
    } else {
        Write-Output "Git LFS isn't installed: install it in Settings > Server setup, then run this again."
    }
    Write-Output 'Review and commit .gitignore and .gitattributes. Files committed before'
    Write-Output 'keep their old form; moving them to LFS rewrites history (git lfs migrate).'
    exit 0
}

switch ($Command) {
    'check' { Invoke-Check }
    'install' { Invoke-Install }
    'auth-check' { Invoke-AuthCheck }
    'auth-login' { Invoke-AuthLogin }
    'license-check' { Invoke-LicenseCheck }
    'license-activate' { Invoke-LicenseActivate }
    'hub-check' { Invoke-HubCheck }
    'hub-install' { Invoke-HubInstall }
    'cli-install' { Invoke-WingetInstall 'Unity.CLI' }
    'lfs-install' { Invoke-WingetInstall 'GitHub.GitLFS' }
    'open' { Invoke-Open }
    'play' { Invoke-Play }
    'build' { Invoke-Build }
    'git-setup' { Invoke-GitSetup }
    default { Fail 'usage: unity.ps1 check|install|auth-check|auth-login|license-check|license-activate|hub-check|hub-install|cli-install|lfs-install|open <project>|play <project> [scene]|build <project> <target> <output>|git-setup <project>' }
}
