# Build the same pinned Blender/Cycles library as build-blender.sh, using VS 2022 x64.
# For Cargo tests, prepend BAKU_LIB_DIR to PATH in the invoking shell.
[CmdletBinding()]
param(
    [int]$Jobs = [Math]::Min(6, [Environment]::ProcessorCount),
    [switch]$ConfigureOnly
)
$ErrorActionPreference = 'Stop'
function Invoke-Checked($Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE) { throw "$Program failed ($LASTEXITCODE)" }
}
function Location-Or($Override, $Default) {
    if ($Override) { return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Override) }
    return $Default
}
$root = Location-Or $env:BLENDER_SRC_ROOT "$HOME\src"
$src = Location-Or $env:BLENDER_DIR "$root\blender"
$libs = Location-Or $env:BLENDER_LIBDIR "$src\lib\windows_x64"
$build = Location-Or $env:BLENDER_BUILD_DIR "$root\build-baku"
$optix = "$root\optix-dev"
$prefix = Location-Or $env:BAKU_LIB_DIR "$HOME\opt\baku\lib"
$patch = Location-Or $env:BAKU_PATCH "$PSScriptRoot\..\patches\blender-5.3-ba-lib.patch"
$hash = (Get-FileHash -LiteralPath $patch -Algorithm SHA256).Hash.ToLowerInvariant()
if ($Jobs -lt 1) { throw 'Jobs must be positive' }

. "$PSScriptRoot\msvc.ps1"

function Checkout($Dir, $Url, $Ref) {
    if (!(Test-Path "$Dir\.git")) {
        Invoke-Checked git @('clone', '-c', 'core.autocrlf=false', '--depth', '1', '--branch', $Ref, $Url, $Dir)
    }
}
Checkout $src https://projects.blender.org/blender/blender.git v5.3.0
if ((Invoke-Checked git @('-C', $src, 'rev-parse', 'HEAD')) -ne '02f0899d78e374b63e7181d9061e1f7ab03419cc') {
    throw "Expected Blender 5.3.0 (02f0899d) in $src"
}
# Fetch Blender's exact submodule revision, including Git LFS payloads.
$libCommit = '4d0478217fd7f53e785cdbac95de8f726f35cd55'
if (!(Test-Path "$libs\.git")) {
    Invoke-Checked git @('init', '-q', $libs)
    Invoke-Checked git @('-C', $libs, 'remote', 'add', 'origin', 'https://projects.blender.org/blender/lib-windows_x64.git')
    Invoke-Checked git @('-C', $libs, 'fetch', '--depth', '1', 'origin', $libCommit)
    Invoke-Checked git @('-C', $libs, '-c', 'core.autocrlf=false', 'checkout', '-q', 'FETCH_HEAD')
}
Checkout $optix https://github.com/NVIDIA/optix-dev.git v8.1.0
if ((Invoke-Checked git @('-C', $libs, 'rev-parse', 'HEAD')) -ne $libCommit) { throw "Wrong Blender 5.3 Windows libraries in $libs" }
if ((Invoke-Checked git @('-C', $optix, 'rev-parse', 'HEAD')) -ne '50021ea0af6d41609a97777ceebbdf1e1d34efe7') { throw "Expected OptiX v8.1.0 in $optix" }
Invoke-Checked git @('-C', $libs, 'lfs', 'pull')
if (Test-Path "$src\source\creator\ba_shim.h") {
    Invoke-Checked git @('-C', $src, 'apply', '--reverse', '--check', $patch)
} else {
    Invoke-Checked git @('-C', $src, 'apply', $patch)
}

Invoke-Checked cmake @(
    '-S', $src, '-B', $build, '-G', 'Ninja',
    '-C', "$src\build_files\cmake\config\blender_headless.cmake",
    '-DCMAKE_BUILD_TYPE=Release', "-DCMAKE_INSTALL_PREFIX=$prefix", "-DLIBDIR:PATH=$libs",
    '-DWITH_INSTALL_PORTABLE=ON', '-DWITH_BAKU_LIB=ON', "-DBAKU_LIB_PATCH=$hash",
    '-DWITH_HEADLESS=ON', '-DWITH_CODEC_FFMPEG=ON', '-DWITH_AUDASPACE=ON', '-DWITH_CODEC_SNDFILE=ON',
    '-DWITH_PYTHON=ON', '-DWITH_PYTHON_INSTALL=ON', '-DWITH_CYCLES=ON',
    '-DWITH_CYCLES_DEVICE_HIP=OFF', '-DWITH_CYCLES_DEVICE_ONEAPI=OFF', '-DWITH_XR_OPENXR=OFF',
    '-DWITH_SDL=OFF', '-DWITH_BLENDER_THUMBNAILER=OFF', '-DWITH_CPU_CHECK=OFF',
    '-DWITH_VULKAN_BACKEND=ON', '-DWITH_OPENGL_BACKEND=OFF',
    '-DWITH_CYCLES_DEVICE_CUDA=ON', '-DWITH_CYCLES_DEVICE_OPTIX=ON', '-DWITH_CYCLES_CUDA_BINARIES=OFF',
    '-DWITH_CUDA_DYNLOAD=ON', "-DOPTIX_ROOT_DIR:PATH=$optix",
    '-DWITH_WINDOWS_BUNDLE_CRT=OFF', '-DWITH_WINDOWS_RELEASE_PDB=OFF'
)
if ($ConfigureOnly) { return }
Invoke-Checked ninja @('-C', $build, '-j', $Jobs, 'install')

# MSVC's app-local redistributable, without Blender.exe's side-by-side manifest.
$crt = Join-Path $env:VCToolsRedistDir 'x64\Microsoft.VC143.CRT'
Copy-Item "$crt\*.dll" -Destination $prefix
foreach ($file in 'baku.dll','baku.lib','include\ba_shim.h','msvcp140.dll','5.3\python\lib\os.py') {
    if (!(Test-Path -LiteralPath "$prefix\$file" -PathType Leaf)) { throw "Missing $prefix\$file" }
}

# Same trim as build-blender.sh. The Windows stdlib lives directly in python/lib.
$data = "$prefix\5.3"
$python = "$data\python\lib"
$site = "$python\site-packages"
$addons = "$data\scripts\addons_core"
function Remove-Bundled($Dir, [string[]]$Names) {
    Get-ChildItem -LiteralPath $Dir -Force | Where-Object {
        foreach ($pattern in $Names) { if ($_.Name -like $pattern) { return $true } }
    } | Remove-Item -Recurse -Force
}
# Blender installs every prebuilt OIDN backend. Match the Cycles devices enabled above:
# HIP and oneAPI need driver runtimes which the Windows build does not use.
Remove-Bundled $prefix @('OpenImageDenoise_device_hip.dll', 'OpenImageDenoise_device_sycl.dll')
Remove-Bundled "$data\python" @('bin')
Remove-Bundled $python @('ensurepip','venv','pydoc_data')
Remove-Bundled $site @(
    'pip','setuptools','pkg_resources','_distutils_hack','Cython','pyximport','pyproject_metadata',
    'pip-*.dist-info','setuptools-*.dist-info','Cython-*.dist-info','Cython-*.egg-info','pyproject_metadata-*.dist-info',
    'cython.py','distutils-precedence.pth','pxr','MaterialX','opentimelineio','PyOpenColorIO',
    'Imath.py','openvdb*.pyd','pyopenvdb*.pyd','OpenEXR*.pyd','docutils','autopep8.py','pycodestyle.py',
    'docutils-*.dist-info','autopep8-*.dist-info','pycodestyle-*.dist-info'
)
Remove-Bundled $addons @('rigify','hydra_storm','viewport_vr_preview','ui_translate','node_wrangler')

# Only the CUDA and OptiX kernels from the SHA-256 verified official Windows distribution.
$patterns = 'kernel_sm_*.cubin.zst','kernel_compute_*.ptx.zst','kernel_optix*.ptx.zst'
$relative = '5.3/scripts/addons_core/cycles/lib'
$portable = Location-Or $env:PORTABLE_BLENDER_DIR "$root\blender-portable"
if (!$env:PORTABLE_BLENDER_DIR -and !(Test-Path "$portable/$relative")) {
    $zip = Join-Path $build 'blender-5.3.0-windows-x64.zip'
    try {
        Invoke-Checked curl.exe @('-fsSL', '--retry', '3', '-o', $zip,
            'https://download.blender.org/release/Blender5.3/blender-5.3.0-windows-x64.zip')
        if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne '3ac567a63d59d9934f7b9213bfb27ba05760e1fb366f8f55c381573ec3eabfa8') {
            throw 'Blender Windows distribution checksum mismatch'
        }
        New-Item -ItemType Directory -Force -Path $portable | Out-Null
        $members = $patterns | ForEach-Object { "*/$relative/$_" }
        Invoke-Checked tar.exe (@('-xf', $zip, '-C', $portable, '--strip-components', '1') + $members)
    } finally {
        if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip }
    }
}
New-Item -ItemType Directory -Force -Path "$prefix/$relative" | Out-Null
foreach ($pattern in $patterns) {
    $files = Get-ChildItem -LiteralPath "$portable/$relative" -File -Filter $pattern
    if (!$files) { throw "Missing Cycles kernels: $portable/$relative/$pattern" }
    $files | Copy-Item -Destination "$prefix/$relative"
}

$header = Get-Content -Raw -LiteralPath "$prefix\include\ba_shim.h"
$expected = [regex]::Matches($header, '(?m)^BA_API[^\r\n(]*\b(ba_\w+)\(') | ForEach-Object { $_.Groups[1].Value }
$symbols = Invoke-Checked dumpbin.exe @('/nologo', '/exports', "$prefix\baku.dll")
$exported = foreach ($line in $symbols) {
    if ($line -match '\s(ba_\w+)\s*$') { $Matches[1] }
}
if (!$expected -or !$exported) { throw 'Missing Baku ABI' }
$diff = Compare-Object $expected $exported
if ($diff) { throw "DLL/header ABI mismatch: $($diff | Out-String)" }
Write-Host "Installed $prefix\baku.dll ($($expected.Count) ba_* exports); patch $hash"
