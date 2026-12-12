#Requires -Version 5.1
<#
.SYNOPSIS
Builds ba and ba-daemon for Windows x64 against the lib in BAKU_LIB_DIR, stamped with
RELEASE_VERSION (BAKU_VERSION), and packs them with the lib as one prefix:

  bin/ba.exe, bin/ba-daemon.exe   executables; they find baku.dll and its runtime DLLs beside
                                  them, wherever the prefix is unpacked (Windows has no rpath)
  bin/baku.dll, bin/*.dll         the library and every runtime DLL from the lib's root
  bin/usd/, bin/materialx/        the USD and MaterialX resource trees those DLLs load
  lib/5.3/                        Blender's data dir (Python, scripts, Cycles kernels)
  skills/baku/                    the agent skill (.opencode/skills/baku), which the README's
                                  setup has agents copy

into <out>/baku-<version>-windows-x64.zip.

It refuses the package when a required file, the skill or the USD/MaterialX trees are missing,
when a PE file in bin/ is not x64, when an executable's transitive imports name an absolute path
or a DLL that is neither in bin/ nor on Windows, or when the Cycles kernels are missing. It runs
the staged ba and ba-daemon (whose imports load baku.dll) with PATH reduced to the system
directories, so only the package's own copies resolve, and checks the version they report.

CI signs between building and packing: -StageOnly leaves <out>/stage/<name>/ unsigned and
prints it; sign the staged files that need it (bin/ba.exe, bin/ba-daemon.exe, bin/baku.dll),
then -Pack re-verifies and zips the tree. A plain run does both, staging in a temp dir. Works in
Windows PowerShell 5.1 and pwsh 7.

.PARAMETER Out
Output directory (created if missing).

.PARAMETER Version
Release version; defaults to RELEASE_VERSION.

.PARAMETER LibDir
The lib this build links against; defaults to BAKU_LIB_DIR, else $HOME\opt\baku\lib.

.PARAMETER Platform
windows-x64 (default); any other value is refused.

.PARAMETER StageOnly
Build, stage into <out>/stage/<name>, verify, and stop.

.PARAMETER Pack
Verify and zip an already staged <out>/stage/<name> (after signing).

.EXAMPLE
tools/release-build.ps1 C:\dist

.EXAMPLE
tools/release-build.ps1 C:\dist -StageOnly
# sign C:\dist\stage\baku-0.4.30-windows-x64\bin\ba.exe, ba-daemon.exe and baku.dll
tools/release-build.ps1 C:\dist -Pack
#>
[CmdletBinding()]
param(
    [string] $Out,

    [string] $Version = $env:RELEASE_VERSION,

    [string] $LibDir = $env:BAKU_LIB_DIR,

    [string] $Platform = 'windows-x64',

    [switch] $StageOnly,

    [switch] $Pack
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

trap {
    [Console]::Error.WriteLine("release-build: $($_.Exception.Message)")
    exit 1
}

function Stop-Build([string] $Message) {
    [Console]::Error.WriteLine("release-build: $Message")
    exit 1
}

. "$PSScriptRoot\msvc.ps1"

# A DLL the loader finds without the package: System32, its downlevel folder, or an API set
# (a virtual DLL name the loader maps through the schema, with no file of its own).
function Test-SystemDll([string] $Name) {
    if ($Name -match '^(api|ext)-ms-') { return $true }
    $system32 = [IO.Path]::Combine($env:SystemRoot, 'System32')
    if (Test-Path -LiteralPath ([IO.Path]::Combine($system32, $Name)) -PathType Leaf) { return $true }
    if (Test-Path -LiteralPath ([IO.Path]::Combine($system32, 'downlevel', $Name)) -PathType Leaf) {
        return $true
    }
    return $false
}

# ---- Verification -----------------------------------------------------------------------------

# The gates: required files and the skill, Cycles kernels, the transitive imports of ba.exe and
# ba-daemon.exe (present in bin/ or on Windows, never a path, and the MSVC runtime app-local),
# and the version both binaries report when only the system directories are on PATH.
function Test-Package([string] $Package, [string] $Version) {
    $bin = [IO.Path]::Combine($Package, 'bin')
    $bad = New-Object System.Collections.Generic.List[string]

    foreach ($relative in @('LICENSE', 'bin/ba.exe', 'bin/ba-daemon.exe', 'bin/baku.dll',
            'skills/baku/SKILL.md')) {
        if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($Package, $relative)) -PathType Leaf)) {
            $bad.Add("no $relative")
        }
    }
    foreach ($relative in @('bin/usd', 'bin/materialx', 'lib/5.3')) {
        if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($Package, $relative)) -PathType Container)) {
            $bad.Add("no $relative")
        }
    }

    $kernels = [IO.Path]::Combine($Package, 'lib', '5.3', 'scripts', 'addons_core', 'cycles', 'lib')
    $kernelCount = 0
    foreach ($pattern in @('kernel_sm_*.cubin.zst', 'kernel_compute_*.ptx.zst', 'kernel_optix*.ptx.zst')) {
        $found = @(Get-ChildItem -LiteralPath $kernels -Filter $pattern -File -ErrorAction SilentlyContinue)
        if ($found.Count -eq 0) {
            $bad.Add("no Cycles kernels $pattern in lib/5.3/scripts/addons_core/cycles/lib")
        }
        $kernelCount += $found.Count
    }

    # MSVC reports both regular and delay-load imports. Check every shipped binary
    # in bin, including libraries loaded at runtime rather than through the import table.
    $binaries = @(Get-ChildItem -LiteralPath $bin -File | Where-Object { $_.Extension -in '.exe', '.dll' })
    $checked = 0
    foreach ($file in $binaries) {
        $headers = & dumpbin.exe /nologo /headers /dependents $file.FullName
        if ($LASTEXITCODE -or !($headers -match '^\s*8664 machine ')) {
            $bad.Add("$($file.Name) is not a readable x64 PE file")
            continue
        }
        $checked++
        foreach ($line in $headers) {
            $import = $line.Trim()
            if ($import -match '^Dump of file ' -or $import -notmatch '\.dll$') { continue }
            # Only the optional NVIDIA denoiser imports the display driver's CUDA API.
            # OIDN loads this plugin dynamically on NVIDIA machines, never on CPU.
            if ($file.Name -eq 'OpenImageDenoise_device_cuda.dll' -and $import -eq 'nvcuda.dll') { continue }
            if ($import -match '[\\/:]') {
                $bad.Add("$($file.Name) imports a path: $import")
            } elseif (!(Test-Path -LiteralPath "$bin\$import" -PathType Leaf) -and
                    ($import -match '^(vcruntime|msvcp|concrt|vccorlib|vcomp)\d' -or !(Test-SystemDll $import))) {
                $bad.Add("$($file.Name) needs $import in bin/")
            }
        }
    }
    $problems = $bad.ToArray()
    if ($problems.Count -gt 0) {
        $first = $problems | Select-Object -Unique | Select-Object -First 40
        Stop-Build ("the package is not complete, relocatable or portable:`n  " + ($first -join "`n  "))
    }

    Write-Output ("Checked {0} PE files: x64, imports resolve to bin/ or Windows (optional nvcuda.dll from the NVIDIA driver), none absolute." -f $checked)
    Write-Output ("Cycles kernels: {0} files in lib/5.3/scripts/addons_core/cycles/lib." -f $kernelCount)

    # The packed binaries, with only the system directories on PATH: the loader must find baku.dll
    # and its dependencies in bin/ itself. ba-daemon --help loads baku.dll but starts nothing.
    $savedPath = $env:PATH
    try {
        $env:PATH = [IO.Path]::Combine($env:SystemRoot, 'System32')
        $reported = (& ([IO.Path]::Combine($bin, 'ba.exe')) --version | Out-String).Trim()
        if ($LASTEXITCODE -ne 0) { Stop-Build "packed ba --version exited $LASTEXITCODE" }
        $daemon = (& ([IO.Path]::Combine($bin, 'ba-daemon.exe')) --help | Out-String).Trim()
        if ($LASTEXITCODE -ne 0) { Stop-Build "packed ba-daemon --help exited $LASTEXITCODE" }
    } finally {
        $env:PATH = $savedPath
    }
    if ($reported -ne "ba $Version" -and -not $reported.StartsWith("ba $Version ")) {
        Stop-Build "ba --version says '$reported', not ba $Version"
    }
    $daemonFirst = ($daemon -split "`r?`n")[0]
    if ($daemonFirst -ne "ba-daemon $Version") {
        Stop-Build "ba-daemon --help says '$daemonFirst', not ba-daemon $Version"
    }
    Write-Output $reported
}

# ---- Archive ----------------------------------------------------------------------------------

function New-Archive([string] $Package, [string] $Out) {
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem

    $name = Split-Path -Leaf $Package
    $archive = [IO.Path]::Combine($Out, "$name.zip")
    if (Test-Path -LiteralPath $archive) { Remove-Item -LiteralPath $archive -Force }

    $files = @(Get-ChildItem -LiteralPath $Package -Recurse -File -Force |
        Sort-Object -Property FullName)
    $zip = [IO.Compression.ZipFile]::Open($archive, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $files) {
            $relative = $file.FullName.Substring($Package.Length + 1).Replace('\', '/')
            [void] [IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $zip, $file.FullName, $relative, [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $zip.Dispose()
    }
    return $archive
}

# ---- Main -------------------------------------------------------------------------------------

if ([string]::IsNullOrWhiteSpace($Out)) {
    [Console]::Error.WriteLine('usage: tools/release-build.ps1 <out> [-StageOnly | -Pack]')
    exit 2
}
if ($StageOnly -and $Pack) {
    [Console]::Error.WriteLine('usage: use -StageOnly or -Pack, not both')
    exit 2
}
if ([Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
    Stop-Build "build $Platform on Windows"
}
if ($Platform -ne 'windows-x64') {
    Stop-Build "unknown platform $Platform (only windows-x64)"
}
if (-not ([Environment]::Is64BitOperatingSystem -and [Environment]::Is64BitProcess)) {
    Stop-Build 'run 64-bit PowerShell on 64-bit Windows'
}
if ([string]::IsNullOrWhiteSpace($env:SystemRoot)) {
    Stop-Build 'SystemRoot is not set'
}
if ([string]::IsNullOrWhiteSpace($Version)) {
    Stop-Build 'set RELEASE_VERSION'
}
if ($Version -notmatch '^[0-9A-Za-z][0-9A-Za-z.-]*$') {
    Stop-Build "version '$Version' has characters a file name cannot hold"
}

$Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
New-Item -ItemType Directory -Force -Path $Out | Out-Null

$root = Split-Path -Parent $PSScriptRoot
$name = "baku-$Version-$Platform"
$stage = [IO.Path]::Combine($Out, 'stage', $name)
$temporary = $null

try {
    if (-not $Pack) {
        # Only a stage needs the lib; -Pack works on a runner that has just the staged tree.
        if ([string]::IsNullOrWhiteSpace($LibDir)) {
            if ([string]::IsNullOrWhiteSpace($HOME)) {
                Stop-Build 'set BAKU_LIB_DIR (no HOME for the default)'
            }
            $LibDir = [IO.Path]::Combine($HOME, 'opt', 'baku', 'lib')
        }
        $LibDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($LibDir)
        foreach ($file in @('baku.dll', 'baku.lib')) {
            if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($LibDir, $file)) -PathType Leaf)) {
                Stop-Build "no $file in $LibDir (set BAKU_LIB_DIR)"
            }
        }
        foreach ($dir in @('5.3', 'usd', 'materialx')) {
            if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($LibDir, $dir)) -PathType Container)) {
                Stop-Build "no $dir/ in $LibDir (set BAKU_LIB_DIR)"
            }
        }

        $skill = [IO.Path]::Combine($root, '.opencode', 'skills', 'baku')
        if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($skill, 'SKILL.md')) -PathType Leaf)) {
            Stop-Build "no .opencode/skills/baku/SKILL.md in $root"
        }

        Push-Location -Path $root
        try {
            # Stamps both binaries without touching Cargo.toml, as the shell script does, and
            # links the same lib this run stages (build.rs reads BAKU_LIB_DIR).
            $env:BAKU_VERSION = $Version
            $env:BAKU_LIB_DIR = $LibDir
            & cargo build --release --locked -p ba-cli -p ba-daemon
            if ($LASTEXITCODE -ne 0) { Stop-Build "cargo build failed (exit $LASTEXITCODE)" }
        } finally {
            Pop-Location
        }

        $targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else {
            [IO.Path]::Combine($root, 'target')
        }
        if (-not [IO.Path]::IsPathRooted($targetRoot)) {
            $targetRoot = [IO.Path]::Combine($root, $targetRoot)
        }
        $target = [IO.Path]::Combine($targetRoot, 'release')
        foreach ($exe in @('ba.exe', 'ba-daemon.exe')) {
            if (-not (Test-Path -LiteralPath ([IO.Path]::Combine($target, $exe)) -PathType Leaf)) {
                Stop-Build "cargo built no $exe in $target"
            }
        }

        $stageParent = if ($StageOnly) { [IO.Path]::Combine($Out, 'stage') } else {
            [IO.Path]::Combine([IO.Path]::GetTempPath(), "baku-release-$([guid]::NewGuid().ToString('N'))")
        }
        if (-not $StageOnly) { $temporary = $stageParent }
        New-Item -ItemType Directory -Force -Path $stageParent | Out-Null

        $package = [IO.Path]::Combine($stageParent, $name)
        if (Test-Path -LiteralPath $package) { Remove-Item -LiteralPath $package -Recurse -Force }
        foreach ($dir in @('bin', 'lib', 'skills')) {
            New-Item -ItemType Directory -Force -Path ([IO.Path]::Combine($package, $dir)) | Out-Null
        }

        foreach ($exe in @('ba.exe', 'ba-daemon.exe')) {
            $program = [IO.Path]::Combine($target, $exe)
            Copy-Item -LiteralPath $program -Destination ([IO.Path]::Combine($package, 'bin')) -Force
        }
        # baku.dll and Blender's runtime DLLs, all flat beside the executable as the loader needs,
        # with the USD and MaterialX trees the DLLs load from the same directory.
        Get-ChildItem -LiteralPath $LibDir -File -Filter '*.dll' | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination ([IO.Path]::Combine($package, 'bin')) -Force
        }
        foreach ($dir in @('usd', 'materialx')) {
            $tree = [IO.Path]::Combine($LibDir, $dir)
            Copy-Item -LiteralPath $tree -Destination ([IO.Path]::Combine($package, 'bin')) -Recurse -Force
        }
        $data = [IO.Path]::Combine($LibDir, '5.3')
        Copy-Item -LiteralPath $data -Destination ([IO.Path]::Combine($package, 'lib')) -Recurse -Force
        Copy-Item -LiteralPath ([IO.Path]::Combine($root, 'LICENSE')) -Destination $package -Force
        Copy-Item -LiteralPath $skill -Destination ([IO.Path]::Combine($package, 'skills')) -Recurse -Force

        Get-ChildItem -LiteralPath "$package\lib\5.3" -Filter '__pycache__' -Recurse -Directory |
            Remove-Item -Recurse -Force
        Test-Package $package $Version
        if ($StageOnly) {
            Write-Output "Staged $package"
            return
        }
    } else {
        $package = $stage
        if (-not (Test-Path -LiteralPath $package -PathType Container)) {
            Stop-Build "no staged package at $package (run -StageOnly first)"
        }
        if ((Split-Path -Leaf $package) -ne $name) {
            Stop-Build "staged package is $(Split-Path -Leaf $package), not $name"
        }
        Test-Package $package $Version
    }

    $archive = New-Archive $package $Out
    $zipLength = (Get-Item -LiteralPath $archive).Length
    $unpacked = (Get-ChildItem -LiteralPath $package -Recurse -File -Force |
        Measure-Object -Property Length -Sum).Sum
    Write-Output ("{0}: {1:N1} MB ({2:N1} MB unpacked)" -f $archive, ($zipLength / 1MB), ($unpacked / 1MB))
} finally {
    if ($temporary -and (Test-Path -LiteralPath $temporary)) {
        Remove-Item -LiteralPath $temporary -Recurse -Force
    }
}