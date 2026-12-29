<#
.SYNOPSIS
  Check that Vibe's projects root is on a ReFS / Dev Drive volume and that
  session worktrees there really share blocks with their main checkout.

.DESCRIPTION
  Read-only except for one scratch folder it makes and removes again
  (`<projects root>\.vibe-cow-check-*`). No admin needed. Steps:

    1. Where the projects root is (config.toml, junctions resolved).
    2. That volume: filesystem, Dev Drive state, block-cloning support.
    3. A live block clone there (FSCTL_DUPLICATE_EXTENTS_TO_FILE, what
       vibed uses through reflink-copy), proven two ways: the clone's
       clusters are the source's, and free space barely moves.
    4. Every git worktree of every project: does it sit on the project's
       volume, and do its biggest files share clusters with the main
       checkout's copies? Vibe sessions (`.worktrees`, `.vibe-worktrees`)
       should; Claude Code's own `.claude\worktrees\agent-*` are made by
       Claude Code with a plain `git worktree add` and don't.
    5. What vibed.log said about the last worktrees it made.

  A copy of everything printed is saved to %TEMP% for pasting back.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\check-cow-windows.ps1
  powershell -ExecutionPolicy Bypass -File .\check-cow-windows.ps1 -Project MyBevyGame -Sample 20
#>
param(
    # Defaults to projects_root in %USERPROFILE%\.vibe\config.toml.
    [string]$ProjectsRoot,
    # Only check this project's worktrees (folder name under the root).
    [string]$Project,
    # Biggest tracked files compared per worktree.
    [int]$Sample = 8,
    # Size of the live clone test file, MiB.
    [int]$TestMiB = 256,
    # Don't time a clone of each Rust project's target folder.
    [switch]$SkipTarget,
    # Clones of each target folder in a row: a first clone of freshly
    # built files may cost more than the ones after it.
    [int]$TargetRounds = 2
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$tz = [TimeZoneInfo]::FindSystemTimeZoneById('Central Standard Time')
$now = [TimeZoneInfo]::ConvertTime([DateTimeOffset]::Now, $tz)
$report = Join-Path $env:TEMP ("vibe-cow-check-{0}.txt" -f $now.ToString('yyyyMMdd-HHmmss'))
Start-Transcript -Path $report -Force | Out-Null

$script:fails = 0
$script:warns = 0
function Pass($msg) { Write-Host "  [PASS] $msg" -ForegroundColor Green }
function Warn($msg) { $script:warns++; Write-Host "  [WARN] $msg" -ForegroundColor Yellow }
function Fail($msg) { $script:fails++; Write-Host "  [FAIL] $msg" -ForegroundColor Red }
function Info($msg) { Write-Host "         $msg" }
function Section($title) { Write-Host ""; Write-Host "== $title ==" -ForegroundColor Cyan }
function ErrMsg($err) {
    $e = $err.Exception
    if ($e.InnerException) { $e.InnerException.Message } else { $e.Message }
}
# A native command's output, its error output dropped or (with -Merge) kept
# as text. Windows PowerShell 5.1 turns a native command's error output into
# a terminating error under $ErrorActionPreference = 'Stop'; not here.
function Run-Native([string]$exe, [string[]]$argv, [switch]$Merge) {
    $ErrorActionPreference = 'Continue'
    if ($Merge) { & $exe @argv 2>&1 | ForEach-Object { "$_" } } else { & $exe @argv 2>$null }
}
function MiB($bytes) { '{0:N1} MiB' -f ($bytes / 1MB) }

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class VibeCow {
    const uint FSCTL_DUPLICATE_EXTENTS_TO_FILE = 0x00098344;
    const uint FSCTL_GET_RETRIEVAL_POINTERS = 0x00090073;
    const int ERROR_MORE_DATA = 234;
    const int ERROR_HANDLE_EOF = 38;

    [StructLayout(LayoutKind.Sequential)]
    struct DUPLICATE_EXTENTS_DATA {
        public IntPtr FileHandle;
        public long SourceFileOffset;
        public long TargetFileOffset;
        public long ByteCount;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code,
        ref DUPLICATE_EXTENTS_DATA inBuf, int inSize,
        IntPtr outBuf, int outSize, out int returned, IntPtr overlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code,
        ref long startingVcn, int inSize,
        byte[] outBuf, int outSize, out int returned, IntPtr overlapped);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool GetDiskFreeSpaceW(string root, out uint sectorsPerCluster,
        out uint bytesPerSector, out uint freeClusters, out uint totalClusters);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool GetDiskFreeSpaceExW(string dir, out ulong freeToCaller,
        out ulong total, out ulong totalFree);

    public static long FreeBytes(string dir) {
        ulong free, total, totalFree;
        if (!GetDiskFreeSpaceExW(dir, out free, out total, out totalFree))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return (long)free;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code,
        byte[] inBuf, int inSize, byte[] outBuf, int outSize, out int returned, IntPtr overlapped);

    const uint FSCTL_SET_SPARSE = 0x000900C4;
    const uint FSCTL_GET_INTEGRITY_INFORMATION = 0x0009027C;
    const uint FSCTL_SET_INTEGRITY_INFORMATION = 0x0009C280;

    static bool Ioctl(SafeFileHandle h, uint code, byte[] inBuf, byte[] outBuf) {
        int ret;
        return DeviceIoControl(h, code, inBuf, inBuf == null ? 0 : inBuf.Length,
            outBuf, outBuf == null ? 0 : outBuf.Length, out ret, IntPtr.Zero);
    }

    static Exception Failed(string what, string path) {
        int err = Marshal.GetLastWin32Error();
        return new IOException(string.Format("{0} {1}: {2} (error {3})", what, path,
            new Win32Exception(err).Message, err));
    }

    // What vibed does through reflink-copy: the new file sparse while it
    // is cloned (no room set aside for it), the source's ReFS integrity
    // setting (ReFS only clones between files with the same one), the
    // length, the clone in whole clusters, then not sparse again unless
    // the source is.
    static void CloneFile(FileStream s, FileStream d, string path, long fallbackCluster) {
        if (!Ioctl(d.SafeFileHandle, FSCTL_SET_SPARSE, null, null)) throw Failed("set sparse on the clone of", path);
        long cluster = fallbackCluster;
        var info = new byte[16];
        if (Ioctl(s.SafeFileHandle, FSCTL_GET_INTEGRITY_INFORMATION, null, info)) {
            uint c = BitConverter.ToUInt32(info, 12);
            if (c != 0) cluster = c;
            var set = new byte[8];
            Array.Copy(info, set, 8);
            Ioctl(d.SafeFileHandle, FSCTL_SET_INTEGRITY_INFORMATION, set, null);
        }
        long len = s.Length;
        d.SetLength(len);
        long total = (len + cluster - 1) / cluster * cluster;
        const long chunk = 1L << 30;
        for (long off = 0; off < total; off += chunk) {
            var data = new DUPLICATE_EXTENTS_DATA();
            data.FileHandle = s.SafeFileHandle.DangerousGetHandle();
            data.SourceFileOffset = off;
            data.TargetFileOffset = off;
            data.ByteCount = Math.Min(chunk, total - off);
            int ret;
            if (!DeviceIoControl(d.SafeFileHandle, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    ref data, Marshal.SizeOf(typeof(DUPLICATE_EXTENTS_DATA)),
                    IntPtr.Zero, 0, out ret, IntPtr.Zero))
                throw Failed("block clone of", path);
        }
        bool srcSparse = (File.GetAttributes(path) & FileAttributes.SparseFile) != 0;
        if (!srcSparse && !Ioctl(d.SafeFileHandle, FSCTL_SET_SPARSE, new byte[] { 0 }, null))
            throw Failed("unset sparse on the clone of", path);
    }

    public static long ClusterSize(string root) {
        uint spc, bps, f, t;
        if (!GetDiskFreeSpaceW(root, out spc, out bps, out f, out t))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return (long)spc * bps;
    }

    // Block-clone src to the new file dst. src's length must be a whole
    // number of clusters (the test file is made so).
    public static void Clone(string src, string dst, long cluster) {
        using (var s = new FileStream(src, FileMode.Open, FileAccess.Read, FileShare.Read))
        using (var d = new FileStream(dst, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None))
            CloneFile(s, d, src, cluster);
    }

    // Like vibe-git's clone_tree: folders made, regular files block-cloned
    // keeping their times, links and other reparse points left out.
    // Returns { files, bytes, dirs, skipped }.
    public static long[] CloneTree(string src, string dst, long cluster) {
        var st = new long[4];
        CloneDir(new DirectoryInfo(src), dst, cluster, st);
        return st;
    }

    static void CloneDir(DirectoryInfo src, string dst, long cluster, long[] st) {
        Directory.CreateDirectory(dst);
        st[2]++;
        foreach (var e in src.EnumerateFileSystemInfos()) {
            string to = Path.Combine(dst, e.Name);
            if ((e.Attributes & FileAttributes.ReparsePoint) != 0) { st[3]++; continue; }
            var d = e as DirectoryInfo;
            if (d != null) { CloneDir(d, to, cluster, st); continue; }
            var f = (FileInfo)e;
            using (var s = new FileStream(f.FullName, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete))
            using (var o = new FileStream(to, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None)) {
                CloneFile(s, o, f.FullName, cluster);
                st[1] += s.Length;
            }
            File.SetLastWriteTimeUtc(to, f.LastWriteTimeUtc);
            st[0]++;
        }
    }

    // The file's allocated clusters as "lcn:count" runs (unallocated runs
    // left out). Empty for a file with no clusters of its own.
    public static List<long[]> Extents(string path) {
        var runs = new List<long[]>();
        using (var f = new FileStream(path, FileMode.Open, FileAccess.Read,
                FileShare.ReadWrite | FileShare.Delete)) {
            long vcn = 0;
            var buf = new byte[64 * 1024];
            while (true) {
                int ret;
                bool ok = DeviceIoControl(f.SafeFileHandle, FSCTL_GET_RETRIEVAL_POINTERS,
                    ref vcn, 8, buf, buf.Length, out ret, IntPtr.Zero);
                int err = ok ? 0 : Marshal.GetLastWin32Error();
                if (!ok && err == ERROR_HANDLE_EOF) return runs;
                if (!ok && err != ERROR_MORE_DATA) throw new Win32Exception(err);
                int count = BitConverter.ToInt32(buf, 0);
                long prev = BitConverter.ToInt64(buf, 8);
                for (int i = 0; i < count; i++) {
                    long next = BitConverter.ToInt64(buf, 16 + i * 16);
                    long lcn = BitConverter.ToInt64(buf, 24 + i * 16);
                    if (lcn >= 0) runs.Add(new long[] { lcn, next - prev });
                    prev = next;
                }
                if (ok || count == 0) return runs;
                vcn = prev;
            }
        }
    }

    // Clusters of a that b uses too.
    public static long SharedClusters(List<long[]> a, List<long[]> b) {
        long shared = 0;
        foreach (var x in a)
            foreach (var y in b) {
                long lo = Math.Max(x[0], y[0]);
                long hi = Math.Min(x[0] + x[1], y[0] + y[1]);
                if (hi > lo) shared += hi - lo;
            }
        return shared;
    }

    public static long Total(List<long[]> runs) {
        long n = 0;
        foreach (var r in runs) n += r[1];
        return n;
    }
}
'@

function Resolve-Link([string]$path) {
    # Follow junctions/symlinks at every level, as vibed does.
    $full = [IO.Path]::GetFullPath($path)
    $parts = $full.Split([IO.Path]::DirectorySeparatorChar)
    $cur = $parts[0] + '\'
    for ($i = 1; $i -lt $parts.Length; $i++) {
        if ($parts[$i] -eq '') { continue }
        $cur = Join-Path $cur $parts[$i]
        $item = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
        if ($item -and $item.LinkType -and $item.Target) {
            $t = @($item.Target)[0]
            if (-not [IO.Path]::IsPathRooted($t)) { $t = Join-Path (Split-Path $cur) $t }
            Info "$cur is a $($item.LinkType) -> $t"
            $cur = Resolve-Link $t
        }
    }
    $cur
}

function Volume-Key([string]$path) {
    # Volume GUID path: two drive letters / mount points of one volume match.
    $root = [IO.Path]::GetPathRoot($path)
    $vol = Get-CimInstance Win32_Volume -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -and $path.StartsWith($_.Name, 'OrdinalIgnoreCase') } |
        Sort-Object { $_.Name.Length } -Descending | Select-Object -First 1
    if ($vol) { $vol } else { [pscustomobject]@{ Name = $root; DeviceID = $root; FileSystem = '?' } }
}

function Check-Volume([string]$dir, [string]$what, [bool]$mustClone) {
    # The volume of $dir: filesystem, Dev Drive state, and a live clone in $dir.
    $vol = Volume-Key $dir
    $letter = [IO.Path]::GetPathRoot($dir).TrimEnd('\')
    Section "Volume $($vol.Name) ($what)"
    Info "$($vol.DeviceID)"
    $fs = $vol.FileSystem
    if ($letter -match '^[A-Za-z]:$') {
        $gv = Get-Volume -DriveLetter $letter[0] -ErrorAction SilentlyContinue
        if ($gv) {
            $fs = $gv.FileSystem
            Info ("label '{0}', {1} free of {2}, health {3}" -f $gv.FileSystemLabel,
                (MiB $gv.SizeRemaining), (MiB $gv.Size), $gv.HealthStatus)
        }
    }
    if ($fs -eq 'ReFS') { Pass "filesystem is ReFS" }
    elseif ($mustClone) { Fail "filesystem is '$fs', not ReFS: no block cloning here" }
    else { Warn "filesystem is '$fs', not ReFS: worktrees of projects made here won't clone"; return }
    Info ("cluster size {0} bytes" -f [VibeCow]::ClusterSize($vol.Name))

    $admin = '(needs an admin PowerShell; the live clone test below doesn''t)'
    $vi = (Run-Native fsutil @('fsinfo', 'volumeinfo', $letter) -Merge) -join "`n"
    if ($vi -match 'Block Refcounting') { Pass 'volume reports "Supports Block Refcounting" (block cloning)' }
    elseif ($vi -match 'Access is denied') { Info "fsutil volumeinfo: access denied $admin" }
    else { Warn 'fsutil volumeinfo does not list "Block Refcounting"'; Info $vi }
    $ri = (Run-Native fsutil @('fsinfo', 'refsinfo', $letter) -Merge) | Select-String -Pattern 'REFS Version'
    if ($ri) { Info ($ri.Line.Trim()) }

    $dd = (Run-Native fsutil @('devdrv', 'query', $letter) -Merge) -join "`n"
    if ($dd -match 'Access is denied') { Info "fsutil devdrv query: access denied $admin" }
    else {
        Info 'fsutil devdrv query:'
        $dd.Split("`n") | Where-Object { $_.Trim() } | ForEach-Object { Info "  $($_.Trim())" }
        if ($dd -match 'not a developer volume|is not a dev') { Warn 'not a Dev Drive (cloning still works on plain ReFS)' }
        elseif ($dd -match 'untrusted|not trusted') { Warn 'Dev Drive is untrusted: Defender scans it in full (slower), cloning unaffected' }
        elseif ($dd -match 'trusted') { Pass 'trusted Dev Drive' }
    }

    Write-Host "  Live clone test in $dir ($TestMiB MiB, 4 clones)"
    $root = $dir

    $scratch = Join-Path $root ('.vibe-cow-check-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
    New-Item -ItemType Directory -Path $scratch | Out-Null
    try {
        $src = Join-Path $scratch 'source.bin'
        $buf = New-Object byte[] (1MB)
        $rng = New-Object Random
        $fsw = [IO.File]::Create($src)
        try {
            for ($i = 0; $i -lt $TestMiB; $i++) { $rng.NextBytes($buf); $fsw.Write($buf, 0, $buf.Length) }
            $fsw.Flush($true)
        } finally { $fsw.Dispose() }
        $before = [VibeCow]::FreeBytes($scratch)
        $clonedOk = $true
        $sw = [Diagnostics.Stopwatch]::StartNew()
        foreach ($n in 1..4) {
            try { [VibeCow]::Clone($src, (Join-Path $scratch "clone$n.bin"), [VibeCow]::ClusterSize($vol.Name)) }
            catch { $clonedOk = $false; Fail "block clone failed: $(ErrMsg $_) (`"Incorrect function`" = this filesystem can't clone)"; break }
        }
        $sw.Stop()
        if ($clonedOk) {
            Pass ("4 clones of {0} MiB made in {1:N0} ms" -f $TestMiB, $sw.Elapsed.TotalMilliseconds)
            $a = [VibeCow]::Extents($src)
            $b = [VibeCow]::Extents((Join-Path $scratch 'clone1.bin'))
            $shared = [VibeCow]::SharedClusters($a, $b)
            $total = [VibeCow]::Total($a)
            if ($total -gt 0 -and $shared -eq $total) { Pass "clone1 uses the very same $total clusters as the source" }
            else { Fail "clone1 shares $shared of the source's $total clusters" }
            # ReFS can take a while to hand back the room it set aside for
            # the clones' length before their blocks were shared.
            $copies = 4 * $TestMiB * 1MB
            $waited = 0
            do {
                Start-Sleep -Milliseconds 500; $waited += 0.5
                $used = $before - [VibeCow]::FreeBytes($scratch)
            } while ($used -ge $copies / 8 -and $waited -lt 15)
            $msg = "free space dropped {0} for 4 clones (full copies: {1}) after {2}s" -f (MiB $used), (MiB $copies), $waited
            if ($used -lt $copies / 8) { Pass $msg }
            elseif ($shared -eq $total) { Info "${msg}: ReFS's free-space count lags; the shared clusters above are the real proof" }
            else { Warn $msg }
        }
    } finally {
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    }
}

try {
    Write-Host "Vibe copy-on-write check, $($now.ToString('yyyy-MM-dd HH:mm:ss')) Central"
    $os = Get-CimInstance Win32_OperatingSystem
    Info "$($os.Caption) build $($os.BuildNumber)"

    # -------------------------------------------------------------------
    Section 'Projects root'
    $stateDir = Join-Path $env:USERPROFILE '.vibe'
    $configFile = Join-Path $stateDir 'config.toml'
    if (-not $ProjectsRoot) {
        $ProjectsRoot = Join-Path $env:USERPROFILE 'vibed'
        if (Test-Path -LiteralPath $configFile) {
            $line = Select-String -LiteralPath $configFile -Pattern '^\s*projects_root\s*=\s*(.+)$' |
                Select-Object -First 1
            if ($line) {
                $raw = $line.Matches[0].Groups[1].Value.Trim()
                if ($raw -match "^'(.*)'") { $ProjectsRoot = $Matches[1] }           # TOML literal string
                elseif ($raw -match '^"(.*)"') { $ProjectsRoot = $Matches[1] -replace '\\\\', '\' }
                Info "config.toml: projects_root = $raw"
            } else {
                Info 'config.toml has no projects_root: using the default'
            }
        } else {
            Info "no $configFile : using the default"
        }
    }
    Info "projects root: $ProjectsRoot"
    if (-not (Test-Path -LiteralPath $ProjectsRoot)) { Fail "$ProjectsRoot doesn't exist"; throw 'stop' }
    $root = Resolve-Link $ProjectsRoot
    Info "resolved:      $root"

    # -------------------------------------------------------------------
    # Projects: the git folders in the root, and the ones registered from
    # elsewhere (added from another folder, or moved to another drive).
    $registry = $null
    $regFile = Join-Path $stateDir 'projects.json'
    if (Test-Path -LiteralPath $regFile) { $registry = Get-Content -Raw -LiteralPath $regFile | ConvertFrom-Json }
    $relocated = @()
    if ($registry -and $registry.PSObject.Properties['relocated']) { $relocated = @($registry.relocated) }
    $projects = @(Get-ChildItem -LiteralPath $root -Directory -Force |
        Where-Object { -not $_.Name.StartsWith('.') -and $relocated -notcontains $_.Name -and
            (Test-Path -LiteralPath (Join-Path $_.FullName '.git')) } |
        ForEach-Object { [pscustomobject]@{ Name = $_.Name; FullName = $_.FullName; Where = 'in the projects root' } })
    if ($registry -and $registry.PSObject.Properties['external']) {
        foreach ($e in @($registry.external)) {
            $what = 'added from elsewhere'
            if ($relocated -contains $e.id) { $what = 'moved out of the projects root' }
            $projects += [pscustomobject]@{ Name = (Split-Path -Leaf $e.path); FullName = $e.path; Where = $what }
        }
    }
    if ($Project) { $projects = @($projects | Where-Object { $_.Name -eq $Project }) }
    Section 'Projects'
    if (-not $projects) { Warn "no git projects found (root $root, $regFile)" }
    foreach ($p in $projects) {
        $there = Test-Path -LiteralPath $p.FullName
        if ($there) { Info "$($p.Name): $($p.FullName) ($($p.Where))" }
        else { Warn "$($p.Name): $($p.FullName) ($($p.Where)) is missing" }
    }
    if ($registry -and $registry.PSObject.Properties['old_copies']) {
        foreach ($prop in $registry.old_copies.PSObject.Properties) {
            foreach ($old in @($prop.Value)) {
                if (Test-Path -LiteralPath "$old") { Info "old copy left by a move: $old (delete it from Vibe's Move dialog to get the space back)" }
            }
        }
    }

    # -------------------------------------------------------------------
    # Each volume once: the root's, then every project's.
    $seen = @{}
    $rootVol = (Volume-Key $root).DeviceID
    $seen[$rootVol] = $true
    $rootHasProjects = @($projects | Where-Object { (Test-Path -LiteralPath $_.FullName) -and
        (Volume-Key (Resolve-Link $_.FullName)).DeviceID -eq $rootVol }).Count -gt 0
    Check-Volume $root 'projects root' $rootHasProjects
    foreach ($p in $projects) {
        if (-not (Test-Path -LiteralPath $p.FullName)) { continue }
        $real = Resolve-Link $p.FullName
        $key = (Volume-Key $real).DeviceID
        if ($seen.ContainsKey($key)) { continue }
        $seen[$key] = $true
        # Where its worktrees go: .vibe-worktrees next to it.
        Check-Volume (Split-Path -Parent $real) "project $($p.Name)" $true
    }


    # -------------------------------------------------------------------
    Section 'Existing worktrees'
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Warn 'git not on PATH: skipped' }
    else {
        foreach ($p in $projects) {
            $main = $p.FullName
            if (-not (Test-Path -LiteralPath $main)) { continue }
            Write-Host ""
            Write-Host "  Project $($p.Name)  ($main)"
            $porcelain = Run-Native git @('-C', $main, 'worktree', 'list', '--porcelain')
            $wts = @($porcelain | Where-Object { $_ -like 'worktree *' } | ForEach-Object { $_.Substring(9) -replace '/', '\' }) |
                Where-Object { $_ -ne ($main -replace '/', '\') }
            if (-not $wts) { Info 'no other worktrees'; continue }

            # The main checkout's biggest tracked files, by size and mtime.
            $tracked = Run-Native git @('-C', $main, 'ls-files')
            $big = $tracked | ForEach-Object {
                $f = Join-Path $main ($_ -replace '/', '\')
                $it = Get-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue
                if ($it -and -not $it.PSIsContainer -and -not $it.LinkType) { [pscustomobject]@{ Rel = $_; Item = $it } }
            } | Sort-Object { $_.Item.Length } -Descending | Select-Object -First ([Math]::Max($Sample * 3, 24))
            $mainVol = (Volume-Key (Resolve-Link $main)).DeviceID

            foreach ($wt in $wts) {
                $kind = 'other'
                if ($wt -match '\\\.claude\\worktrees\\') { $kind = 'Claude Code agent' }
                elseif ($wt -match '\\\.vibe-worktrees\\|\\\.worktrees\\') { $kind = 'Vibe session' }
                Write-Host "    [$kind] $wt"
                if (-not (Test-Path -LiteralPath $wt)) { Info '      missing on disk (stale; git worktree prune clears it)'; continue }
                # Which repo it really belongs to: a worktree left behind by a
                # project move still points at the old copy's .git.
                $dotgit = Join-Path $wt '.git'
                if (Test-Path -LiteralPath $dotgit -PathType Leaf) {
                    $gl = (Get-Content -LiteralPath $dotgit -TotalCount 1) -replace '^gitdir:\s*', ''
                    $gl = $gl -replace '/', '\'
                    if (-not [IO.Path]::IsPathRooted($gl)) { $gl = [IO.Path]::GetFullPath((Join-Path $wt $gl)) }
                    $mainGit = (Join-Path (Resolve-Link $main) '.git')
                    if (-not (Resolve-Link $gl).StartsWith($mainGit, 'OrdinalIgnoreCase')) {
                        if (Test-Path -LiteralPath $gl) { Warn "      its git data is $gl, not in $mainGit : commits made here go to that copy" }
                        else { Warn "      its git data $gl is gone: git doesn't work in this worktree any more" }
                    }
                }
                $status = @(Run-Native git @('--no-optional-locks', '-C', $wt, 'status', '--porcelain'))
                if ($LASTEXITCODE -ne 0) { Info '      git status fails here: uncommitted changes unknown (its files are still on disk)' }
                elseif ($status.Count -gt 0) { Info "      $($status.Count) uncommitted change(s) in it" }
                $wtVol = (Volume-Key (Resolve-Link $wt)).DeviceID
                if ($wtVol -ne $mainVol) {
                    Warn '      on another drive than the project (made before the project moved?): it can never share blocks. New sessions go next to the project.'
                    continue
                }

                $checked = 0; $sharing = 0; $same = 0; $bytesShared = 0
                foreach ($f in $big) {
                    if ($checked -ge $Sample) { break }
                    $other = Get-Item -LiteralPath (Join-Path $wt ($f.Rel -replace '/', '\')) -Force -ErrorAction SilentlyContinue
                    if (-not $other -or $other.Length -ne $f.Item.Length) { continue }
                    $checked++
                    # Vibe's clones keep main's mtime: a different one means either side rewrote it since.
                    if ($other.LastWriteTimeUtc -eq $f.Item.LastWriteTimeUtc) { $same++ }
                    try {
                        $ea = [VibeCow]::Extents($f.Item.FullName)
                        $eb = [VibeCow]::Extents($other.FullName)
                        $s = [VibeCow]::SharedClusters($ea, $eb)
                        if ($s -gt 0 -and $s -ge [VibeCow]::Total($ea) / 2) { $sharing++; $bytesShared += $f.Item.Length }
                    } catch { Info "      $($f.Rel): can't read clusters: $(ErrMsg $_)" }
                }
                if ($checked -eq 0) { Info '      no comparable files (none of the biggest match in size)'; continue }
                $msg = "$sharing of $checked biggest files share blocks with main ($(MiB $bytesShared)); $same have main's mtime"
                if ($sharing -eq $checked) { Pass "      cloned: $msg" }
                elseif ($sharing -gt 0) { Warn "      partly cloned: $msg (files rewritten since, by either side, stop sharing)" }
                elseif ($kind -eq 'Claude Code agent') { Info "      full copy, as expected: Claude Code makes these with a plain git worktree add ($msg)" }
                else { Fail "      full copy: $msg" }
            }
        }
    }

    # -------------------------------------------------------------------
    # What cloning a Rust build folder into a new session would cost: how
    # many files, and how long a clone of them all takes (vibed gives a
    # plugin cache folder 120s). Into a scratch folder, removed after.
    if (-not $SkipTarget) {
        Section 'Rust target folders (a timed clone of each)'
        $any = $false
        foreach ($p in $projects) {
            $main = $p.FullName
            $tgt = Join-Path $main 'target'
            if (-not (Test-Path -LiteralPath (Join-Path $main 'Cargo.toml'))) { continue }
            $any = $true
            if (-not (Test-Path -LiteralPath $tgt)) { Info "$($p.Name): no target folder in the main checkout (never built there)"; continue }
            $real = Resolve-Link $tgt
            $vol = Volume-Key $real
            $newest = Get-ChildItem -LiteralPath $real -Recurse -File -Force -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            $all = @(Get-ChildItem -LiteralPath $real -Recurse -File -Force -ErrorAction SilentlyContinue)
            $fresh = @($all | Where-Object { $_.LastWriteTime -gt (Get-Date).AddHours(-24) })
            Info ("{0}: target has {1:N0} files, {2:N0} of them ({3}) written in the last 24h; last built {4}" -f $p.Name,
                $all.Count, $fresh.Count, (MiB (($fresh | Measure-Object Length -Sum).Sum)),
                $(if ($newest) { $newest.LastWriteTime.ToString('yyyy-MM-dd HH:mm') } else { 'never' }))
            for ($round = 1; $round -le $TargetRounds; $round++) {
                $cpu = (Get-CimInstance Win32_Processor | Measure-Object LoadPercentage -Average).Average
                $scratch = Join-Path (Split-Path -Parent (Resolve-Link $main)) ('.vibe-cow-check-target-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
                try {
                    $sw = [Diagnostics.Stopwatch]::StartNew()
                    $st = [VibeCow]::CloneTree($real, $scratch, [VibeCow]::ClusterSize($vol.Name))
                    $sw.Stop()
                    $secs = $sw.Elapsed.TotalSeconds
                    $msg = "  clone {0} of {1}: {2:N0} files, {3:N0} folders, {4} in {5:N1}s (CPU {6}% busy when it started)" -f $round,
                        $TargetRounds, $st[0], $st[2], (MiB $st[1]), $secs, $cpu
                    if ($secs -lt 60) { Pass $msg } elseif ($secs -lt 120) { Warn "$msg (close to vibed's 120s limit)" }
                    else { Fail "$msg (over vibed's 120s limit: a session would start without it)" }
                } catch {
                    Warn "  clone $round of ${TargetRounds}: not cloned: $(ErrMsg $_)"
                } finally {
                    $sw2 = [Diagnostics.Stopwatch]::StartNew()
                    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
                    Info ("    (removing it again took {0:N1}s)" -f $sw2.Elapsed.TotalSeconds)
                }
            }
        }
        if (-not $any) { Info 'no Rust projects' }
    }

    # -------------------------------------------------------------------
    Section 'vibed.log'
    $log = Join-Path $stateDir 'vibed.log'
    if (Test-Path -LiteralPath $log) {
        $lines = Select-String -LiteralPath $log -Pattern 'worktree .*(cloned|plain checkout|cloning failed|plugin cache)' |
            Select-Object -Last 12
        if ($lines) { $lines | ForEach-Object { Info $_.Line.Trim() } }
        else { Info 'no worktree lines yet (vibed logs one per session it creates)' }
        if ($lines | Where-Object { $_.Line -match 'plain checkout|cloning failed' } | Select-Object -Last 1) {
            Warn 'vibed made a plain (non-cloned) checkout recently: see the lines above'
        }
    } else { Info "no $log" }
}
catch {
    if ($_.Exception.Message -ne 'stop') { Fail "check stopped: $($_.Exception.Message)" }
}
finally {
    Section 'Summary'
    if ($script:fails -eq 0 -and $script:warns -eq 0) { Write-Host '  All good: block cloning works and the worktrees use it.' -ForegroundColor Green }
    else { Write-Host "  $($script:fails) failure(s), $($script:warns) warning(s)." -ForegroundColor Yellow }
    Write-Host "  Saved to $report"
    Stop-Transcript | Out-Null
}
