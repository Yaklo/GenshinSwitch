#Requires -Version 7.0
[CmdletBinding()]
param(
    [switch]$Test,
    [switch]$Offline,
    [string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
# Keep the single-file release separate from the source tree and Cargo's
# intermediates. Standard users might not be able to write to the OS drive root.
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $drive = [IO.Path]::GetPathRoot($root)
    $base = if ($drive -eq "$env:SystemDrive\" -or $drive.StartsWith('\\')) {
        $env:USERPROFILE
    } else {
        $drive
    }
    $OutputDirectory = Join-Path $base 'GenshinSwitch'
}
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$destination = Join-Path $output 'GenshinSwitch.exe'
Push-Location -LiteralPath $root
try {
    if (-not (Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue)) {
        $cargoHome = $env:CARGO_HOME
        if ([string]::IsNullOrWhiteSpace($cargoHome)) {
            $cargoHome = Join-Path $env:USERPROFILE '.cargo'
        }
        $cargoBin = Join-Path $cargoHome 'bin'
        if (-not (Test-Path -LiteralPath (Join-Path $cargoBin 'cargo.exe') -PathType Leaf)) {
            throw 'Install Rust stable MSVC and add Cargo to PATH or set CARGO_HOME.'
        }
        $env:PATH = "$cargoBin;$env:PATH"
    }
    $options = @('--release', '--locked')
    if ($Offline) { $options += '--offline' }
    $env:TMP = $env:TEMP = (New-Item -ItemType Directory -Path target\test-tmp -Force).FullName
    if ($Test) {
        cargo test @options --lib
        if ($LASTEXITCODE -ne 0) { throw 'Tests failed.' }
    }
    cargo build @options
    if ($LASTEXITCODE -ne 0) { throw 'Build failed.' }
    $source = (Get-Item -LiteralPath 'target\release\genshin-switch.exe').FullName
    $expected = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    $folder = [IO.Directory]::CreateDirectory($output)
    if ($folder.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "请指定普通目录作为发布位置 $output"
    }
    if (Test-Path -LiteralPath $destination) {
        $existing = Get-Item -LiteralPath $destination -Force
        if ($existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $existing.VersionInfo.ProductName -ne 'GenshinSwitch') {
            throw "目标路径已被其他文件占用 $destination"
        }
    }
    # Verify before replacing the previous build. A locked executable or
    # failed copy leaves the existing portable release in place.
    $staged = Join-Path $output ("GenshinSwitch-{0}.tmp" -f [Guid]::NewGuid())
    [IO.File]::Copy($source, $staged, $false)
    try {
        if ((Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne $expected) {
            throw '发布文件与编译产物不一致'
        }
        [IO.File]::Move($staged, $destination, $true)
    } finally {
        if (Test-Path -LiteralPath $staged -PathType Leaf) {
            Remove-Item -LiteralPath $staged -Force
        }
    }
    Write-Host "便携版输出位置 $destination"
    Get-FileHash -LiteralPath $destination -Algorithm SHA256
} finally {
    Pop-Location
}
