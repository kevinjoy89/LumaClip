[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Archive,
    [ValidateRange(1000, 300000)]
    [int]$TimeoutMilliseconds = 30000
)

$ErrorActionPreference = 'Stop'
$scriptDirectory = $PSScriptRoot
$stageDirectory = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-installed-smoke-{0}" -f [Guid]::NewGuid())
$restoreRequired = $false
$restoreFile = Join-Path $stageDirectory 'original-clipboard.txt'
$smokeProcess = $null

<#
.SYNOPSIS
 在退出前终止 smoke 子进程、恢复剪切板并删除隔离目录
#>
function Complete-InstalledClipboardSmoke {
    param([int]$Result)
    if ($null -ne $script:smokeProcess -and -not $script:smokeProcess.HasExited) {
        try { $script:smokeProcess.Kill() } catch { }
        try { $script:smokeProcess.WaitForExit(2000) } catch { }
    }
    if ($script:restoreRequired) {
        try {
            $value = Get-Content -LiteralPath $script:restoreFile -Raw
            Set-Clipboard -Value $value
        }
        catch {
            $Result = 1
            Write-Error "无法恢复 Windows 剪切板：$($_.Exception.Message)"
        }
    }
    if (Test-Path -LiteralPath $script:stageDirectory) {
        Remove-Item -LiteralPath $script:stageDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
    exit $Result
}

try {
    if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) {
        throw "找不到发布归档：$Archive"
    }
    New-Item -ItemType Directory -Force -Path $stageDirectory | Out-Null
    $runtimeRoot = Join-Path $stageDirectory 'runtime'
    $installDirectory = Join-Path $runtimeRoot 'install'
    $homeDirectory = Join-Path $runtimeRoot 'home'
    $dataDirectory = Join-Path $runtimeRoot 'data'
    New-Item -ItemType Directory -Force -Path $homeDirectory, $dataDirectory | Out-Null

    try {
        $clipboardText = Get-Clipboard -Raw -ErrorAction Stop
        if ($null -eq $clipboardText) { throw 'Windows 剪切板没有可保存的文本内容' }
        Set-Content -LiteralPath $restoreFile -Value $clipboardText -NoNewline
        $restoreRequired = $true
    }
    catch {
        throw "无法保存 Windows 剪切板，拒绝继续执行真实 smoke：$($_.Exception.Message)"
    }

    & (Join-Path $scriptDirectory 'verify.ps1') -Archive $Archive
    & (Join-Path $scriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDirectory
    $binary = Join-Path $installDirectory 'bin/lumaclip-native.exe'
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        throw "安装后缺少 lumaclip-native.exe：$binary"
    }

    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $binary
    $startInfo.Arguments = '--installed-clipboard-smoke'
    $startInfo.WorkingDirectory = $installDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.Environment['HOME'] = $homeDirectory
    $startInfo.Environment['LOCALAPPDATA'] = $dataDirectory
    $startInfo.Environment['LUMACLIP_HISTORY'] = Join-Path $dataDirectory 'LumaClip/history'
    $startInfo.Environment['LUMACLIP_INSTALL_DIR'] = $installDirectory
    $startInfo.Environment['LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS'] = $TimeoutMilliseconds.ToString()
    $smokeProcess = [System.Diagnostics.Process]::new()
    $smokeProcess.StartInfo = $startInfo
    if (-not $smokeProcess.Start()) { throw '无法启动已安装 lumaclip-native.exe' }
    if (-not $smokeProcess.WaitForExit($TimeoutMilliseconds + 5000)) {
        throw "已安装剪切板 smoke 超时（${TimeoutMilliseconds}ms）"
    }
    $output = $smokeProcess.StandardOutput.ReadToEnd()
    $errorOutput = $smokeProcess.StandardError.ReadToEnd()
    if ($smokeProcess.ExitCode -ne 0) {
        throw "已安装剪切板 smoke 失败：$errorOutput"
    }
    foreach ($marker in @(
        'installed_clipboard_smoke=write_ok',
        'installed_clipboard_smoke=read_ok',
        'installed_clipboard_smoke=completed'
    )) {
        if ($output -notmatch [regex]::Escape($marker)) { throw "缺少 smoke 成功标记：$marker" }
    }

    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDirectory
    if (Test-Path -LiteralPath $binary) { throw '卸载后仍保留 lumaclip-native.exe' }
    Write-Output "已安装剪切板 smoke 通过：$Archive"
    Complete-InstalledClipboardSmoke 0
}
catch {
    Write-Error $_.Exception.Message
    Complete-InstalledClipboardSmoke 1
}
