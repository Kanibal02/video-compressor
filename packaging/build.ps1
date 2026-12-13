<#
.SYNOPSIS
    Builds the Windows installer of Video Compressor 2.x: dist\VideoCompressor-Setup-<version>.exe

.DESCRIPTION
    1. Reads the version from the Cargo workspace (cargo metadata).
    2. Builds the release binaries (video-compressor.exe = the app, vidcomp.exe = the CLI) with
       the C runtime linked statically, so they run on a Windows 10/11 PC without the Visual C++
       redistributable.
    3. Checks the binaries (GUI subsystem, exe icon, no self-test code, no VC++ runtime DLL,
       no path of this PC inside them).
    4. Stages the app folder under <target dir>\package\Video Compressor:
           Video Compressor.exe    (renamed from video-compressor.exe; the name is load-bearing)
           vidcomp.exe
           LICENSE.txt
           THIRD-PARTY-NOTICES.txt (generated from cargo metadata and the crates' licence files)
           ffmpeg\ffmpeg.exe, ffprobe.exe, LICENSE.txt, README.txt
    5. Runs Inno Setup (packaging\installer.iss) and prints the installer's path, size and SHA-256.

    Needs: the Rust toolchain (MSVC) with the Windows SDK (rc.exe embeds the exe icon), a static
    FFmpeg build on PATH (ffmpeg.exe + ffprobe.exe, with its LICENSE file in the folder above bin,
    e.g. a BtbN "win64-gpl" build), and Inno Setup 6 (winget install JRSoftware.InnoSetup).
    No admin rights needed. Works in Windows PowerShell 5.1 and PowerShell 7.

.PARAMETER SkipBuild
    Use the binaries already in <target dir>\x86_64-pc-windows-msvc\release (from an earlier
    build.ps1 run) instead of running cargo build.

.PARAMETER SkipInstaller
    Stop after staging the folder (no Inno Setup run).

.PARAMETER DynamicCrt
    Do not link the C runtime statically. The exes then need VCRUNTIME140.dll, which is not on
    every PC: only for experiments, never for a release.

.PARAMETER FfmpegDir
    Folder holding ffmpeg.exe and ffprobe.exe to bundle. Default: wherever they are on PATH.

.PARAMETER Iscc
    Path of ISCC.exe. Default: on PATH or in the usual Inno Setup 6 install folders.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build.ps1
.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build.ps1 -SkipBuild -SkipInstaller
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$SkipInstaller,
    [switch]$DynamicCrt,
    [string]$FfmpegDir,
    [string]$Iscc
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$AppName = 'Video Compressor'
$GuiCrate = 'vidcomp-gui'
$CliCrate = 'vidcomp-cli'
$GuiBin = 'video-compressor.exe'   # [[bin]] name in crates\gui\Cargo.toml
$CliBin = 'vidcomp.exe'            # [[bin]] name in crates\cli\Cargo.toml
$AppExe = 'Video Compressor.exe'   # installed name: shortcuts, Send to and the updater use it
$Triple = 'x86_64-pc-windows-msvc'

# Code copied into the repo from other projects, with the licence files kept next to it.
# Every LICENSE*/COPYING* file under crates\ must belong to an entry here (checked below).
$Vendored = @(
    @{
        Path    = 'crates\gui\src\host\soft'
        What    = 'CPU renderer of the no-GPU fallback window (crates\gui\src\host\soft)'
        Origin  = 'adapted from egui_software_backend 0.0.3 by DGriffin91 - https://github.com/DGriffin91/egui_software_backend'
        License = 'MIT OR Apache-2.0'
    }
)

$Root = Split-Path -Parent $PSScriptRoot
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

# Local folders whose paths end up in the exes (panic locations) unless the compiler is told to
# rewrite them; see the build step. Longest first is not needed: none contains another's target.
$CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$RustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
$PathMaps = @(
    @{ From = $CargoHome;  To = '/cargo' },
    @{ From = $RustupHome; To = '/rustup' },
    @{ From = $Root;       To = '/src' }
)

# ------------------------------------------------------------------------------- helpers

function Fail([string]$Message) {
    throw "build.ps1: $Message"
}

function Step([string]$Message) {
    Write-Host ''
    Write-Host "== $Message" -ForegroundColor Cyan
}

function Write-TextFile([string]$Path, [string]$Text) {
    # CRLF and UTF-8 without BOM, so Notepad on any Windows 10/11 shows it right.
    $crlf = ($Text -replace "`r`n", "`n") -replace "`n", "`r`n"
    [System.IO.File]::WriteAllText($Path, $crlf, $Utf8NoBom)
}

function ConvertTo-ArgString([string[]]$Arguments) {
    $quoted = foreach ($a in $Arguments) {
        if ($a -notmatch '[\s"]' -and $a -ne '') { $a }
        else { '"' + (($a -replace '(\\*)"', '$1$1\"') -replace '(\\+)$', '$1$1') + '"' }
    }
    $quoted -join ' '
}

# Runs a console program without a window and returns its exit code and UTF-8 output.
function Invoke-Captured([string]$File, [string[]]$Arguments, [string]$WorkDir) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $File
    $psi.Arguments = ConvertTo-ArgString $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $Utf8NoBom
    $psi.StandardErrorEncoding = $Utf8NoBom
    if ($WorkDir) { $psi.WorkingDirectory = $WorkDir }
    $p = [System.Diagnostics.Process]::Start($psi)
    $errTask = $p.StandardError.ReadToEndAsync()
    $out = $p.StandardOutput.ReadToEnd()
    $p.WaitForExit()
    [pscustomobject]@{ ExitCode = $p.ExitCode; Out = $out; Err = $errTask.Result }
}

# Runs a console program in this console (its progress output shows live). Native stderr must
# not turn into a terminating PowerShell error (cargo reports progress on stderr).
function Invoke-Native([string]$File, [string[]]$Arguments) {
    Write-Host "> $File $(ConvertTo-ArgString $Arguments)"
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $File @Arguments
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $old
    }
    if ($code -ne 0) { Fail "$([System.IO.Path]::GetFileName($File)) failed with exit code $code" }
}

function Find-Program([string]$Name) {
    $cmd = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Source }
    return $null
}

# Optional keys of parsed JSON (works for Dictionary and Hashtable alike).
function Get-Key($Map, [string]$Key) {
    if ($null -ne $Map -and $Map.ContainsKey($Key)) { return $Map[$Key] }
    return $null
}

function ConvertFrom-JsonText([string]$Json) {
    if ($PSVersionTable.PSVersion.Major -ge 6) {
        return ($Json | ConvertFrom-Json -AsHashtable)
    }
    # Windows PowerShell 5.1: ConvertFrom-Json gives PSObjects and chokes on big documents.
    Add-Type -AssemblyName System.Web.Extensions
    $ser = New-Object System.Web.Script.Serialization.JavaScriptSerializer
    $ser.MaxJsonLength = [int]::MaxValue
    $ser.RecursionLimit = 1000
    return $ser.DeserializeObject($Json)
}

# --------------------------------------------------------------------- PE (exe) inspection

function Read-PeInfo([string]$Path) {
    $b = [System.IO.File]::ReadAllBytes($Path)
    $u16 = { param($o) [int][BitConverter]::ToUInt16($b, $o) }
    $u32 = { param($o) [long][BitConverter]::ToUInt32($b, $o) }
    if ($b.Length -lt 64 -or $b[0] -ne 0x4D -or $b[1] -ne 0x5A) { Fail "$Path is not an exe" }
    $pe = & $u32 0x3C
    if ((& $u32 $pe) -ne 0x4550) { Fail "$Path has no PE header" }
    $sections = & $u16 ($pe + 6)
    $optSize = & $u16 ($pe + 20)
    $opt = $pe + 24
    if ((& $u16 $opt) -ne 0x20B) { Fail "$Path is not a 64-bit exe" }
    $subsystem = & $u16 ($opt + 68)
    $dirCount = & $u32 ($opt + 108)
    $dir = {
        param($i)
        if ($i -ge $dirCount) { return @(0, 0) }
        @((& $u32 ($opt + 112 + 8 * $i)), (& $u32 ($opt + 116 + 8 * $i)))
    }
    $secTable = $opt + $optSize
    $toOffset = {
        param($rva)
        for ($s = 0; $s -lt $sections; $s++) {
            $e = $secTable + 40 * $s
            $vsize = & $u32 ($e + 8); $va = & $u32 ($e + 12)
            $rawSize = & $u32 ($e + 16); $raw = & $u32 ($e + 20)
            $span = [Math]::Max($vsize, $rawSize)
            if ($rva -ge $va -and $rva -lt $va + $span) { return $raw + ($rva - $va) }
        }
        return -1
    }
    $cstr = {
        param($o)
        $end = $o
        while ($end -lt $b.Length -and $b[$end] -ne 0) { $end++ }
        [System.Text.Encoding]::ASCII.GetString($b, $o, $end - $o)
    }

    $imports = New-Object System.Collections.Generic.List[string]
    $imp = & $dir 1
    if ($imp[0] -ne 0) {
        $o = & $toOffset $imp[0]
        while ($o -ge 0) {
            $nameRva = & $u32 ($o + 12)
            if ($nameRva -eq 0) { break }
            $imports.Add((& $cstr (& $toOffset $nameRva)))
            $o += 20
        }
    }
    $delay = & $dir 13
    if ($delay[0] -ne 0) {
        $o = & $toOffset $delay[0]
        while ($o -ge 0) {
            $nameRva = & $u32 ($o + 4)
            if ($nameRva -eq 0) { break }
            $imports.Add((& $cstr (& $toOffset $nameRva)) + ' (delay-loaded)')
            $o += 32
        }
    }

    $resTypes = New-Object System.Collections.Generic.List[int]
    $res = & $dir 2
    if ($res[0] -ne 0) {
        $o = & $toOffset $res[0]
        if ($o -ge 0) {
            $named = & $u16 ($o + 12); $ids = & $u16 ($o + 14)
            for ($i = 0; $i -lt $named + $ids; $i++) {
                $id = & $u32 ($o + 16 + 8 * $i)
                # High bit set = a named type; 0x80000000 would parse as a negative int here.
                if ($id -lt [long]2147483648) { $resTypes.Add([int]$id) }
            }
        }
    }

    $latin1 = [System.Text.Encoding]::GetEncoding(28591).GetString($b)
    [pscustomobject]@{
        Path      = $Path
        Size      = $b.Length
        Subsystem = $subsystem          # 2 = Windows GUI, 3 = console
        Imports   = $imports.ToArray()
        Resources = $resTypes.ToArray() # 3 = icon, 14 = icon group, 16 = version info
        Text      = $latin1
    }
}

# ------------------------------------------------------------------ third-party notices

function Get-LinkedPackages($Meta) {
    $pkgById = @{}
    foreach ($p in $Meta['packages']) { $pkgById[$p['id']] = $p }
    $nodeById = @{}
    foreach ($n in $Meta['resolve']['nodes']) { $nodeById[$n['id']] = $n }
    $members = @{}
    foreach ($id in $Meta['workspace_members']) { $members[$id] = $true }

    $isProcMacro = {
        param($pkg)
        foreach ($t in $pkg['targets']) { if (@($t['kind']) -contains 'proc-macro') { return $true } }
        return $false
    }

    # Walk normal (not build or dev) dependencies from the two binaries. Proc macros only run
    # in the compiler, so neither they nor what only they use ends up in the exes.
    $seen = @{}
    $queue = New-Object System.Collections.Queue
    foreach ($p in $Meta['packages']) {
        if ($members.ContainsKey($p['id']) -and ($p['name'] -eq $GuiCrate -or $p['name'] -eq $CliCrate)) {
            $seen[$p['id']] = $true
            $queue.Enqueue($p['id'])
        }
    }
    if ($queue.Count -ne 2) { Fail "cargo metadata does not list both $GuiCrate and $CliCrate" }
    while ($queue.Count -gt 0) {
        $node = $nodeById[$queue.Dequeue()]
        foreach ($d in @(Get-Key $node 'deps')) {
            if ($null -eq $d) { continue }
            $normal = $false
            foreach ($k in @(Get-Key $d 'dep_kinds')) {
                if ($null -ne $k -and $null -eq (Get-Key $k 'kind')) { $normal = $true }
            }
            if (-not $normal -or $seen.ContainsKey($d['pkg'])) { continue }
            if (& $isProcMacro $pkgById[$d['pkg']]) { continue }
            $seen[$d['pkg']] = $true
            $queue.Enqueue($d['pkg'])
        }
    }
    $list = foreach ($id in $seen.Keys) { if (-not $members.ContainsKey($id)) { $pkgById[$id] } }
    return @($list | Sort-Object { $_['name'] }, { $_['version'] })
}

function Get-LicenseFiles([string]$Dir, $ExtraFile) {
    $files = @()
    if (Test-Path -LiteralPath $Dir) {
        $files += @(Get-ChildItem -LiteralPath $Dir -File |
            Where-Object { $_.Name -match '^(licen[cs]e|copying|copyright|notice|unlicense)' })
        foreach ($sub in @(Get-ChildItem -LiteralPath $Dir -Directory | Where-Object { $_.Name -match '^licen[cs]es?$' })) {
            $files += @(Get-ChildItem -LiteralPath $sub.FullName -File)
        }
    }
    if ($ExtraFile) {
        $p = if ([System.IO.Path]::IsPathRooted($ExtraFile)) { $ExtraFile } else { Join-Path $Dir $ExtraFile }
        if (Test-Path -LiteralPath $p -PathType Leaf) { $files += Get-Item -LiteralPath $p }
    }
    $unique = @{}
    foreach ($f in $files) { $unique[$f.FullName.ToLowerInvariant()] = $f }
    return @($unique.Values | Sort-Object Name)
}

function Read-LicenseText([string]$Path) {
    $t = [System.IO.File]::ReadAllText($Path, $Utf8NoBom)
    # Drop leading blank lines and trailing whitespace only: some texts start with an
    # indented (centred) title.
    return (($t -replace "`r`n", "`n") -replace '^(?:[ \t]*\n)+', '').TrimEnd()
}

# Which of the standard texts in packaging\licenses satisfy an SPDX expression: every
# AND-clause needs one of its OR-alternatives. Returns $null when a clause has none.
function Resolve-StandardTexts([string]$Expr, $Standard) {
    $e = ($Expr -replace '\s+WITH\s+[A-Za-z0-9.+-]+', '') -replace '/', ' OR '
    $picked = @()
    foreach ($clause in ($e -split '\s+AND\s+')) {
        $alts = @(($clause -replace '[()]', '') -split '\s+OR\s+' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
        $have = @($alts | Where-Object { $Standard.ContainsKey($_) })
        if ($have.Count -eq 0) { return $null }
        $picked += $have
    }
    return @($picked | Select-Object -Unique)
}

function New-ThirdPartyNotices($Meta, [string]$Version) {
    $standard = @{}
    foreach ($f in @(Get-ChildItem -LiteralPath (Join-Path $PSScriptRoot 'licenses') -Filter '*.txt' -File)) {
        $standard[[System.IO.Path]::GetFileNameWithoutExtension($f.Name)] = Read-LicenseText $f.FullName
    }

    $texts = New-Object 'System.Collections.Generic.Dictionary[string,int]'
    $textOrder = New-Object System.Collections.Generic.List[string]
    $textUsers = @{}
    $usedStandard = @{}
    $problems = @()
    $addText = {
        param($text, $user)
        if (-not $texts.ContainsKey($text)) {
            $texts[$text] = $textOrder.Count + 1
            $textOrder.Add($text)
            $textUsers[$texts[$text]] = New-Object System.Collections.Generic.List[string]
        }
        $n = $texts[$text]
        if (-not $textUsers[$n].Contains($user)) { $textUsers[$n].Add($user) }
        return $n
    }

    $entries = New-Object System.Text.StringBuilder
    $packages = @(Get-LinkedPackages $Meta)
    foreach ($p in $packages) {
        $label = "$($p['name']) $($p['version'])"
        $expr = Get-Key $p 'license'
        $dir = Split-Path -Parent $p['manifest_path']
        $files = @(Get-LicenseFiles $dir (Get-Key $p 'license_file'))
        $authors = @(Get-Key $p 'authors') | Where-Object { $_ } | ForEach-Object { ($_ -replace '\s*<[^>]*>', '').Trim() }
        $repo = Get-Key $p 'repository'
        if (-not $repo) { $repo = Get-Key $p 'homepage' }

        [void]$entries.AppendLine($label)
        [void]$entries.AppendLine("    Licence:    $(if ($expr) { $expr } else { 'see licence file' })")
        if ($authors) { [void]$entries.AppendLine("    Authors:    $($authors -join ', ')") }
        if ($repo) { [void]$entries.AppendLine("    Source:     $repo") }
        if ($files.Count -gt 0) {
            $refs = foreach ($f in $files) { '[' + (& $addText (Read-LicenseText $f.FullName) $label) + ']' }
            [void]$entries.AppendLine("    Texts:      $($refs -join ' ') (licence files of the crate, below)")
        } elseif ($expr -and ($ids = Resolve-StandardTexts $expr $standard)) {
            foreach ($id in $ids) { $usedStandard[$id] = $true }
            $holder = if ($authors) { $authors -join ', ' } else { "the $($p['name']) authors" }
            [void]$entries.AppendLine("    Copyright:  (c) $holder")
            [void]$entries.AppendLine("    Texts:      the crate ships no licence file; standard text: $($ids -join ', ') (below)")
        } else {
            $problems += "$label (licence: $(if ($expr) { $expr } else { 'none' }))"
        }
        [void]$entries.AppendLine('')
    }
    if ($problems.Count -gt 0) {
        Fail ("no licence text for:`n  " + ($problems -join "`n  ") +
            "`nAdd the licence text as packaging\licenses\<SPDX id>.txt (taken from the crate's repository).")
    }

    # Code copied into this repository.
    $vendoredText = New-Object System.Text.StringBuilder
    $known = @{}
    foreach ($v in $Vendored) {
        $dir = Join-Path $Root $v.Path
        $known[(Resolve-Path -LiteralPath $dir).Path.ToLowerInvariant()] = $true
        $files = @(Get-LicenseFiles $dir $null)
        if ($files.Count -eq 0) { Fail "no licence file in $($v.Path)" }
        $refs = foreach ($f in $files) { '[' + (& $addText (Read-LicenseText $f.FullName) $v.What) + ']' }
        [void]$vendoredText.AppendLine($v.What)
        [void]$vendoredText.AppendLine("    $($v.Origin)")
        [void]$vendoredText.AppendLine("    Licence:    $($v.License)")
        [void]$vendoredText.AppendLine("    Texts:      $($refs -join ' ') (below)")
        [void]$vendoredText.AppendLine('')
    }
    $stray = @(Get-ChildItem -LiteralPath (Join-Path $Root 'crates') -Recurse -File |
        Where-Object { $_.Name -match '^(licen[cs]e|copying|notice)' } |
        Where-Object { -not $known.ContainsKey($_.DirectoryName.ToLowerInvariant()) })
    if ($stray.Count -gt 0) {
        Fail ("licence files under crates\ that the notices do not credit (add them to `$Vendored in build.ps1):`n  " +
            (($stray | ForEach-Object { $_.FullName }) -join "`n  "))
    }

    # The Rust standard library is linked into every Rust program.
    foreach ($id in 'MIT', 'Apache-2.0') {
        if (-not $standard.ContainsKey($id)) { Fail "packaging\licenses\$id.txt is missing" }
        $usedStandard[$id] = $true
    }

    $sb = New-Object System.Text.StringBuilder
    $rule = '=' * 78
    [void]$sb.AppendLine("Video Compressor $Version - third-party notices")
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine(@'
Video Compressor is released under the MIT licence (LICENSE.txt, (c) Kanibal02). It is built
from the open-source components listed below, each under its own licence.

FFmpeg (ffmpeg\ffmpeg.exe and ffmpeg\ffprobe.exe) is bundled unmodified and runs as a separate
program; its licence, exact version and source links are in the ffmpeg folder (LICENSE.txt and
README.txt).

No fonts are bundled: the app uses the fonts that come with Windows.
'@)
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine('CODE ADAPTED INTO VIDEO COMPRESSOR')
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine('')
    [void]$sb.Append($vendoredText.ToString())
    [void]$sb.AppendLine('The Rust standard library (std, core, alloc and their dependencies)')
    [void]$sb.AppendLine('    Copyright (c) The Rust Project Developers - https://github.com/rust-lang/rust')
    [void]$sb.AppendLine('    Licence:    MIT OR Apache-2.0 (standard texts below)')
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine("RUST CRATES LINKED INTO Video Compressor.exe AND vidcomp.exe ($($packages.Count))")
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine('')
    [void]$sb.Append($entries.ToString())
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine('LICENCE TEXTS')
    [void]$sb.AppendLine($rule)
    for ($i = 0; $i -lt $textOrder.Count; $i++) {
        $n = $i + 1
        [void]$sb.AppendLine('')
        [void]$sb.AppendLine("[$n] used by: $($textUsers[$n] -join ', ')")
        [void]$sb.AppendLine('-' * 78)
        [void]$sb.AppendLine($textOrder[$i])
    }
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine($rule)
    [void]$sb.AppendLine('STANDARD LICENCE TEXTS (for components that ship no licence file of their own)')
    [void]$sb.AppendLine($rule)
    foreach ($id in @($usedStandard.Keys | Sort-Object)) {
        [void]$sb.AppendLine('')
        [void]$sb.AppendLine("[$id]")
        [void]$sb.AppendLine('-' * 78)
        [void]$sb.AppendLine($standard[$id])
    }
    return [pscustomobject]@{ Text = $sb.ToString(); Crates = $packages.Count; Texts = $textOrder.Count }
}

# ----------------------------------------------------------------------------- FFmpeg

function Copy-Ffmpeg([string]$Target) {
    if ($FfmpegDir) {
        $ffmpeg = Join-Path $FfmpegDir 'ffmpeg.exe'
        $ffprobe = Join-Path $FfmpegDir 'ffprobe.exe'
        foreach ($f in $ffmpeg, $ffprobe) { if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { Fail "$f not found" } }
    } else {
        $ffmpeg = Find-Program 'ffmpeg.exe'
        $ffprobe = Find-Program 'ffprobe.exe'
        if (-not $ffmpeg -or -not $ffprobe) {
            Fail 'ffmpeg.exe / ffprobe.exe not found on PATH (they get bundled). Put a static FFmpeg build on PATH or pass -FfmpegDir.'
        }
    }
    $bin = Split-Path -Parent $ffmpeg
    if ((Split-Path -Parent $ffprobe) -ne $bin) { Fail "ffmpeg ($ffmpeg) and ffprobe ($ffprobe) come from different folders" }
    # A shared build needs its av*.dll next to it and a package-manager shim is a stub: neither
    # works once copied alone into the app's ffmpeg folder.
    if (@(Get-ChildItem -LiteralPath $bin -Filter 'avcodec*.dll' -File -ErrorAction SilentlyContinue).Count -gt 0) {
        Fail "$bin holds a shared FFmpeg build (avcodec*.dll); bundle a static build instead"
    }
    foreach ($f in $ffmpeg, $ffprobe) {
        if ((Get-Item -LiteralPath $f).Length -lt 10MB) { Fail "$f is under 10 MB - a package-manager shim or a shared build, not a static FFmpeg" }
    }

    $info = Invoke-Captured $ffmpeg @('-hide_banner', '-version')
    if ($info.ExitCode -ne 0 -or -not ($info.Out -match 'ffmpeg version (\S+)')) { Fail "'$ffmpeg -version' failed: $($info.Err)" }
    $ver = $Matches[1]
    # Newer builds end the -version text with "Exiting with exit code 0" on stdout (even with
    # -loglevel quiet); that line is not part of the version information.
    $config = ($info.Out -replace '(?m)^[ \t]*Exiting with exit code -?\d+[ \t]*\r?$', '').Trim()
    if ($config -notmatch '--enable-ffnvcodec') {
        Write-Warning 'this FFmpeg build has no NVIDIA support (--enable-ffnvcodec): NVENC/NVDEC will not work'
    }
    $lic = if ($config -match '--enable-gpl') {
        if ($config -match '--enable-version3') { 'GNU GPL v3' } else { 'GNU GPL v2 or later' }
    } else {
        if ($config -match '--enable-version3') { 'GNU LGPL v3' } else { 'GNU LGPL v2.1 or later' }
    }
    $source = if ($ver -match '-g([0-9a-f]{7,40})') { "https://github.com/FFmpeg/FFmpeg/commit/$($Matches[1])" }
              elseif ($ver -match '^n?(\d+(\.\d+)+)') { "https://ffmpeg.org/releases/ffmpeg-$($Matches[1]).tar.xz" }
              else { 'https://ffmpeg.org/download.html' }
    $builds = if ($config -match 'gyan\.dev') { 'https://www.gyan.dev/ffmpeg/builds/' }
              elseif ($ver -match '-\d{8}$') { 'https://github.com/BtbN/FFmpeg-Builds' }
              else { $null }
    if (-not $builds) { Write-Warning "cannot tell who made this FFmpeg build ($ver); ffmpeg\README.txt will not link its build scripts" }

    $licenseFile = $null
    foreach ($c in @((Join-Path (Split-Path -Parent $bin) 'LICENSE'), (Join-Path (Split-Path -Parent $bin) 'LICENSE.txt'),
                     (Join-Path $bin 'LICENSE'), (Join-Path $bin 'LICENSE.txt'))) {
        if (Test-Path -LiteralPath $c -PathType Leaf) { $licenseFile = $c; break }
    }
    if (-not $licenseFile) { Fail "FFmpeg licence text not found (looked for LICENSE / LICENSE.txt in $bin and the folder above it)" }

    New-Item -ItemType Directory -Force -Path $Target | Out-Null
    Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $Target 'ffmpeg.exe')
    Copy-Item -LiteralPath $ffprobe -Destination (Join-Path $Target 'ffprobe.exe')
    Copy-Item -LiteralPath $licenseFile -Destination (Join-Path $Target 'LICENSE.txt')

    $buildsLine = if ($builds) { "Third-party libraries and build scripts: $builds`n" } else { '' }
    # BtbN publishes one automatic build a day under a release tag that starts with its date,
    # and its scripts of that day fix the revision of every library that is linked in.
    if ($builds -match 'BtbN' -and $ver -match '-(\d{4})(\d{2})(\d{2})$') {
        $day = "$($Matches[1])-$($Matches[2])-$($Matches[3])"
        $buildsLine += "Built by: BtbN FFmpeg-Builds, the automatic build of $day (release tag`n" +
            "autobuild-$day-...). Besides FFmpeg the exes contain the libraries`n" +
            "named in the configuration below (the --enable-lib... entries), each under its own`n" +
            "licence, at the revisions that BtbN's build scripts of that day select.`n"
    }
    Write-TextFile (Join-Path $Target 'README.txt') @"
FFmpeg (ffmpeg.exe, ffprobe.exe) is bundled unmodified with Video Compressor, which runs
it as a separate program. It is licensed under the $lic, see LICENSE.txt.

Version: $ver
Source code: $source
${buildsLine}
Full version and build configuration:

$config
"@
    return [pscustomobject]@{ Version = $ver; License = $lic; From = $bin }
}

# ------------------------------------------------------------------------------- main

if (-not (Test-Path -LiteralPath (Join-Path $Root 'Cargo.toml'))) { Fail "no Cargo.toml in $Root" }
$cargo = Find-Program 'cargo.exe'
if (-not $cargo) { Fail 'cargo not found on PATH - install Rust from https://rustup.rs' }

Step 'Reading the workspace (cargo metadata)'
$m = Invoke-Captured $cargo @('metadata', '--format-version', '1', '--locked', '--filter-platform', $Triple) $Root
if ($m.ExitCode -ne 0) { Fail "cargo metadata failed:`n$($m.Err)" }
$meta = ConvertFrom-JsonText $m.Out
$gui = @($meta['packages'] | Where-Object { $_['name'] -eq $GuiCrate })[0]
$cli = @($meta['packages'] | Where-Object { $_['name'] -eq $CliCrate })[0]
if (-not $gui -or -not $cli) { Fail "the workspace has no $GuiCrate / $CliCrate package" }
$version = $gui['version']
if ($cli['version'] -ne $version) { Fail "$GuiCrate is $version but $CliCrate is $($cli['version'])" }
if (-not ($version -match '^(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?$')) { Fail "unexpected version '$version'" }
$versionNumeric = "$($Matches[1]).$($Matches[2]).$($Matches[3])"
$targetDir = $meta['target_directory']
# An explicit --target puts the packaged build in its own folder (<target dir>\<triple>\release),
# so its static-CRT flags neither rebuild nor overwrite the everyday target\release binaries,
# and they apply only to the shipped code, not to build scripts and proc macros.
$releaseDir = Join-Path $targetDir "$Triple\release"
Write-Host "Version $version, target folder $targetDir"

if (-not $SkipBuild) {
    Step 'Building the release binaries'
    $oldFlags = $env:RUSTFLAGS
    $oldEncoded = $env:CARGO_ENCODED_RUSTFLAGS
    if ($oldEncoded) { Fail 'CARGO_ENCODED_RUSTFLAGS is already set; unset it (build.ps1 sets its own)' }
    try {
        # These flags replace any rustflags from .cargo/config.toml, so keep those in sync.
        # They go through CARGO_ENCODED_RUSTFLAGS (flags separated by 0x1F), which takes
        # precedence over RUSTFLAGS and, unlike it, allows the spaces our paths contain.
        $flags = @()
        if ($oldFlags) { $flags += @($oldFlags -split '\s+' | Where-Object { $_ }) }
        if (-not $DynamicCrt) {
            # Static C runtime: no VCRUNTIME140.dll needed (it is not on every Windows install).
            $flags += @('-C', 'target-feature=+crt-static')
        }
        # The exes keep the source path of every panic location. Without this they would
        # publish this PC's user name and folder layout (C:\Users\<name>\.cargo\registry\...,
        # <repo>\target\...); with it the paths start at /cargo, /rustup and /src.
        foreach ($map in $PathMaps) { $flags += "--remap-path-prefix=$($map.From)=$($map.To)" }
        $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [string][char]0x1F
        Invoke-Native $cargo @('build', '--release', '--locked', '--target', $Triple, '-p', $GuiCrate, '-p', $CliCrate)
    } finally {
        $env:CARGO_ENCODED_RUSTFLAGS = $oldEncoded
    }
}

Step 'Checking the binaries'
$guiPath = Join-Path $releaseDir $GuiBin
$cliPath = Join-Path $releaseDir $CliBin
foreach ($f in $guiPath, $cliPath) { if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { Fail "$f not found - build first (without -SkipBuild)" } }
$guiPe = Read-PeInfo $guiPath
$cliPe = Read-PeInfo $cliPath
if ($guiPe.Subsystem -ne 2) { Fail "$GuiBin is not a Windows GUI program (subsystem $($guiPe.Subsystem)): a console window would open with it. Was it a debug build?" }
if ($cliPe.Subsystem -ne 3) { Fail "$CliBin is not a console program (subsystem $($cliPe.Subsystem))" }
if ($guiPe.Resources -notcontains 14) {
    Fail "$GuiBin has no icon: winresource could not run rc.exe. Install the Windows SDK (Visual Studio Build Tools, 'Desktop development with C++') and rebuild."
}
if ($guiPe.Resources -notcontains 16) { Write-Warning "$GuiBin has no version information" }
if ($guiPe.Text.Contains('VIDCOMP_UPDATE_TEST')) { Fail "$GuiBin was built with the 'selftest' feature; rebuild without it" }
# Nothing of this PC may be readable in the published exes: not the user profile, the cargo and
# rustup folders or the repository path (as text or as UTF-16), and not the account name.
$private = @($PathMaps | ForEach-Object { $_.From }) + @($env:USERPROFILE) | Where-Object { $_ } | Select-Object -Unique
foreach ($pe in $guiPe, $cliPe) {
    $name = [System.IO.Path]::GetFileName($pe.Path)
    $text = $pe.Text.ToLowerInvariant()
    foreach ($p in $private) {
        foreach ($form in @($p, ($p -replace '\\', '/'))) {
            $needle = $form.ToLowerInvariant()
            $wide = ($needle.ToCharArray() -join [string][char]0)
            if ($text.Contains($needle) -or $text.Contains($wide)) {
                Fail "$name contains the local path '$form'. Rebuild without -SkipBuild (build.ps1 remaps source paths); if it still does, a dependency embeds a path that --remap-path-prefix does not cover."
            }
        }
    }
    if ($env:USERNAME -and $env:USERNAME.Length -ge 4) {
        $user = $env:USERNAME.ToLowerInvariant()
        foreach ($sep in '\', '/') {
            if ($text.Contains("users$sep$user$sep")) { Fail "$name contains a path under the user profile of '$($env:USERNAME)'" }
        }
    }
}
foreach ($pe in $guiPe, $cliPe) {
    $name = [System.IO.Path]::GetFileName($pe.Path)
    Write-Host ("{0}: {1:N1} MB, imports {2}" -f $name, ($pe.Size / 1MB), (($pe.Imports | Sort-Object -Unique) -join ', '))
    $crt = @($pe.Imports | Where-Object { $_ -match '^(vcruntime|msvcp)\d' })
    if ($crt.Count -gt 0 -and -not $DynamicCrt) {
        Fail "$name needs $($crt -join ', '), which is not on every PC. Rebuild without -SkipBuild (build.ps1 links the C runtime statically) or pass -DynamicCrt for a test build."
    }
}
$guiPe.Text = $null; $cliPe.Text = $null

Step 'Staging the app folder'
$stage = Join-Path $targetDir "package\$AppName"
if (Test-Path -LiteralPath $stage) {
    # Only ever this folder: it is ours and rebuilt from scratch on every run.
    if ((Split-Path -Leaf $stage) -ne $AppName -or (Split-Path -Leaf (Split-Path -Parent $stage)) -ne 'package') { Fail "refusing to delete $stage" }
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item -LiteralPath $guiPath -Destination (Join-Path $stage $AppExe)
Copy-Item -LiteralPath $cliPath -Destination (Join-Path $stage $CliBin)
Copy-Item -LiteralPath (Join-Path $Root 'LICENSE') -Destination (Join-Path $stage 'LICENSE.txt')
$ff = Copy-Ffmpeg (Join-Path $stage 'ffmpeg')
Write-Host "FFmpeg $($ff.Version) ($($ff.License)) from $($ff.From)"
$notices = New-ThirdPartyNotices $meta $version
Write-TextFile (Join-Path $stage 'THIRD-PARTY-NOTICES.txt') $notices.Text
Write-Host "THIRD-PARTY-NOTICES.txt: $($notices.Crates) crates, $($notices.Texts) distinct licence texts"
Get-ChildItem -LiteralPath $stage -Recurse -File | ForEach-Object {
    Write-Host ("  {0,-34} {1,10:N1} MB" -f $_.FullName.Substring($stage.Length + 1), ($_.Length / 1MB))
}

if ($SkipInstaller) {
    Write-Host ''
    Write-Host "Staged $stage (installer skipped)" -ForegroundColor Green
    return
}

Step 'Building the installer (Inno Setup)'
if (-not $Iscc) {
    $candidates = @((Find-Program 'iscc.exe'))
    foreach ($base in @((Join-Path $env:LOCALAPPDATA 'Programs'), ${env:ProgramFiles(x86)}, $env:ProgramFiles)) {
        if ($base) { $candidates += Join-Path $base 'Inno Setup 6\ISCC.exe' }
    }
    $Iscc = $candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
}
if (-not $Iscc -or -not (Test-Path -LiteralPath $Iscc -PathType Leaf)) {
    Fail 'Inno Setup 6 not found - run: winget install JRSoftware.InnoSetup (or pass -Iscc)'
}
$iss = Join-Path $PSScriptRoot 'installer.iss'
Invoke-Native $Iscc @('/Qp', "/DAppVersion=$version", "/DAppVersionNumeric=$versionNumeric",
    "/DRootDir=$Root", "/DStageDir=$stage", $iss)

$installer = Join-Path $Root "dist\VideoCompressor-Setup-$version.exe"
if (-not (Test-Path -LiteralPath $installer -PathType Leaf)) { Fail "ISCC finished but $installer is missing" }
$item = Get-Item -LiteralPath $installer
$hash = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Host ''
Write-Host "Built $installer" -ForegroundColor Green
Write-Host ("  size    {0:N1} MB ({1} bytes)" -f ($item.Length / 1MB), $item.Length)
Write-Host "  sha256  $hash"
Write-Host 'Upload it to the GitHub release under exactly this name: the in-app updater looks for'
Write-Host 'VideoCompressor-Setup-<version>.exe and checks the size and SHA-256 GitHub reports for it.'
