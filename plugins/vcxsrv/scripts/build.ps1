# SPDX-License-Identifier: MIT
# Run in a fresh x64 PowerShell 7 process with VS 2022 C++ Build Tools.
param(
    [Parameter(Mandatory)][ValidateSet('x64', 'arm64')][string]$Arch,
    [string]$Cache,
    [string]$Work,
    [string]$Arm64Tools,
    [int]$Jobs = 8
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$root = Split-Path $PSScriptRoot -Parent
$dist = Join-Path $root 'dist'
if (!$Cache) { $Cache = Join-Path $dist 'cache' }
if (!$Work) { $Work = Join-Path $dist "work-$Arch" }
$Work = [IO.Path]::GetFullPath($Work)
$Cache = [IO.Path]::GetFullPath($Cache)
if ($Work -match '[^\x21-\x7e]') { throw 'Use a short ASCII -Work path without spaces for mhmake.' }
if (Test-Path -LiteralPath $Work) { throw "Choose a fresh -Work directory: $Work" }
New-Item -ItemType Directory -Path $dist,$Cache -Force | Out-Null
$src = Join-Path $Work 'src'
New-Item -ItemType Directory -Path $src | Out-Null
$revision = 'b1c7712a2584b263f44fa24e8c493f4f59c472ea'
$version = '21.1.16.1'
$plugin = Get-Content -Raw -LiteralPath "$root/plugin.json" | ConvertFrom-Json

function Get-PinnedFile([string]$Name, [string]$Url, [string]$Hash) {
    $path = Join-Path $Cache $Name
    if (!(Test-Path -LiteralPath $path)) {
        curl.exe --fail --silent --show-error --location --proto '=https' --retry 3 $Url -o $path
    }
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $Hash) {
        throw "Checksum mismatch: $Name"
    }
    return $path
}

$archive = Get-PinnedFile "vcxsrv-$revision.tar.gz" "https://codeload.github.com/marchaesen/vcxsrv/tar.gz/$revision" 'A73B30DB3EB6B60EFD181A1CD7FA39BC6DF8F0D4C973D6C8416A856B0BF55B28'
$flex = Get-PinnedFile 'win_flex_bison-2.5.25.zip' 'https://github.com/lexxmark/winflexbison/releases/download/v2.5.25/win_flex_bison-2.5.25.zip' '8D324B62BE33604B2C45AD1DD34AB93D722534448F55A16CA7292DE32B6AC135'
# Only architecture-neutral keyboard and bitmap font data come from the pinned NSIS archive.
# The installer is never executed and none of its binaries enter either package.
$installer = "vcxsrv-64.$version.installer.exe"
if (Test-Path -LiteralPath "$root/xkbdata/rules/base") {
    Copy-Item -Recurse -LiteralPath "$root/xkbdata" -Destination "$Work/xkbdata"
    Copy-Item -Recurse -LiteralPath "$root/fonts" -Destination "$Work/fonts"
} else {
    $data = Get-PinnedFile $installer "https://github.com/marchaesen/vcxsrv/releases/download/$version/$installer" 'DF7FED8F49665D0592528AB6BE9D07111EA73C6848283D128B77690E05B8F90B'
    $seven = if ($env:SEVEN_ZIP) { $env:SEVEN_ZIP } else { "$env:ProgramFiles\7-Zip\7z.exe" }
    & $seven x -y $data "-o$Work" 'xkbdata/*' 'fonts/misc/*' | Out-Null
}
tar.exe -xzf $archive --strip-components 1 -C $src
Expand-Archive -LiteralPath $flex -DestinationPath "$Work/tools"
python -m venv "$Work/venv"
$env:PYTHON3 = "$Work\venv\Scripts\python.exe"
& $env:PYTHON3 -m pip install --disable-pip-version-check 'lxml==6.2.1' 'Mako==1.4.3' 'PyYAML==6.0.5' 'packaging==26.2'
$env:WINFLEX_DIR = "$Work\tools"
$env:MHMAKECONF = $src
$env:IS64 = '1'
$env:TMP = $env:TEMP = $Work
$env:CL = '/utf-8'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -version '[17,18)' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'VS 2022 C++ Build Tools are required' }
Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
$gitTools = [IO.Path]::GetFullPath("$(git --exec-path)/../../../usr/bin")
if (!(Test-Path -LiteralPath "$gitTools/sed.exe")) { throw 'Install Git for Windows with its Unix tools.' }
function Enter-Compiler([string]$Target) {
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments "-arch=$Target -host_arch=amd64" | Out-Null
    $env:PATH = "$Work\tools;$Work\venv\Scripts;$env:PATH;$gitTools"
}
function Add-SourcePatch([string]$Name) {
    git apply --check "$root/patches/$Name.patch"
    git apply "$root/patches/$Name.patch"
}
Set-Location $src
Add-SourcePatch 'msvc-build'
Add-SourcePatch 'loopback-only'
Add-SourcePatch 'binary-auth'
Add-SourcePatch 'quiet-xkbcomp'
Enter-Compiler 'amd64'
# Pre-generate this target with Git Bash. Upstream's rule assumes a WSL distro.
& "$gitTools/bash.exe" ./xorg-server/dix/generate-atoms xorg-server/dix/BuiltInAtoms xorg-server/dix/initatoms.c
$make = "$src\tools\mhmake\Release64\mhmake.exe"
MSBuild.exe tools/mhmake/mhmakevc10.sln -t:Build -p:Configuration=Release -p:Platform=x64 "-m:$Jobs" -nologo -verbosity:minimal
if ($Arch -eq 'arm64') {
    # makekeys runs during the build and must stay native to the build machine.
    & $make "-P$Jobs" -C 'libX11\src\util' MAKESERVER=0 'obj64\release\makekeys.exe'
    Copy-Item 'libX11/src/util/obj64/release/makekeys.exe' 'tools/makekeys-host.exe'
    Add-SourcePatch 'arm64'
    if (!$Arm64Tools) { $Arm64Tools = $env:VCToolsInstallDir }
    $compiler = Join-Path $Arm64Tools 'bin\Hostx64\arm64'
    $sdk = Join-Path "$env:WindowsSdkDir\Lib" $env:WindowsSDKVersion
    foreach ($required in @("$compiler\cl.exe", "$Arm64Tools\lib\arm64\msvcrt.lib",
                            "$sdk\um\arm64\kernel32.lib", "$sdk\ucrt\arm64\ucrt.lib")) {
        if (!(Test-Path -LiteralPath $required)) { throw "Missing ARM64 build component: $required" }
    }
    $env:PATH = "$compiler;$env:PATH"
    $env:LIB = "$Arm64Tools\lib\arm64;$sdk\ucrt\arm64;$sdk\um\arm64"
    $env:VSCMD_ARG_TGT_ARCH = 'arm64'
    $env:Platform = 'ARM64'
    # MSBuild's ARM64 platform targets are absent from a standalone toolchain.
    Set-Location "$src/freetype/builds/windows/vc2010"
    [xml]$ft = [IO.File]::ReadAllText("$PWD/freetype.vcxproj")
    $units = @($ft.Project.ItemGroup.ClCompile | Where-Object { $_.Include } | ForEach-Object { $_.Include })
    $out = "$src\freetype\objs\ARM64\Release"
    New-Item -ItemType Directory -Path $out -Force | Out-Null
    cl.exe /nologo /LD /MD /O2 "/MP$Jobs" /DWIN32 /DNDEBUG /D_LIB /D_CRT_SECURE_NO_WARNINGS /DFT2_BUILD_LIBRARY /DDLL_EXPORT /I../../../include "/Fo$out\" $units /link /OUT:"$out\freetype.dll" /IMPLIB:"$out\freetype.lib"
} else {
    MSBuild.exe freetype/MSBuild.sln -t:Build -p:Configuration=Release "-p:Platform=$Arch" "-m:$Jobs" -nologo -verbosity:minimal
}
Set-Location "$src/pthreads"
nmake.exe VC-static
Set-Location $src
if ($Arch -eq 'arm64') {
    # SDK 26100's inline wchar routines need NEON types before X11 headers.
    $env:CL += ' /FIarm64_neon.h'
}
& $make "-P$Jobs" -C xorg-server MAKESERVER=1 'obj64\servrelease\vcxsrv.exe'
& $make "-P$Jobs" -C xkbcomp MAKESERVER=0 'obj64\release\xkbcomp.exe'
node "$PSScriptRoot/package.mjs" $Arch $src "$Work/xkbdata"
if ($Arch -eq 'x64') {
    & $env:PYTHON3 -B "$PSScriptRoot/verify.py" x64 "$dist/vcxsrv-$($plugin.version)-x86_64-pc-windows-msvc.zip"
    # One complete upstream snapshot plus the changes and build instructions
    # serves both CPU targets. Include the exact keyboard and font data used.
    tar.exe -czf "$dist/vcxsrv-$($plugin.version)-source.tar.gz" -C $Cache (Split-Path $archive -Leaf) -C $Work xkbdata -C "$Work/selected" fonts -C $root patches scripts plugin.json LICENSE NOTICE README.md README.en.md
}
