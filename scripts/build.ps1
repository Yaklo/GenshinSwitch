[CmdletBinding()]
param([switch]$Test, [switch]$Offline)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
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
    $output = (New-Item -ItemType Directory -Path dist -Force).FullName
    Copy-Item -LiteralPath 'target\release\genshin-switch.exe' -Destination "$output\GenshinSwitch.exe" -Force
    Get-FileHash -LiteralPath "$output\GenshinSwitch.exe" -Algorithm SHA256
} finally {
    Pop-Location
}
