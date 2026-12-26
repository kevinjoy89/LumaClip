[CmdletBinding()]
param(
    [string]$InstallDir,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ApplicationArgument
)

$ErrorActionPreference = 'Stop'

<#
 .SYNOPSIS
 启动已安装的 LumaClip Windows 入口
 .PARAMETER InstallDir
 安装目录，优先使用 LUMACLIP_INSTALL_DIR
 .PARAMETER ApplicationArgument
 传给 LumaClip 入口的参数
 .OUTPUTS
 入口的标准输出
#>
function Fail-Start {
    param([Parameter(Mandatory = $true)][string]$Message)
    throw "LumaClip 启动失败：$Message"
}

<#
.SYNOPSIS
判断路径是否为重解析点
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

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:LUMACLIP_INSTALL_DIR)) {
        $InstallDir = $env:LUMACLIP_INSTALL_DIR
    } else {
        $InstallDir = Get-DefaultInstallDirectory
    }
}
$InstallDir = [System.IO.Path]::GetFullPath($InstallDir)
$marker = Join-Path $InstallDir '.lumaclip-managed'
$binary = Join-Path $InstallDir 'bin/lumaclip-native.exe'
if (-not (Test-Path -LiteralPath $InstallDir -PathType Container) -or
    (Test-ReparsePoint -PathValue $InstallDir)) { Fail-Start "找不到普通安装目录：$InstallDir" }
if (-not (Test-Path -LiteralPath $marker -PathType Leaf) -or
    (Test-ReparsePoint -PathValue $marker)) { Fail-Start "安装目录缺少托管标记：$InstallDir" }
if ((Get-Content -LiteralPath $marker | Select-Object -First 1) -ne 'LumaClip portable install v1') {
    Fail-Start "安装目录托管标记无效：$marker"
}
if (-not (Test-Path -LiteralPath $binary -PathType Leaf) -or
    (Test-ReparsePoint -PathValue $binary)) { Fail-Start "找不到普通可执行入口：$binary" }

& $binary @ApplicationArgument
exit $LASTEXITCODE
