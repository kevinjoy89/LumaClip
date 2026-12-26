[CmdletBinding()]
param(
    [string]$Source,
    [string]$InstallDir,
    [ValidateSet('windows')]
    [string]$Platform = 'windows'
)

$ErrorActionPreference = 'Stop'
$managedMarkerName = '.lumaclip-managed'
$releaseFiles = @(
    'bin/lumaclip-native.exe',
    'README.md',
    'LICENSE-MIT',
    'LICENSE-APACHE',
    'docs/release.md',
    'docs/platform-capabilities.md',
    'docs/performance-benchmark.md',
    'install.ps1',
    'start.ps1',
    'uninstall.ps1'
)
$archiveStage = $null
$upgradeStage = $null
$backupStage = $null
$rollbackActive = $false
$replacementStarted = $false
$installDirExisted = $false
$oldManagedFiles = @()
$backedUpFiles = @()
$installedFiles = @()
$createdDirectories = @()
$lockStream = $null
$lockBusyMessage = '另一个安装或卸载正在进行，请稍后重试'

<#
 .SYNOPSIS
 安全地把 Windows ZIP 发布归档安装到用户目录
 .PARAMETER Source
 ZIP 归档路径或已解压的发布目录
 .PARAMETER InstallDir
 安装目标目录，优先使用 LUMACLIP_INSTALL_DIR
 .PARAMETER Platform
 发布目标平台，当前只接受 windows
 .OUTPUTS
 无
 .NOTES
 该脚本只提供用户目录下的可移植安装，不创建 MSI 或系统服务；安装和升级不会修改或删除已有的历史与设置数据
#>
function Fail-Install {
    param([Parameter(Mandatory = $true)][string]$Message)
    throw "LumaClip 安装失败：$Message"
}

<#
 .SYNOPSIS
 判断路径是否指向重解析点
 .PARAMETER PathValue
 待检查路径
 .OUTPUTS
 是符号链接或其他重解析点时返回真
#>
function Test-ReparsePoint {
    param([Parameter(Mandatory = $true)][string]$PathValue)
    $item = Get-Item -LiteralPath $PathValue -Force -ErrorAction SilentlyContinue
    return $item -and (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
}

<#
 .SYNOPSIS
 规范化安装目录并拒绝宽泛目标
 .PARAMETER PathValue
 安装目录
 .OUTPUTS
 规范化后的绝对路径
#>
function Resolve-InstallDirectory {
    param([Parameter(Mandatory = $true)][string]$PathValue)
    if ([string]::IsNullOrWhiteSpace($PathValue)) { Fail-Install '安装目录不能为空' }
    $fullPath = [System.IO.Path]::GetFullPath($PathValue)
    $root = [System.IO.Path]::GetPathRoot($fullPath)
    if ($fullPath.TrimEnd('\') -eq $root.TrimEnd('\')) { Fail-Install "拒绝把根目录作为安装目标：$fullPath" }
    $fullPath = $fullPath.TrimEnd('\')
    $homePath = if ($env:USERPROFILE) { [System.IO.Path]::GetFullPath($env:USERPROFILE) } else { $null }
    if ($homePath -and $fullPath.TrimEnd('\') -eq $homePath.TrimEnd('\')) {
        Fail-Install "拒绝把用户主目录作为安装目标：$fullPath"
    }
    return $fullPath
}

<#
 .SYNOPSIS
 返回与安装目标绑定并供安装器和卸载器共享的锁文件路径
 .PARAMETER Destination
 规范化后的安装目录
 .OUTPUTS
 同级锁文件完整路径
#>
function Get-InstallLockPath {
    param([Parameter(Mandatory = $true)][string]$Destination)
    $parent = Split-Path -Parent $Destination
    $name = Split-Path -Leaf $Destination
    if ([string]::IsNullOrWhiteSpace($parent) -or [string]::IsNullOrWhiteSpace($name)) {
        Fail-Install "无法确定安装或卸载互斥锁路径：$Destination"
    }
    $normalizedName = $name.TrimEnd([char[]]@(' ', '.')).ToUpperInvariant()
    if ([string]::IsNullOrWhiteSpace($normalizedName)) {
        Fail-Install "安装目标名称无效：$Destination"
    }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hashBytes = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($normalizedName))
    }
    finally {
        $sha.Dispose()
    }
    $digest = ([BitConverter]::ToString($hashBytes).Replace('-', '').Substring(0, 32)).ToLowerInvariant()
    return (Join-Path $parent ('.lumaclip-' + $digest + '.lock'))
}

<#
 .SYNOPSIS
 在取得锁前创建缺失的安装目录父路径
 .PARAMETER Destination
 规范化后的安装目录
#>
function New-InstallParentDirectory {
    param([Parameter(Mandatory = $true)][string]$Destination)
    $parent = Split-Path -Parent $Destination
    if ([string]::IsNullOrWhiteSpace($parent)) {
        Fail-Install "无法确定安装目录的父目录：$Destination"
    }
    $pending = @()
    $current = $parent
    while (-not [string]::IsNullOrWhiteSpace($current) -and
        -not (Test-Path -LiteralPath $current)) {
        $pending += $current
        $next = Split-Path -Parent $current
        if ([string]::IsNullOrWhiteSpace($next) -or $next -eq $current) { break }
        $current = $next
    }
    if (-not [string]::IsNullOrWhiteSpace($current) -and
        (Test-Path -LiteralPath $current) -and
        -not (Test-Path -LiteralPath $current -PathType Container)) {
        Fail-Install "安装目录的父路径不是目录：$current"
    }
    $created = @()
    for ($index = $pending.Count - 1; $index -ge 0; $index--) {
        $path = $pending[$index]
        if (Test-Path -LiteralPath $path -PathType Container) { continue }
        try {
            New-Item -ItemType Directory -Path $path | Out-Null
            $created += $path
        }
        catch {
            if (-not (Test-Path -LiteralPath $path -PathType Container)) {
                for ($cleanupIndex = $created.Count - 1; $cleanupIndex -ge 0; $cleanupIndex--) {
                    $createdPath = $created[$cleanupIndex]
                    if ((Test-Path -LiteralPath $createdPath -PathType Container) -and
                        -not (Get-ChildItem -LiteralPath $createdPath -Force | Select-Object -First 1)) {
                        Remove-Item -LiteralPath $createdPath -Force -ErrorAction SilentlyContinue
                    }
                }
                Fail-Install "无法创建安装目录的父目录：$path"
            }
        }
    }
}

<#
 .SYNOPSIS
 打开生命周期独占锁并保持文件句柄
 .PARAMETER LockPath
 锁文件路径
 .OUTPUTS
 持有 FileShare.None 的 FileStream
#>
function Open-InstallLifecycleLock {
    param([Parameter(Mandatory = $true)][string]$LockPath)
    try {
        return [System.IO.FileStream]::new(
            $LockPath,
            [System.IO.FileMode]::OpenOrCreate,
            [System.IO.FileAccess]::ReadWrite,
            [System.IO.FileShare]::None
        )
    }
    catch {
        $exception = $_.Exception
        while ($null -ne $exception.InnerException) {
            $exception = $exception.InnerException
        }
        if ($exception -is [System.IO.DirectoryNotFoundException]) {
            Fail-Install "安装目录的父目录不存在：$LockPath"
        }
        if ($exception -is [System.UnauthorizedAccessException]) {
            Fail-Install "无法创建安装或卸载互斥锁：$LockPath"
        }
        if ($exception -isnot [System.IO.IOException]) {
            Fail-Install "无法初始化安装或卸载互斥锁：$LockPath（$($exception.Message)）"
        }
        $win32Error = $exception.HResult -band 0xFFFF
        if ($win32Error -eq 32 -or $win32Error -eq 33) {
            Fail-Install $lockBusyMessage
        }
        Fail-Install "无法初始化安装或卸载互斥锁：$LockPath（$($exception.Message)）"
    }
}

<#
 .SYNOPSIS
 校验 ZIP 成员路径并拒绝路径穿越
 .PARAMETER ArchivePath
 ZIP 归档路径
 .OUTPUTS
 无
#>
function Test-ZipMembers {
    param([Parameter(Mandatory = $true)][string]$ArchivePath)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        foreach ($entry in $zip.Entries) {
            $normalized = $entry.FullName.Replace('\', '/')
            if ([string]::IsNullOrEmpty($normalized) -or $normalized.EndsWith('/')) { continue }
            if ($normalized.StartsWith('/') -or $normalized.Contains(':') -or
                $normalized -match '(^|/)\.\.(/|$)') {
                Fail-Install "归档包含不安全路径：$($entry.FullName)"
            }
            $unixMode = (([uint32]$entry.ExternalAttributes -shr 16) -band 0xF000)
            if ($unixMode -eq 0xA000) {
                Fail-Install "归档包含符号链接：$($entry.FullName)"
            }
        }
    }
    finally {
        $zip.Dispose()
    }
}

<#
 .SYNOPSIS
 校验 ZIP 旁边的 SHA256 文件
 .PARAMETER ArchivePath
 ZIP 归档路径
 .OUTPUTS
 无
#>
function Test-ArchiveChecksum {
    param([Parameter(Mandatory = $true)][string]$ArchivePath)
    $checksumPath = "$ArchivePath.sha256"
    if (-not (Test-Path -LiteralPath $checksumPath -PathType Leaf)) {
        Fail-Install "归档缺少 SHA256 校验文件：$checksumPath"
    }
    $expected = ((Get-Content -LiteralPath $checksumPath | Select-Object -First 1).Trim() -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { Fail-Install "SHA256 校验文件格式无效：$checksumPath" }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $ArchivePath).Hash.ToLowerInvariant()
    if ($expected -ne $actual) { Fail-Install "SHA256 校验失败：$ArchivePath" }
}

<#
 .SYNOPSIS
 准备 ZIP 或目录安装源
 .PARAMETER InputPath
 归档路径或目录路径
 .OUTPUTS
 已解压或原始目录的绝对路径
#>
function Prepare-SourceDirectory {
    param([Parameter(Mandatory = $true)][string]$InputPath)
    $fullInput = [System.IO.Path]::GetFullPath($InputPath)
    if (Test-Path -LiteralPath $fullInput -PathType Leaf) {
        if (-not $fullInput.EndsWith('.zip', [System.StringComparison]::OrdinalIgnoreCase)) {
            Fail-Install "Windows 安装源必须是 .zip：$fullInput"
        }
        Test-ArchiveChecksum -ArchivePath $fullInput
        Test-ZipMembers -ArchivePath $fullInput
        $scriptStage = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-install-{0}" -f [Guid]::NewGuid())
        # 写入脚本作用域，确保 finally 块能清理 ZIP 解压目录
        $script:archiveStage = $scriptStage
        New-Item -ItemType Directory -Force -Path $scriptStage | Out-Null
        Expand-Archive -LiteralPath $fullInput -DestinationPath $scriptStage -Force
        return $scriptStage
    }
    if (Test-Path -LiteralPath $fullInput -PathType Container) {
        $reparsePoint = Get-ChildItem -LiteralPath $fullInput -Recurse -Force | Where-Object {
            $_.Attributes -band [System.IO.FileAttributes]::ReparsePoint
        } | Select-Object -First 1
        if ($reparsePoint) { Fail-Install "安装目录包含重解析点，已拒绝安装：$($reparsePoint.FullName)" }
        return $fullInput
    }
    Fail-Install "找不到安装源：$fullInput"
}

<#
 .SYNOPSIS
 校验安装源中的发布文件和版本入口
 .PARAMETER SourceDirectory
 已准备好的发布目录
 .OUTPUTS
 无
#>
function Test-SourceDirectory {
    param([Parameter(Mandatory = $true)][string]$SourceDirectory)
    foreach ($relativePath in $releaseFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $SourceDirectory $relativePath) -PathType Leaf)) {
            Fail-Install "安装源缺少文件：$relativePath"
        }
    }
    $binary = Join-Path $SourceDirectory 'bin/lumaclip-native.exe'
    $versionOutput = (& $binary --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $versionOutput -notmatch '^lumaclip-native\s+') {
        Fail-Install "入口版本输出不符合约定：$versionOutput"
    }
}

<#
 .SYNOPSIS
 校验托管清单的相对路径
 .PARAMETER RelativePath
 托管文件相对路径
 .OUTPUTS
 无
#>
function Test-ManifestPath {
    param([Parameter(Mandatory = $true)][string]$RelativePath)
    if ([string]::IsNullOrWhiteSpace($RelativePath) -or $RelativePath.StartsWith('/') -or
        $RelativePath.Contains('\') -or $RelativePath.Contains(':') -or
        $RelativePath -match '(^|/)\.\.(/|$)' -or $RelativePath.Contains(' ')) {
        Fail-Install "安装清单包含不安全路径：$RelativePath"
    }
}

<#
 .SYNOPSIS
 校验已有安装的托管标记
 .PARAMETER MarkerPath
 托管标记路径
 .OUTPUTS
 无
#>
function Test-ExistingMarker {
    param([Parameter(Mandatory = $true)][string]$MarkerPath)
    if (-not (Test-Path -LiteralPath $MarkerPath -PathType Leaf)) { Fail-Install "托管标记不是普通文件：$MarkerPath" }
    if (Test-ReparsePoint -PathValue $MarkerPath) { Fail-Install "托管标记不能是重解析点：$MarkerPath" }
    $lines = Get-Content -LiteralPath $MarkerPath
    if ($lines.Count -eq 0 -or $lines[0] -ne 'LumaClip portable install v1') { Fail-Install "无法识别托管标记：$MarkerPath" }
    foreach ($line in $lines) {
        if ($line -like 'file *') { Test-ManifestPath -RelativePath ($line -split '\s+', 2)[1] }
    }
}

<#
 .SYNOPSIS
 检查安装目录是否为空或由本安装器管理
 .PARAMETER Destination
 安装目标目录
 .OUTPUTS
 无
#>
function Test-Destination {
    param([Parameter(Mandatory = $true)][string]$Destination)
    $script:oldManagedFiles = @()
    if (-not (Test-Path -LiteralPath $Destination)) { return }
    if (Test-ReparsePoint -PathValue $Destination) { Fail-Install "安装目标不能是重解析点：$Destination" }
    if (-not (Test-Path -LiteralPath $Destination -PathType Container)) { Fail-Install "安装目标不是目录：$Destination" }
    $marker = Join-Path $Destination $managedMarkerName
    if (Test-Path -LiteralPath $marker) {
        Test-ExistingMarker -MarkerPath $marker
        foreach ($directory in @('bin', 'docs')) {
            $managedDirectory = Join-Path $Destination $directory
            if (Test-Path -LiteralPath $managedDirectory) {
                if (Test-ReparsePoint -PathValue $managedDirectory) {
                    Fail-Install "托管目录不能是重解析点：$managedDirectory"
                }
                if (-not (Test-Path -LiteralPath $managedDirectory -PathType Container)) {
                    Fail-Install "托管目录被普通文件占用：$managedDirectory"
                }
            }
        }
        $managedFiles = @()
        foreach ($line in Get-Content -LiteralPath $marker) {
            if ($line -like 'file *') {
                $managedFiles += ($line -split '\s+', 2)[1]
            }
        }
        $script:oldManagedFiles = @($managedFiles)
        foreach ($relativePath in $releaseFiles) {
            $target = Join-Path $Destination $relativePath
            if ((Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue) -and
                ($managedFiles -notcontains $relativePath)) {
                Fail-Install "安装目标已有未托管的同名文件：$relativePath"
            }
        }
        return
    }
    $existing = Get-ChildItem -LiteralPath $Destination -Force | Select-Object -First 1
    if ($existing) { Fail-Install "安装目标已有未托管文件，为避免覆盖请换目录：$Destination" }
}

<#
 .SYNOPSIS
 校验目标相对路径经过的现有父目录类型安全
 .PARAMETER Destination
 安装目标目录
 .PARAMETER RelativePath
 目标文件相对路径
#>
function Assert-SafeParentDirectory {
    param(
        [Parameter(Mandatory = $true)][string]$Destination,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )
    $parentRelative = [System.IO.Path]::GetDirectoryName($RelativePath)
    if ([string]::IsNullOrWhiteSpace($parentRelative) -or $parentRelative -eq '.') { return }
    $current = $Destination
    foreach ($component in ($parentRelative -split '[\\/]')) {
        if ([string]::IsNullOrWhiteSpace($component)) { continue }
        $current = Join-Path $current $component
        if (Test-ReparsePoint -PathValue $current) {
            Fail-Install "托管目录不能是重解析点：$current"
        }
        if (-not (Test-Path -LiteralPath $current)) { return }
        if (-not (Test-Path -LiteralPath $current -PathType Container)) {
            Fail-Install "托管目录被普通文件占用：$current"
        }
    }
}

<#
 .SYNOPSIS
 逐级创建目标父目录并记录本次新建目录
 .PARAMETER Destination
 安装目标目录
 .PARAMETER RelativePath
 目标文件相对路径
#>
function New-SafeParentDirectory {
    param(
        [Parameter(Mandatory = $true)][string]$Destination,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )
    $parentRelative = [System.IO.Path]::GetDirectoryName($RelativePath)
    if ([string]::IsNullOrWhiteSpace($parentRelative) -or $parentRelative -eq '.') { return }
    $current = $Destination
    foreach ($component in ($parentRelative -split '[\\/]')) {
        if ([string]::IsNullOrWhiteSpace($component)) { continue }
        $current = Join-Path $current $component
        if (Test-ReparsePoint -PathValue $current) {
            Fail-Install "托管目录不能是重解析点：$current"
        }
        if (Test-Path -LiteralPath $current) {
            if (-not (Test-Path -LiteralPath $current -PathType Container)) {
                Fail-Install "托管目录被普通文件占用：$current"
            }
        } else {
            New-Item -ItemType Directory -Path $current | Out-Null
            $script:createdDirectories += $current
        }
    }
}

<#
 .SYNOPSIS
 将 Windows 安装托管清单写入指定路径
 .PARAMETER MarkerPath
 清单目标路径
#>
function Write-InstallMarkerFile {
    param([Parameter(Mandatory = $true)][string]$MarkerPath)
    $markerLines = @(
        'LumaClip portable install v1'
        'platform windows'
        'policy preserve-user-data'
    )
    foreach ($relativePath in $releaseFiles) {
        $markerLines += "file $relativePath"
    }
    $markerLines | Set-Content -LiteralPath $MarkerPath -Encoding utf8
}

<#
 .SYNOPSIS
 在安装目录同级完整复制并逐文件校验新发布内容
 .PARAMETER SourceDirectory
 发布源目录
#>
function New-UpgradeStage {
    param([Parameter(Mandatory = $true)][string]$SourceDirectory)
    $stageParent = Split-Path -Parent $InstallDir
    $script:upgradeStage = Join-Path $stageParent ('.lumaclip-stage.' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $script:upgradeStage | Out-Null
    $copyHook = 0
    $copyHookText = [string]$env:LUMACLIP_TEST_INSTALL_FAIL_AFTER_COPY
    $hasCopyHook = (($copyHookText -match '^\d+$') -and
        [int]::TryParse($copyHookText, [ref]$copyHook))
    $copiedCount = 0
    foreach ($relativePath in $releaseFiles) {
        $sourceFile = Join-Path $SourceDirectory $relativePath
        $stagedFile = Join-Path $script:upgradeStage $relativePath
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $stagedFile) | Out-Null
        Copy-Item -LiteralPath $sourceFile -Destination $stagedFile -Force
        $sourceHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $sourceFile).Hash
        $stagedHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $stagedFile).Hash
        if ($sourceHash -ne $stagedHash) {
            Fail-Install "暂存发布文件校验失败：$relativePath"
        }
        $copiedCount++
        # 发布 smoke 用该注入点验证暂存失败时旧安装保持不变
        if ($hasCopyHook -and $copiedCount -ge $copyHook) {
            Fail-Install "测试注入：暂存复制在完成 $copiedCount 个文件后失败"
        }
    }
    foreach ($relativePath in $releaseFiles) {
        $sourceFile = Join-Path $SourceDirectory $relativePath
        $stagedFile = Join-Path $script:upgradeStage $relativePath
        if ((Test-ReparsePoint -PathValue $stagedFile) -or
            -not (Test-Path -LiteralPath $stagedFile -PathType Leaf)) {
            Fail-Install "暂存发布文件不是普通文件：$relativePath"
        }
        $sourceHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $sourceFile).Hash
        $stagedHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $stagedFile).Hash
        if ($sourceHash -ne $stagedHash) {
            Fail-Install "暂存发布文件最终校验失败：$relativePath"
        }
    }
    $stagedMarker = Join-Path $script:upgradeStage $managedMarkerName
    Write-InstallMarkerFile -MarkerPath $stagedMarker
    Test-ExistingMarker -MarkerPath $stagedMarker
}

<#
 .SYNOPSIS
 在切换前把旧安装中实际存在的托管文件移入同级备份目录
 .PARAMETER Destination
 安装目标目录
#>
function Move-PreviousFilesToBackup {
    param([Parameter(Mandatory = $true)][string]$Destination)
    $backupParent = Split-Path -Parent $Destination
    $script:backupStage = Join-Path $backupParent ('.lumaclip-backup.' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $script:backupStage | Out-Null
    $script:backedUpFiles = @()
    foreach ($relativePath in $script:oldManagedFiles) {
        Test-ManifestPath -RelativePath $relativePath
        Assert-SafeParentDirectory -Destination $Destination -RelativePath $relativePath
        $target = Join-Path $Destination $relativePath
        $item = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
        if (-not $item) { continue }
        if ($item.PSIsContainer) {
            Fail-Install "托管路径意外变成目录：$relativePath"
        }
        $backupFile = Join-Path $script:backupStage $relativePath
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $backupFile) | Out-Null
        Move-Item -LiteralPath $target -Destination $backupFile -Force
        $script:backedUpFiles += $relativePath
    }
}

<#
 .SYNOPSIS
 将完整暂存的新发布文件切换到安装目录
 .PARAMETER Destination
 安装目标目录
#>
function Install-StagedReleaseFiles {
    param([Parameter(Mandatory = $true)][string]$Destination)
    $script:replacementStarted = $true
    $script:installedFiles = @()
    $replaceHook = 0
    $replaceHookText = [string]$env:LUMACLIP_TEST_INSTALL_FAIL_AFTER_REPLACE
    $hasReplaceHook = (($replaceHookText -match '^\d+$') -and
        [int]::TryParse($replaceHookText, [ref]$replaceHook))
    $replacedCount = 0
    foreach ($relativePath in $releaseFiles) {
        New-SafeParentDirectory -Destination $Destination -RelativePath $relativePath
        $target = Join-Path $Destination $relativePath
        if (Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue) {
            Fail-Install "安装目标在切换前出现同名文件：$relativePath"
        }
        Move-Item -LiteralPath (Join-Path $script:upgradeStage $relativePath) -Destination $target -Force
        $script:installedFiles += $relativePath
        $replacedCount++
        # 发布 smoke 用该注入点验证切换中途失败后的完整回滚
        if ($hasReplaceHook -and $replacedCount -ge $replaceHook) {
            Fail-Install "测试注入：文件替换在完成 $replacedCount 个文件后失败"
        }
    }
}

<#
 .SYNOPSIS
 在升级失败时移除本次新文件并恢复旧托管文件
 .PARAMETER Destination
 安装目标目录
#>
function Restore-PreviousInstall {
    param([Parameter(Mandatory = $true)][string]$Destination)
    if ($script:replacementStarted -and $script:installedFiles.Count -gt 0) {
        foreach ($relativePath in $script:installedFiles) {
            Assert-SafeParentDirectory -Destination $Destination -RelativePath $relativePath
            $target = Join-Path $Destination $relativePath
            $item = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
            if ($item) {
                if ($item.PSIsContainer -and -not (Test-ReparsePoint -PathValue $target)) {
                    throw "回滚时发现托管路径变成目录：$relativePath"
                }
                Remove-Item -LiteralPath $target -Force
            }
        }
    }
    foreach ($relativePath in $script:backedUpFiles) {
        New-SafeParentDirectory -Destination $Destination -RelativePath $relativePath
        $target = Join-Path $Destination $relativePath
        $backupFile = Join-Path $script:backupStage $relativePath
        if (Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue) {
            throw "回滚目标已有意外文件，旧文件备份继续保留：$relativePath"
        }
        Move-Item -LiteralPath $backupFile -Destination $target -Force
    }
}

<#
 .SYNOPSIS
 回滚时按创建顺序的逆序移除本次新建的空目录
 .PARAMETER Destination
 安装目标目录
#>
function Remove-CreatedDirectories {
    param([Parameter(Mandatory = $true)][string]$Destination)
    for ($index = $script:createdDirectories.Count - 1; $index -ge 0; $index--) {
        $path = $script:createdDirectories[$index]
        if ((Test-Path -LiteralPath $path -PathType Container) -and
            -not (Get-ChildItem -LiteralPath $path -Force | Select-Object -First 1)) {
            Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
        }
    }
    if (-not $script:installDirExisted -and (Test-Path -LiteralPath $Destination -PathType Container) -and
        -not (Get-ChildItem -LiteralPath $Destination -Force | Select-Object -First 1)) {
        Remove-Item -LiteralPath $Destination -Force -ErrorAction SilentlyContinue
    }
}

<#
 .SYNOPSIS
 尽力删除临时目录而不掩盖原始安装错误
 .PARAMETER PathValue
 待清理目录
#>
function Remove-TemporaryDirectory {
    param([string]$PathValue)
    if ($PathValue -and (Test-Path -LiteralPath $PathValue)) {
        Remove-Item -LiteralPath $PathValue -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ([string]::IsNullOrWhiteSpace($Source)) { $Source = $PSScriptRoot }
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LUMACLIP_INSTALL_DIR)) {
        $InstallDir = $env:LUMACLIP_INSTALL_DIR
    } elseif (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $InstallDir = Join-Path $env:LOCALAPPDATA 'LumaClip/app'
    } else {
        $InstallDir = Join-Path $HOME '.lumaclip/app'
    }
}
$InstallDir = Resolve-InstallDirectory -PathValue $InstallDir
$lockPath = Get-InstallLockPath -Destination $InstallDir
try {
    New-InstallParentDirectory -Destination $InstallDir
    $script:lockStream = Open-InstallLifecycleLock -LockPath $lockPath
    # 发布 smoke 用该注入点确认并发安装与卸载会快速失败
    $lockReadyFile = [string]$env:LUMACLIP_TEST_INSTALL_LOCK_READY_FILE
    if (-not [string]::IsNullOrWhiteSpace($lockReadyFile)) {
        Set-Content -LiteralPath $lockReadyFile -Value $PID -Encoding ascii
    }
    $lockHoldSeconds = 0
    $lockHoldText = [string]$env:LUMACLIP_TEST_INSTALL_LOCK_HOLD_SECONDS
    if ($lockHoldText -match '^\d+$' -and
        [int]::TryParse($lockHoldText, [ref]$lockHoldSeconds) -and
        $lockHoldSeconds -gt 0) {
        Start-Sleep -Seconds $lockHoldSeconds
    }
    $sourceDirectory = Prepare-SourceDirectory -InputPath $Source
    Test-SourceDirectory -SourceDirectory $sourceDirectory
    if ([System.IO.Path]::GetFullPath($sourceDirectory).TrimEnd('\') -eq $InstallDir.TrimEnd('\')) {
        Fail-Install '安装源不能与安装目标相同；更新时请提供新的发布归档'
    }
    Test-Destination -Destination $InstallDir
    New-UpgradeStage -SourceDirectory $sourceDirectory
    $script:installDirExisted = Test-Path -LiteralPath $InstallDir -PathType Container
    if (-not $script:installDirExisted) {
        New-Item -ItemType Directory -Path $InstallDir | Out-Null
    }
    $script:rollbackActive = $true
    Move-PreviousFilesToBackup -Destination $InstallDir
    Install-StagedReleaseFiles -Destination $InstallDir
    Move-Item -LiteralPath (Join-Path $script:upgradeStage $managedMarkerName) `
        -Destination (Join-Path $InstallDir $managedMarkerName) -Force
    $script:rollbackActive = $false
    Write-Output "LumaClip 已安装到：$InstallDir"
    Write-Output "启动命令：& '$InstallDir/start.ps1'"
}
finally {
    $rollbackSucceeded = $true
    if ($script:rollbackActive) {
        try {
            Restore-PreviousInstall -Destination $InstallDir
        }
        catch {
            $rollbackSucceeded = $false
            Write-Warning "LumaClip 升级回滚未完成：$($_.Exception.Message)"
        }
    }
    if ($rollbackSucceeded) {
        Remove-CreatedDirectories -Destination $InstallDir
        Remove-TemporaryDirectory -PathValue $script:backupStage
    } elseif ($script:backupStage) {
        Write-Warning "旧文件备份保留在：$script:backupStage"
    }
    Remove-TemporaryDirectory -PathValue $script:upgradeStage
    Remove-TemporaryDirectory -PathValue $script:archiveStage
    if ($null -ne $script:lockStream) {
        $script:lockStream.Dispose()
        $script:lockStream = $null
    }
}
