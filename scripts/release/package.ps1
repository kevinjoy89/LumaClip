$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repoRoot 'target' }
$distDir = if ($env:LUMACLIP_DIST_DIR) { $env:LUMACLIP_DIST_DIR } else { Join-Path $repoRoot 'dist' }
$version = if ($env:LUMACLIP_VERSION) {
    $env:LUMACLIP_VERSION
} else {
    $manifest = Get-Content (Join-Path $repoRoot 'crates/gpui-shell/Cargo.toml')
    $versionLine = $manifest | Where-Object { $_ -match '^version = "([^"]+)"$' } | Select-Object -First 1
    if (-not $versionLine) { throw '无法从 crates/gpui-shell/Cargo.toml 读取版本' }
    [regex]::Match($versionLine, '^version = "([^"]+)"$').Groups[1].Value
}
$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-package-{0}" -f [Guid]::NewGuid())

try {
    Push-Location $repoRoot
    cargo build --release --workspace --all-features --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

    $binaryPaths = Get-ChildItem (Join-Path $targetDir 'release') -File -Filter 'lumaclip-native.exe' |
        Where-Object { $_.Name -notlike '*.d.exe' }
    if (-not $binaryPaths) {
        throw '没有找到 LumaClip 可执行文件；请先提供 lumaclip-native binary target。'
    }

    New-Item -ItemType Directory -Force (Join-Path $stageDir 'bin'), (Join-Path $stageDir 'docs') | Out-Null
    foreach ($binary in $binaryPaths) {
        Copy-Item $binary.FullName (Join-Path $stageDir 'bin')
    }
    Copy-Item (Join-Path $repoRoot 'README.md'), (Join-Path $repoRoot 'LICENSE-MIT'), (Join-Path $repoRoot 'LICENSE-APACHE') $stageDir
    Copy-Item (Join-Path $repoRoot 'docs/release.md'), (Join-Path $repoRoot 'docs/platform-capabilities.md') (Join-Path $stageDir 'docs')

    New-Item -ItemType Directory -Force $distDir | Out-Null
    $archive = Join-Path $distDir "lumaclip-$version-windows-$([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture).zip"
    if (Test-Path $archive) { Remove-Item $archive -Force }
    Compress-Archive -Path (Join-Path $stageDir '*') -DestinationPath $archive
    (Get-FileHash -Algorithm SHA256 -Path $archive).Hash.ToLowerInvariant() + "  " + [System.IO.Path]::GetFileName($archive) |
        Set-Content -Encoding ascii ($archive + '.sha256')
    Write-Output $archive
}
finally {
    Pop-Location
    if (Test-Path $stageDir) { Remove-Item $stageDir -Recurse -Force }
}
