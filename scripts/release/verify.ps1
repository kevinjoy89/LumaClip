param(
    [Parameter(Mandatory = $true)]
    [string]$Archive
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) {
    throw "找不到 Windows 发布归档：$Archive"
}
if (-not $Archive.EndsWith('.zip', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Windows 发布归档必须是 .zip：$Archive"
}

$checksumFile = "$Archive.sha256"
if (-not (Test-Path -LiteralPath $checksumFile -PathType Leaf)) {
    throw "缺少 SHA256 校验文件：$checksumFile"
}
$expectedHash = (Get-Content -LiteralPath $checksumFile | Select-Object -First 1).Split(' ', [System.StringSplitOptions]::RemoveEmptyEntries)[0].ToLowerInvariant()
$actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash.ToLowerInvariant()
if ($expectedHash -ne $actualHash) {
    throw "SHA256 校验失败：$Archive"
}

$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-verify-{0}" -f [Guid]::NewGuid())
try {
    Expand-Archive -LiteralPath $Archive -DestinationPath $stageDir
    $binary = Join-Path $stageDir 'bin/lumaclip-native.exe'
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        throw "归档缺少 bin/lumaclip-native.exe：$Archive"
    }
    foreach ($requiredFile in @('README.md', 'LICENSE-MIT', 'LICENSE-APACHE', 'docs/release.md', 'docs/platform-capabilities.md')) {
        if (-not (Test-Path -LiteralPath (Join-Path $stageDir $requiredFile) -PathType Leaf)) {
            throw "归档缺少文件 $requiredFile：$Archive"
        }
    }
    $versionOutput = & $binary --version
    if ($versionOutput -notmatch '^lumaclip-native\s+') {
        throw "入口版本输出不符合约定：$versionOutput"
    }
    Write-Output "发布归档验证通过：$Archive ($versionOutput)"
}
finally {
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force
    }
}
