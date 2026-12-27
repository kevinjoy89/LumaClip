param(
    [Parameter(Mandatory = $true)]
    [string]$Archive
)

$ErrorActionPreference = 'Stop'

<#
.SYNOPSIS
 在解压前校验 ZIP 成员路径和文件类型
.PARAMETER ArchivePath
 待验证的 ZIP 归档
.OUTPUTS
 无
#>
function Test-ArchiveMembers {
    param([Parameter(Mandatory = $true)][string]$ArchivePath)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        foreach ($entry in $zip.Entries) {
            $normalized = $entry.FullName.Replace('\', '/')
            if ([string]::IsNullOrEmpty($normalized) -or $normalized.EndsWith('/')) { continue }
            if ($normalized.StartsWith('/') -or $normalized.Contains(':') -or
                (($normalized -split '/') -contains '..')) {
                throw "归档包含不安全路径：$($entry.FullName)"
            }
            $unixMode = (([uint32]$entry.ExternalAttributes -shr 16) -band 0xF000)
            if ($unixMode -eq 0xA000) {
                throw "归档包含符号链接：$($entry.FullName)"
            }
        }
    }
    finally {
        $zip.Dispose()
    }
}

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
if ($expectedHash -notmatch '^[0-9a-f]{64}$') {
    throw "SHA256 校验文件格式无效：$checksumFile"
}
$actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash.ToLowerInvariant()
if ($expectedHash -ne $actualHash) {
    throw "SHA256 校验失败：$Archive"
}

Test-ArchiveMembers -ArchivePath $Archive

$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-verify-{0}" -f [Guid]::NewGuid())
try {
    Expand-Archive -LiteralPath $Archive -DestinationPath $stageDir
    $binary = Join-Path $stageDir 'bin/lumaclip-native.exe'
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        throw "归档缺少 bin/lumaclip-native.exe：$Archive"
    }
    foreach ($requiredFile in @('README.md', 'LICENSE', 'docs/release.md', 'docs/platform-capabilities.md', 'docs/performance-benchmark.md', 'install.ps1', 'start.ps1', 'uninstall.ps1')) {
        if (-not (Test-Path -LiteralPath (Join-Path $stageDir $requiredFile) -PathType Leaf)) {
            throw "归档缺少文件 $requiredFile：$Archive"
        }
    }
    foreach ($forbiddenFile in @('LICENSE-APACHE', 'LICENSE-MIT')) {
        $foundForbidden = Get-ChildItem -LiteralPath $stageDir -Recurse -Force -ErrorAction Stop |
            Where-Object { $_.Name -eq $forbiddenFile } |
            Select-Object -First 1
        if ($null -ne $foundForbidden) {
            throw "归档不应包含旧许可文件 $forbiddenFile：$Archive"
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
