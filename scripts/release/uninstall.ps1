[CmdletBinding()]
param(
    [string]$InstallDir,
    [switch]$PurgeData
)

$ErrorActionPreference = 'Stop'
$lockStream = $null
$lockBusyMessage = '另一个安装或卸载正在进行，请稍后重试'

<#
.SYNOPSIS
 输出 Windows 卸载脚本用法
#>
function Show-Usage {
    Write-Output '用法：uninstall.ps1 [-InstallDir 目录] [-PurgeData]'
    Write-Output '默认只移除托管应用文件并保留历史与设置数据'
    Write-Output '-PurgeData 只删除默认数据目录中清单内的已知历史、settings 与原子写崩溃临时文件'
}

<#
.SYNOPSIS
 以错误信息终止卸载
.PARAMETER Message
 错误信息
#>
function Fail-Uninstall {
    param([Parameter(Mandatory = $true)][string]$Message)
    throw "LumaClip 卸载失败：$Message"
}

<#
.SYNOPSIS
 返回用户目录下的默认安装目录
.OUTPUTS
 默认安装目录
#>
function Get-DefaultInstallDirectory {
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        return (Join-Path $env:LOCALAPPDATA 'LumaClip/app')
    }
    return (Join-Path $HOME '.lumaclip/app')
}

<#
.SYNOPSIS
 返回默认数据目录
.OUTPUTS
 默认数据目录
#>
function Get-DefaultDataDirectory {
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        return (Join-Path $env:LOCALAPPDATA 'LumaClip')
    }
    return (Join-Path $HOME '.lumaclip/data')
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
        Fail-Uninstall "无法确定安装或卸载互斥锁路径：$Destination"
    }
    $normalizedName = $name.TrimEnd([char[]]@(' ', '.')).ToUpperInvariant()
    if ([string]::IsNullOrWhiteSpace($normalizedName)) {
        Fail-Uninstall "卸载目标名称无效：$Destination"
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
            Fail-Uninstall "安装目录的父目录不存在：$LockPath"
        }
        if ($exception -is [System.UnauthorizedAccessException]) {
            Fail-Uninstall "无法创建安装或卸载互斥锁：$LockPath"
        }
        if ($exception -isnot [System.IO.IOException]) {
            Fail-Uninstall "无法初始化安装或卸载互斥锁：$LockPath（$($exception.Message)）"
        }
        $win32Error = $exception.HResult -band 0xFFFF
        if ($win32Error -eq 32 -or $win32Error -eq 33) {
            Fail-Uninstall $lockBusyMessage
        }
        Fail-Uninstall "无法初始化安装或卸载互斥锁：$LockPath（$($exception.Message)）"
    }
}

<#
.SYNOPSIS
 校验托管清单中的相对路径
.PARAMETER RelativePath
 托管文件相对路径
#>
function Test-ManifestPath {
    param([Parameter(Mandatory = $true)][string]$RelativePath)
    if ([string]::IsNullOrWhiteSpace($RelativePath) -or $RelativePath.StartsWith('/') -or
        $RelativePath -match '(^|/)\.\.(/|$)' -or $RelativePath.Contains(' ') -or
        $RelativePath.Contains('\') -or $RelativePath.Contains(':')) {
        Fail-Uninstall "安装清单包含不安全路径：$RelativePath"
    }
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
 删除默认数据目录中清单内的已知历史与设置文件
.PARAMETER DataDirectory
 默认数据目录
#>
function Remove-DefaultData {
    param([Parameter(Mandatory = $true)][string]$DataDirectory)
    if (Test-ReparsePoint -PathValue $DataDirectory) {
        Fail-Uninstall "拒绝通过重解析点清理数据：$DataDirectory"
    }
    if (-not (Test-Path -LiteralPath $DataDirectory)) { return }
    if (-not (Test-Path -LiteralPath $DataDirectory -PathType Container)) {
        Fail-Uninstall "数据目录不是普通目录：$DataDirectory"
    }
    $knownNames = @(
        'history',
        'history.sqlite',
        'history.sqlite-journal',
        'history.sqlite-wal',
        'history.sqlite-shm',
        'history.representations',
        'history.ignored-sources',
        'history.recovery',
        'history.recovery.sqlite',
        'history.recovery.sqlite-journal',
        'history.recovery.sqlite-wal',
        'history.recovery.sqlite-shm',
        'history.recovery.representations',
        'history.recovery.ignored-sources',
        'settings'
    )
    $atomicTemporaryNames = @(Get-ChildItem -LiteralPath $DataDirectory -Force |
        Where-Object {
            $_.Name -cmatch '\A(?:history|history\.recovery|settings)\.tmp\.[0-9]+\.[0-9]+\.[0-9]+\z'
        } |
        ForEach-Object { $_.Name })
    # 先校验全部已知路径，避免遇到重解析点或目录时留下部分清理结果
    foreach ($name in @($knownNames) + @($atomicTemporaryNames)) {
        $target = Join-Path $DataDirectory $name
        $item = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
        if ($item) {
            if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                Fail-Uninstall "拒绝删除重解析点：$target"
            }
            if ($item -isnot [System.IO.FileInfo]) {
                Fail-Uninstall "已知数据或原子写临时路径不是普通文件：$target"
            }
        }
    }
    foreach ($name in @($knownNames) + @($atomicTemporaryNames)) {
        $target = Join-Path $DataDirectory $name
        if (Test-Path -LiteralPath $target -PathType Leaf) {
            Remove-Item -LiteralPath $target -Force
        }
    }
    if (-not (Get-ChildItem -LiteralPath $DataDirectory -Force | Select-Object -First 1)) {
        Remove-Item -LiteralPath $DataDirectory -Force
    }
}

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LUMACLIP_INSTALL_DIR)) {
        $InstallDir = $env:LUMACLIP_INSTALL_DIR
    } else {
        $InstallDir = Get-DefaultInstallDirectory
    }
}
$InstallDir = [System.IO.Path]::GetFullPath($InstallDir)
$rootPath = [System.IO.Path]::GetPathRoot($InstallDir)
if ($InstallDir.TrimEnd('\') -eq $rootPath.TrimEnd('\')) { Fail-Uninstall "拒绝把根目录作为卸载目标：$InstallDir" }
$InstallDir = $InstallDir.TrimEnd('\')
if ([System.IO.Path]::GetFullPath($HOME).TrimEnd('\') -eq $InstallDir) {
    Fail-Uninstall "拒绝把用户主目录作为卸载目标：$InstallDir"
}
$installParent = Split-Path -Parent $InstallDir
if (-not (Test-Path -LiteralPath $installParent -PathType Container)) {
    Write-Output "LumaClip 安装目录不存在，视为已卸载：$InstallDir"
    if ($PurgeData) {
        Remove-DefaultData -DataDirectory (Get-DefaultDataDirectory)
        Write-Output '已删除默认数据中的已知历史与设置文件'
    }
    exit 0
}
$lockPath = Get-InstallLockPath -Destination $InstallDir
try {
    $script:lockStream = Open-InstallLifecycleLock -LockPath $lockPath
    if (-not (Test-Path -LiteralPath $InstallDir)) {
        Write-Output "LumaClip 安装目录不存在，视为已卸载：$InstallDir"
        if ($PurgeData) {
            Remove-DefaultData -DataDirectory (Get-DefaultDataDirectory)
            Write-Output '已删除默认数据中的已知历史与设置文件'
        }
    } else {
        if (-not (Test-Path -LiteralPath $InstallDir -PathType Container)) {
            Fail-Uninstall "安装目标不是目录：$InstallDir"
        }
        if (Test-ReparsePoint -PathValue $InstallDir) { Fail-Uninstall "安装目标不能是符号链接：$InstallDir" }

        $marker = Join-Path $InstallDir '.lumaclip-managed'
        if (Test-Path -LiteralPath $marker) {
            if ((Test-ReparsePoint -PathValue $marker) -or -not (Test-Path -LiteralPath $marker -PathType Leaf)) {
                Fail-Uninstall "安装目录托管标记不是普通文件：$marker"
            }
            $lines = @(Get-Content -LiteralPath $marker)
            if ($lines.Count -eq 0 -or $lines[0] -ne 'LumaClip portable install v1') {
                Fail-Uninstall "安装目录托管标记无效：$marker"
            }
            foreach ($line in $lines) {
                if ($line -notlike 'file *') { continue }
                $relativePath = ($line -split '\s+', 2)[1]
                Test-ManifestPath -RelativePath $relativePath
                $target = Join-Path $InstallDir $relativePath
                if (Test-Path -LiteralPath $target -PathType Container) {
                    Fail-Uninstall "托管路径意外变成目录：$relativePath"
                }
                if ((Test-Path -LiteralPath $target) -and (Test-ReparsePoint -PathValue $target)) {
                    Fail-Uninstall "拒绝删除托管路径中的重解析点：$relativePath"
                }
                Remove-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
            }
            Remove-Item -LiteralPath $marker -Force
        } else {
            $knownFiles = @(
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
            foreach ($relativePath in $knownFiles) {
                if (Test-Path -LiteralPath (Join-Path $InstallDir $relativePath)) {
                    Fail-Uninstall "安装目录缺少托管标记但仍有托管文件，为避免误删已停止：$InstallDir"
                }
            }
        }

        foreach ($directory in @('bin', 'docs')) {
            $path = Join-Path $InstallDir $directory
            if ((Test-Path -LiteralPath $path -PathType Container) -and
                -not (Get-ChildItem -LiteralPath $path -Force | Select-Object -First 1)) {
                Remove-Item -LiteralPath $path -Force
            }
        }
        if (-not (Get-ChildItem -LiteralPath $InstallDir -Force | Select-Object -First 1)) {
            Remove-Item -LiteralPath $InstallDir -Force
        }

        if ($PurgeData) {
            Remove-DefaultData -DataDirectory (Get-DefaultDataDirectory)
            Write-Output '已删除默认数据中的已知历史与设置文件'
        } else {
            Write-Output '已保留默认历史与设置数据；如需删除请显式使用 -PurgeData'
        }
        Write-Output "LumaClip 已卸载：$InstallDir"
    }
}
finally {
    if ($null -ne $script:lockStream) {
        $script:lockStream.Dispose()
        $script:lockStream = $null
    }
}
