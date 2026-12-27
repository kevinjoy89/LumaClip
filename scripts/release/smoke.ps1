param(
    [Parameter(Mandatory = $true)]
    [string]$Archive
)

$ErrorActionPreference = 'Stop'
$scriptDirectory = $PSScriptRoot
$testRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("lumaclip-smoke-{0}" -f [Guid]::NewGuid())
$originalLocalAppData = $env:LOCALAPPDATA

<#
.SYNOPSIS
 断言生命周期条件成立
.PARAMETER Condition
 条件结果
.PARAMETER Message
 失败说明
#>
function Assert-Smoke {
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )
    if (-not $Condition) { throw "发布生命周期 smoke 失败：$Message" }
}

<#
.SYNOPSIS
 枚举系统临时目录中由安装器创建的临时解压目录
.PARAMETER TempRoot
 系统临时目录
.OUTPUTS
 匹配的临时解压目录完整路径数组
#>
function Get-InstallStagingDirectories {
    param([Parameter(Mandatory = $true)][string]$TempRoot)
    if (-not (Test-Path -LiteralPath $TempRoot -PathType Container)) { return @() }
    return @([System.IO.Directory]::GetDirectories($TempRoot, 'lumaclip-install-*'))
}

<#
.SYNOPSIS
 断言安装后没有新增的临时解压目录残留
.PARAMETER TempRoot
 系统临时目录
.PARAMETER Baseline
 运行安装前已存在的临时解压目录
.PARAMETER Phase
 生命周期阶段名称
.OUTPUTS
 无
#>
function Assert-NoInstallStagingResidue {
    param(
        [Parameter(Mandatory = $true)][string]$TempRoot,
        [Parameter(Mandatory = $true)][string]$Phase,
        [string[]]$Baseline = @()
    )
    $baselinePaths = @()
    foreach ($entry in $Baseline) {
        if (-not [string]::IsNullOrWhiteSpace($entry)) {
            $baselinePaths += [System.IO.Path]::GetFullPath($entry)
        }
    }
    $residue = @()
    foreach ($entry in @(Get-InstallStagingDirectories -TempRoot $TempRoot)) {
        $normalized = [System.IO.Path]::GetFullPath($entry)
        if ($baselinePaths -notcontains $normalized) {
            $residue += $normalized
        }
    }
    Assert-Smoke ($residue.Count -eq 0) ("{0}后残留临时解压目录：{1}" -f $Phase, ($residue -join ', '))
}

<#
.SYNOPSIS
 断言升级未在安装目录或同级目录遗留 staging 与备份目录
.PARAMETER Root
 测试根目录
.PARAMETER InstallDir
 安装目录
#>
function Assert-NoUpgradeStagingResidue {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$InstallDir
    )
    $siblingResidue = @()
    if (Test-Path -LiteralPath $Root -PathType Container) {
        $siblingResidue = @(Get-ChildItem -LiteralPath $Root -Force -Directory |
            Where-Object { $_.Name -like '.lumaclip-stage.*' -or $_.Name -like '.lumaclip-backup.*' })
    }
    Assert-Smoke ($siblingResidue.Count -eq 0) "升级后残留同级临时目录：$($siblingResidue.FullName -join ', ')"
    $installResidue = @()
    if (Test-Path -LiteralPath $InstallDir -PathType Container) {
        $installResidue = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -Force |
            Where-Object {
                $_.Name -like '.lumaclip-stage.*' -or $_.Name -like '.lumaclip-backup.*' -or
                $_.Name -like '.lumaclip-managed.tmp*'
            })
    }
    Assert-Smoke ($installResidue.Count -eq 0) "升级后安装目录残留临时文件：$($installResidue.FullName -join ', ')"
}

<#
.SYNOPSIS
 使用指定测试环境变量执行一次预期失败的安装
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Source
 升级归档
.PARAMETER InstallDir
 安装目录
.PARAMETER EnvironmentName
 故障注入环境变量名
.PARAMETER EnvironmentValue
 故障注入环境变量值
.OUTPUTS
 捕获到的安装错误
#>
function Invoke-ExpectedInstallFailure {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$EnvironmentName,
        [Parameter(Mandatory = $true)][string]$EnvironmentValue
    )
    $previousValue = [Environment]::GetEnvironmentVariable($EnvironmentName, 'Process')
    $caughtError = $null
    try {
        [Environment]::SetEnvironmentVariable($EnvironmentName, $EnvironmentValue, 'Process')
        try {
            & (Join-Path $ScriptDirectory 'install.ps1') -Source $Source -InstallDir $InstallDir
        }
        catch {
            $caughtError = $_
        }
    }
    finally {
        [Environment]::SetEnvironmentVariable($EnvironmentName, $previousValue, 'Process')
    }
    if (-not $caughtError) { throw '注入安装故障后升级仍然成功' }
    return $caughtError
}

<#
.SYNOPSIS
 等待并发测试同步文件出现
.PARAMETER Path
 待等待的文件路径
.PARAMETER TimeoutSeconds
 最长等待秒数
.OUTPUTS
 文件出现时返回真
#>
function Wait-SmokeFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [int]$TimeoutSeconds = 10
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        if ([DateTime]::UtcNow -ge $deadline) { return $false }
        Start-Sleep -Milliseconds 100
    }
    return $true
}

<#
.SYNOPSIS
 基于基础归档创建带版本标识的并发升级归档
.PARAMETER Archive
 基础发布归档
.PARAMETER SourceDir
 解压并改写后的源目录
.PARAMETER UpgradeArchive
 目标升级归档
.PARAMETER Version
 版本标识
#>
function New-ConcurrentUpgradeArchive {
    param(
        [Parameter(Mandatory = $true)][string]$Archive,
        [Parameter(Mandatory = $true)][string]$SourceDir,
        [Parameter(Mandatory = $true)][string]$UpgradeArchive,
        [Parameter(Mandatory = $true)][string]$Version
    )
    New-Item -ItemType Directory -Force -Path $SourceDir | Out-Null
    Expand-Archive -LiteralPath $Archive -DestinationPath $SourceDir -Force
    Set-Content -LiteralPath (Join-Path $SourceDir 'README.md') -Value "concurrent release version $Version"
    Set-Content -LiteralPath (Join-Path $SourceDir 'docs/performance-benchmark.md') `
        -Value "performance benchmark for concurrent release $Version"
    Compress-Archive -Path (Join-Path $SourceDir '*') -DestinationPath $UpgradeArchive -Force
    $upgradeName = Split-Path -Leaf $UpgradeArchive
    (Get-FileHash -Algorithm SHA256 -LiteralPath $UpgradeArchive).Hash.ToLowerInvariant() +
        "  $upgradeName" | Set-Content -Encoding ascii "$UpgradeArchive.sha256"
}

<#
.SYNOPSIS
 在独立 PowerShell 进程中启动一次带锁保持注入的安装
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Source
 安装归档
.PARAMETER InstallDir
 安装目录
.PARAMETER ReadyFile
 取得锁后写入的同步文件
.PARAMETER HoldSeconds
 取得锁后保持的秒数
.OUTPUTS
 后台安装 Job
#>
function Start-SmokeInstallJob {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$ReadyFile,
        [Parameter(Mandatory = $true)][int]$HoldSeconds
    )
    return Start-Job -ScriptBlock {
        param($ScriptDirectory, $Source, $InstallDir, $ReadyFile, $HoldSeconds)
        $env:LUMACLIP_TEST_INSTALL_LOCK_READY_FILE = $ReadyFile
        $env:LUMACLIP_TEST_INSTALL_LOCK_HOLD_SECONDS = [string]$HoldSeconds
        & (Join-Path $ScriptDirectory 'install.ps1') -Source $Source -InstallDir $InstallDir
    } -ArgumentList $ScriptDirectory, $Source, $InstallDir, $ReadyFile, $HoldSeconds
}

<#
.SYNOPSIS
 验证全新嵌套父目录可在取得锁前创建，且失败回滚清理暂存与安装目录
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Archive
 基础发布归档
.PARAMETER TestRoot
 测试根目录
#>
function Assert-FreshNestedInstallAndRollback {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Archive,
        [Parameter(Mandatory = $true)][string]$TestRoot
    )
    $root = Join-Path $TestRoot 'fresh-nested'
    $installDir = Join-Path $root 'new-parent\deeper\app'
    $failedRoot = Join-Path $root 'failed-parent'
    $failedInstallDir = Join-Path $failedRoot 'deeper\app'
    $marker = Join-Path $installDir '.lumaclip-managed'
    $sentinel = Join-Path $installDir 'keep-user-file'
    New-Item -ItemType Directory -Force -Path $root | Out-Null

    & (Join-Path $ScriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath (Join-Path $installDir 'bin/lumaclip-native.exe') -PathType Leaf) `
        '新建嵌套父目录后缺少可执行入口'
    Assert-Smoke (Test-Path -LiteralPath $marker -PathType Leaf) '新建嵌套父目录后缺少托管标记'
    Assert-NoUpgradeStagingResidue -Root (Split-Path -Parent $installDir) -InstallDir $installDir
    Set-Content -LiteralPath $sentinel -Value 'user file must survive fresh nested install'
    & (Join-Path $ScriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '新建嵌套父目录重装破坏了用户文件'
    Assert-NoUpgradeStagingResidue -Root (Split-Path -Parent $installDir) -InstallDir $installDir

    $null = Invoke-ExpectedInstallFailure -ScriptDirectory $ScriptDirectory -Source $Archive `
        -InstallDir $failedInstallDir -EnvironmentName 'LUMACLIP_TEST_INSTALL_FAIL_AFTER_REPLACE' `
        -EnvironmentValue '2'
    Assert-Smoke (-not (Test-Path -LiteralPath $failedInstallDir)) `
        '新建嵌套目录的替换失败回滚后仍残留安装目录'
    Assert-Smoke (Test-Path -LiteralPath (Split-Path -Parent $failedInstallDir) -PathType Container) `
        '新建嵌套目录的稳定锁父目录缺失'
    Assert-NoUpgradeStagingResidue -Root (Split-Path -Parent $failedInstallDir) -InstallDir $failedInstallDir
}

<#
.SYNOPSIS
 验证较长安装目录名仍使用有界锁文件名且可安装卸载
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Archive
 基础发布归档
.PARAMETER TestRoot
 测试根目录
#>
function Assert-LongInstallDirectoryName {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Archive,
        [Parameter(Mandatory = $true)][string]$TestRoot
    )
    $root = Join-Path $TestRoot 'long-install-name'
    $longName = ('l' * 140) -join ''
    $installDir = Join-Path $root $longName
    $marker = Join-Path $installDir '.lumaclip-managed'
    $sentinel = Join-Path $installDir 'keep-user-file'
    New-Item -ItemType Directory -Force -Path $root | Out-Null
    & (Join-Path $ScriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $marker -PathType Leaf) '较长安装目录名安装后缺少托管标记'
    $lockFiles = @(Get-ChildItem -LiteralPath $root -Force -File |
        Where-Object { $_.Name -like '.lumaclip-*.lock' })
    Assert-Smoke ($lockFiles.Count -eq 1) '较长安装目录名未生成唯一稳定锁文件'
    Assert-Smoke ($lockFiles[0].Name.Length -le 60) '稳定锁文件名未使用有界摘要'
    Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir
    Set-Content -LiteralPath $sentinel -Value 'user file must survive long install directory uninstall'
    & (Join-Path $ScriptDirectory 'uninstall.ps1') -InstallDir $installDir
    Assert-Smoke (-not (Test-Path -LiteralPath $marker)) '较长安装目录名卸载后仍保留托管标记'
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '较长安装目录名卸载删除了用户文件'
}

<#
.SYNOPSIS
 验证并发安装与卸载通过稳定路径独占锁互斥且不破坏已提交版本
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Archive
 基础发布归档
.PARAMETER TestRoot
 测试根目录
#>
function Assert-ConcurrentInstallLock {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Archive,
        [Parameter(Mandatory = $true)][string]$TestRoot
    )
    $root = Join-Path $TestRoot 'concurrent-install'
    $installDir = Join-Path $root 'install'
    $aliasParent = Join-Path $root 'alias-parent'
    $aliasInstallDir = Join-Path $aliasParent 'install'
    $sourceA = Join-Path $root 'source-a'
    $sourceB = Join-Path $root 'source-b'
    $archiveA = Join-Path $root 'lumaclip-concurrent-a.zip'
    $archiveB = Join-Path $root 'lumaclip-concurrent-b.zip'
    $readyA = Join-Path $root 'ready-a'
    $readyB = Join-Path $root 'ready-b'
    $readyUninstall = Join-Path $root 'ready-uninstall'
    $marker = Join-Path $installDir '.lumaclip-managed'
    $sentinel = Join-Path $installDir 'keep-user-file'
    $lockBusyMessage = '另一个安装或卸载正在进行，请稍后重试'
    New-Item -ItemType Directory -Force -Path $root | Out-Null
    New-ConcurrentUpgradeArchive -Archive $Archive -SourceDir $sourceA -UpgradeArchive $archiveA -Version '0.2.0'
    New-ConcurrentUpgradeArchive -Archive $Archive -SourceDir $sourceB -UpgradeArchive $archiveB -Version '0.3.0'
    New-Item -ItemType Junction -Path $aliasParent -Target $root | Out-Null

    & (Join-Path $ScriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Set-Content -LiteralPath $sentinel -Value 'user file must survive concurrent install and uninstall'
    $lockFiles = @(Get-ChildItem -LiteralPath $root -Force -File |
        Where-Object { $_.Name -like '.lumaclip-*.lock' })
    Assert-Smoke ($lockFiles.Count -eq 1) '并发安装未生成唯一稳定锁文件'
    Set-Content -LiteralPath $lockFiles[0].FullName -Value $PID

    $jobs = @()
    try {
        $firstJob = Start-SmokeInstallJob -ScriptDirectory $ScriptDirectory -Source $archiveA `
            -InstallDir $installDir -ReadyFile $readyA -HoldSeconds 5
        $jobs += $firstJob
        Assert-Smoke (Wait-SmokeFile -Path $readyA -TimeoutSeconds 10) '并发安装测试的持锁进程未取得锁'

        $secondJob = Start-SmokeInstallJob -ScriptDirectory $ScriptDirectory -Source $archiveB `
            -InstallDir $aliasInstallDir -ReadyFile $readyB -HoldSeconds 5
        $jobs += $secondJob
        $null = Wait-Job -Job $secondJob -Timeout 10
        Assert-Smoke ($secondJob.State -eq 'Failed') '并发安装的失败者没有快速失败'
        $secondChildJob = $secondJob.ChildJobs[0]
        $secondErrorText = ([string](@($secondChildJob.Error) | Out-String -Width 4096)).Trim()
        $secondReason = $secondChildJob.JobStateInfo.Reason
        $secondReasonText = if ($null -eq $secondReason) { '' } else { ([string]$secondReason).Trim() }
        $secondDiagnostics = @()
        if (-not [string]::IsNullOrWhiteSpace($secondErrorText)) {
            $secondDiagnostics += "Error：$secondErrorText"
        }
        if (-not [string]::IsNullOrWhiteSpace($secondReasonText)) {
            $secondDiagnostics += "JobStateInfo.Reason：$secondReasonText"
        }
        if ($secondDiagnostics.Count -eq 0) {
            $secondDiagnostics += 'ChildJobs[0].Error 与 ChildJobs[0].JobStateInfo.Reason 均为空'
        }
        $secondErrors = $secondDiagnostics -join "`n"
        Assert-Smoke ($secondErrors -like "*$lockBusyMessage*") "并发安装失败者没有给出固定提示：$secondErrors"
        Assert-Smoke ((Get-Job -Id $firstJob.Id).State -eq 'Running') '并发安装的失败者没有在持锁安装完成前返回'

        $null = Wait-Job -Job $firstJob -Timeout 20
        Assert-Smoke ((Get-Job -Id $firstJob.Id).State -eq 'Completed') '持锁安装未成功完成'
        $installedVersion = & pwsh -NoProfile -File (Join-Path $ScriptDirectory 'start.ps1') `
            -InstallDir $installDir -ApplicationArgument @('--version')
        Assert-Smoke ($LASTEXITCODE -eq 0 -and (($installedVersion -join "`n") -match '^lumaclip-native\s+')) `
            '并发安装后入口版本不可用'
        Assert-Smoke ((@(Get-Content -LiteralPath $marker) -contains 'file bin/lumaclip-native.exe')) `
            '并发安装后托管标记缺少入口清单'
        Assert-Smoke ((Get-Content -LiteralPath (Join-Path $installDir 'README.md') -Raw).Trim() -eq
            'concurrent release version 0.2.0') '并发安装后 README 与胜出版本不一致'
        Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '并发安装删除了用户文件'
        foreach ($relativePath in @(Get-Content -LiteralPath $marker | Where-Object { $_ -like 'file *' } |
            ForEach-Object { ($_ -split '\s+', 2)[1] })) {
            $installedFile = Join-Path $installDir $relativePath
            $winnerFile = Join-Path $sourceA $relativePath
            Assert-Smoke (Test-Path -LiteralPath $installedFile -PathType Leaf) "并发安装后缺少托管文件：$relativePath"
            Assert-Smoke ((Get-FileHash -Algorithm SHA256 -LiteralPath $installedFile).Hash -eq
                (Get-FileHash -Algorithm SHA256 -LiteralPath $winnerFile).Hash) "并发安装留下了混合版本文件：$relativePath"
        }
        Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir

        $uninstallInstallJob = Start-SmokeInstallJob -ScriptDirectory $ScriptDirectory -Source $archiveA `
            -InstallDir $installDir -ReadyFile $readyUninstall -HoldSeconds 5
        $jobs += $uninstallInstallJob
        Assert-Smoke (Wait-SmokeFile -Path $readyUninstall -TimeoutSeconds 10) '并发卸载测试的持锁安装未取得锁'
        $uninstallError = $null
        try {
            & (Join-Path $ScriptDirectory 'uninstall.ps1') -InstallDir $aliasInstallDir
        }
        catch {
            $uninstallError = $_
        }
        Assert-Smoke ($null -ne $uninstallError) '安装持锁期间并发卸载仍然成功'
        Assert-Smoke ($uninstallError.Exception.Message -like "*$lockBusyMessage*") `
            "并发卸载没有给出固定提示：$($uninstallError.Exception.Message)"
        Assert-Smoke ((Test-Path -LiteralPath $marker -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $installDir 'bin/lumaclip-native.exe') -PathType Leaf) -and
            (Test-Path -LiteralPath $sentinel -PathType Leaf)) '并发卸载破坏了正在升级的安装或用户文件'
        $null = Wait-Job -Job $uninstallInstallJob -Timeout 20
        Assert-Smoke ((Get-Job -Id $uninstallInstallJob.Id).State -eq 'Completed') `
            '并发卸载失败后原升级安装未成功完成'
        Assert-Smoke ((Get-Content -LiteralPath (Join-Path $installDir 'README.md') -Raw).Trim() -eq
            'concurrent release version 0.2.0') '并发卸载测试后的安装版本不符合预期'
        Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '并发卸载测试后用户文件丢失'
        Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir
    }
    finally {
        foreach ($job in $jobs) {
            if ($null -ne $job) {
                Stop-Job -Job $job -ErrorAction SilentlyContinue
                Remove-Job -Job $job -Force -ErrorAction SilentlyContinue
            }
        }
    }
}

<#
.SYNOPSIS
 验证暂存或替换失败时保留旧安装并允许重试
.PARAMETER ScriptDirectory
 发布脚本目录
.PARAMETER Archive
 初始发布归档
.PARAMETER TestRoot
 测试根目录
#>
function Assert-UpgradeFailureRetry {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptDirectory,
        [Parameter(Mandatory = $true)][string]$Archive,
        [Parameter(Mandatory = $true)][string]$TestRoot
    )
    $root = Join-Path $TestRoot 'upgrade-failure'
    $installDir = Join-Path $root 'install'
    $sourceDir = Join-Path $root 'upgrade-source'
    $upgradeArchive = Join-Path $root 'lumaclip-upgrade.zip'
    $marker = Join-Path $installDir '.lumaclip-managed'
    $sentinel = Join-Path $installDir 'keep-user-file'
    New-Item -ItemType Directory -Force -Path $root, $sourceDir | Out-Null
    Expand-Archive -LiteralPath $Archive -DestinationPath $sourceDir -Force
    Set-Content -LiteralPath (Join-Path $sourceDir 'README.md') `
        -Value 'upgrade release must be active only after a successful retry'
    Compress-Archive -Path (Join-Path $sourceDir '*') -DestinationPath $upgradeArchive -Force
    $upgradeName = Split-Path -Leaf $upgradeArchive
    (Get-FileHash -Algorithm SHA256 -LiteralPath $upgradeArchive).Hash.ToLowerInvariant() +
        "  $upgradeName" | Set-Content -Encoding ascii "$upgradeArchive.sha256"

    & (Join-Path $ScriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Set-Content -LiteralPath $sentinel -Value 'user file must survive failed and repeated upgrades'
    $oldVersion = & pwsh -NoProfile -File (Join-Path $ScriptDirectory 'start.ps1') `
        -InstallDir $installDir -ApplicationArgument @('--version')
    Assert-Smoke ($LASTEXITCODE -eq 0 -and (($oldVersion -join "`n") -match '^lumaclip-native\s+0\.1\.0')) `
        '升级测试的初始版本不符合预期'

    $copyError = Invoke-ExpectedInstallFailure -ScriptDirectory $ScriptDirectory `
        -Source $upgradeArchive -InstallDir $installDir `
        -EnvironmentName 'LUMACLIP_TEST_INSTALL_FAIL_AFTER_COPY' -EnvironmentValue '2'
    Assert-Smoke (Test-Path -LiteralPath $marker -PathType Leaf) "暂存复制失败破坏了托管标记：$copyError"
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '暂存复制失败破坏了用户文件'
    $oldVersion = & pwsh -NoProfile -File (Join-Path $ScriptDirectory 'start.ps1') `
        -InstallDir $installDir -ApplicationArgument @('--version')
    Assert-Smoke ($LASTEXITCODE -eq 0 -and (($oldVersion -join "`n") -match '^lumaclip-native\s+0\.1\.0')) `
        '暂存复制失败后旧版本不可用'
    Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir

    $replaceError = Invoke-ExpectedInstallFailure -ScriptDirectory $ScriptDirectory `
        -Source $upgradeArchive -InstallDir $installDir `
        -EnvironmentName 'LUMACLIP_TEST_INSTALL_FAIL_AFTER_REPLACE' -EnvironmentValue '2'
    Assert-Smoke (Test-Path -LiteralPath $marker -PathType Leaf) "文件替换失败破坏了托管标记：$replaceError"
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '文件替换失败破坏了用户文件'
    $oldVersion = & pwsh -NoProfile -File (Join-Path $ScriptDirectory 'start.ps1') `
        -InstallDir $installDir -ApplicationArgument @('--version')
    Assert-Smoke ($LASTEXITCODE -eq 0 -and (($oldVersion -join "`n") -match '^lumaclip-native\s+0\.1\.0')) `
        '文件替换失败后未恢复旧版本'
    Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir

    & (Join-Path $ScriptDirectory 'install.ps1') -Source $upgradeArchive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '升级重试破坏了用户文件'
    Assert-Smoke ((Get-Content -LiteralPath (Join-Path $installDir 'README.md') -Raw).Trim() -eq
        'upgrade release must be active only after a successful retry') '升级重试没有切换到新发布文件'
    Assert-Smoke (@(Get-Content -LiteralPath $marker) -contains 'file bin/lumaclip-native.exe') `
        '升级重试后的托管标记内容不完整'
    Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir

    & (Join-Path $ScriptDirectory 'install.ps1') -Source $upgradeArchive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '重复升级破坏了用户文件'
    Assert-NoUpgradeStagingResidue -Root $root -InstallDir $installDir
}

try {
    $installDir = Join-Path $testRoot 'install'
    $homeDir = Join-Path $testRoot 'home'
    $dataDir = Join-Path $testRoot 'data'
    $marker = Join-Path $installDir '.lumaclip-managed'
    $benchmarkDoc = Join-Path $installDir 'docs/performance-benchmark.md'
    $tempRoot = [System.IO.Path]::GetTempPath()
    $installStageBaseline = @(Get-InstallStagingDirectories -TempRoot $tempRoot)
    New-Item -ItemType Directory -Force -Path $homeDir, $dataDir | Out-Null
    & (Join-Path $scriptDirectory 'verify.ps1') -Archive $Archive
    & (Join-Path $scriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath (Join-Path $installDir 'bin/lumaclip-native.exe') -PathType Leaf) '安装后缺少可执行入口'
    Assert-Smoke (Test-Path -LiteralPath $benchmarkDoc -PathType Leaf) '安装后缺少 docs/performance-benchmark.md'
    Assert-Smoke ((@(Get-Content -LiteralPath $marker) -contains 'file docs/performance-benchmark.md')) '安装托管清单缺少 docs/performance-benchmark.md'
    Assert-NoInstallStagingResidue -TempRoot $tempRoot -Baseline $installStageBaseline -Phase '首次安装'

    $sentinel = Join-Path $installDir 'keep-user-file'
    Set-Content -LiteralPath $sentinel -Value 'user data must survive reinstall and uninstall'
    $history = Join-Path $dataDir 'LumaClip/history'
    $userNote = Join-Path $dataDir 'LumaClip/keep-user-note'
    $knownDataFiles = @(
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
    $crashSecret = '{{SECRET_93f2c714}}'
    $crashTemporaryFiles = @(
        'history.tmp.4242.1700000000000000000.7',
        'history.recovery.tmp.4242.1700000000000000001.8',
        'settings.tmp.4242.1700000000000000002.9'
    )
    $retainedTemporaryLookalikes = @(
        'history.tmp.user-note',
        'history.tmp.4242.not-nanos.7',
        'history.tmp.4242.1700000000000000000.7.extra',
        'history.recovery.tmp.4242.1700000000000000001.8.extra',
        'settings.tmp.4242.1700000000000000002',
        'settings.tmp.4242.1700000000000000002.9.extra'
    )
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $history) | Out-Null
    foreach ($dataFile in $knownDataFiles) {
        Set-Content -LiteralPath (Join-Path $dataDir "LumaClip/$dataFile") -Value "known application data must survive default uninstall: $dataFile"
    }
    $settings = Join-Path $dataDir 'LumaClip/settings'
    Set-Content -LiteralPath $settings -Value @('version=1', 'auto_paste_enabled=false')
    Set-Content -LiteralPath $userNote -Value 'unrelated user data must survive explicit purge'
    $nestedTempFile = Join-Path $dataDir 'LumaClip/nested/history.tmp.900.1000.11'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $nestedTempFile) | Out-Null
    Set-Content -LiteralPath $nestedTempFile `
        -Value 'nested user data must survive because cleanup is not recursive'
    foreach ($temporaryFile in $crashTemporaryFiles) {
        Set-Content -LiteralPath (Join-Path $dataDir "LumaClip/$temporaryFile") -Value $crashSecret
    }
    foreach ($lookalike in $retainedTemporaryLookalikes) {
        Set-Content -LiteralPath (Join-Path $dataDir "LumaClip/$lookalike") `
            -Value 'user data with a temporary-looking name must survive'
    }

    $versionOutput = & pwsh -NoProfile -File (Join-Path $scriptDirectory 'start.ps1') `
        -InstallDir $installDir -ApplicationArgument @('--version')
    Assert-Smoke ($LASTEXITCODE -eq 0) '已安装入口无法输出版本'
    Assert-Smoke (($versionOutput -join "`n") -match '^lumaclip-native\s+') '入口版本输出不符合约定'

    & (Join-Path $scriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '重复安装覆盖了非托管文件'
    Assert-Smoke (Test-Path -LiteralPath $benchmarkDoc -PathType Leaf) '重装后缺少 docs/performance-benchmark.md'
    Assert-Smoke ((@(Get-Content -LiteralPath $marker) -contains 'file docs/performance-benchmark.md')) '重装托管清单缺少 docs/performance-benchmark.md'
    Assert-NoInstallStagingResidue -TempRoot $tempRoot -Baseline $installStageBaseline -Phase '重装'

    $legacyManagedDoc = Join-Path $installDir 'docs/obsolete-managed.md'
    Set-Content -LiteralPath $legacyManagedDoc -Value 'managed by previous release'
    $legacyMarkerLines = @(Get-Content -LiteralPath $marker | Where-Object { $_ -ne 'file docs/performance-benchmark.md' })
    $legacyMarkerLines += 'file docs/obsolete-managed.md'
    $legacyMarkerLines | Set-Content -LiteralPath $marker -Encoding utf8
    Remove-Item -LiteralPath $benchmarkDoc -Force
    & (Join-Path $scriptDirectory 'install.ps1') -Source $Archive -InstallDir $installDir
    Assert-Smoke (Test-Path -LiteralPath $benchmarkDoc -PathType Leaf) '旧托管清单升级后缺少 docs/performance-benchmark.md'
    Assert-Smoke (-not (Test-Path -LiteralPath $legacyManagedDoc)) '旧托管清单中的过期文件未被清理'
    $upgradedMarker = @(Get-Content -LiteralPath $marker)
    Assert-Smoke (($upgradedMarker -contains 'file docs/performance-benchmark.md') -and
        ($upgradedMarker -notcontains 'file docs/obsolete-managed.md')) '旧托管清单升级后的清单内容不符合约定'
    Assert-Smoke (Test-Path -LiteralPath $sentinel -PathType Leaf) '旧托管清单升级覆盖了非托管文件'
    Assert-NoInstallStagingResidue -TempRoot $tempRoot -Baseline $installStageBaseline -Phase '旧清单升级'
    Assert-UpgradeFailureRetry -ScriptDirectory $scriptDirectory -Archive $Archive -TestRoot $testRoot
    Assert-FreshNestedInstallAndRollback -ScriptDirectory $scriptDirectory -Archive $Archive -TestRoot $testRoot
    Assert-LongInstallDirectoryName -ScriptDirectory $scriptDirectory -Archive $Archive -TestRoot $testRoot
    Assert-ConcurrentInstallLock -ScriptDirectory $scriptDirectory -Archive $Archive -TestRoot $testRoot

    $env:LOCALAPPDATA = $dataDir
    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir
    Assert-Smoke (-not (Test-Path -LiteralPath (Join-Path $installDir 'bin/lumaclip-native.exe'))) '卸载后仍有托管入口'
    Assert-Smoke (-not (Test-Path -LiteralPath $benchmarkDoc)) '卸载后仍保留 docs/performance-benchmark.md'
    Assert-Smoke ((Test-Path -LiteralPath $sentinel -PathType Leaf) -and
        (Test-Path -LiteralPath $userNote -PathType Leaf)) '卸载破坏了非托管文件或用户数据'
    foreach ($dataFile in $knownDataFiles) {
        Assert-Smoke (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$dataFile") -PathType Leaf) "默认卸载未保留历史或设置文件：$dataFile"
    }
    foreach ($temporaryFile in $crashTemporaryFiles) {
        Assert-Smoke (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$temporaryFile") -PathType Leaf) "默认卸载未保留崩溃临时文件：$temporaryFile"
    }
    Assert-Smoke ((@(Get-Content -LiteralPath $settings) -contains 'auto_paste_enabled=false')) '默认卸载破坏了设置文件内容'
    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir
    foreach ($dataFile in $knownDataFiles) {
        Assert-Smoke (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$dataFile") -PathType Leaf) "安装目录缺失时的默认卸载未保留历史或设置文件：$dataFile"
    }
    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir -PurgeData
    Assert-Smoke ((Test-Path -LiteralPath $sentinel -PathType Leaf) -and
        (Test-Path -LiteralPath $userNote -PathType Leaf)) '无托管标记卸载删除了非托管文件或用户数据'
    foreach ($dataFile in $knownDataFiles) {
        Assert-Smoke (-not (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$dataFile"))) "显式清理后仍保留已知历史或设置文件：$dataFile"
    }
    foreach ($temporaryFile in $crashTemporaryFiles) {
        Assert-Smoke (-not (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$temporaryFile"))) "显式清理后仍保留原子写崩溃临时文件：$temporaryFile"
    }
    $secretMatches = @(Get-ChildItem -LiteralPath (Join-Path $dataDir 'LumaClip') -Recurse -File -Force |
        Select-String -SimpleMatch $crashSecret)
    Assert-Smoke ($secretMatches.Count -eq 0) '显式清理后数据目录仍包含崩溃临时文件中的敏感内容'
    foreach ($lookalike in $retainedTemporaryLookalikes) {
        Assert-Smoke (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$lookalike") -PathType Leaf) "显式清理误删了仅形似的用户文件：$lookalike"
    }
    Assert-Smoke (Test-Path -LiteralPath $nestedTempFile -PathType Leaf) `
        '显式清理递归进入了数据子目录或误删嵌套用户文件'
    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir -PurgeData
    Assert-Smoke ((Test-Path -LiteralPath $sentinel -PathType Leaf) -and
        (Test-Path -LiteralPath $userNote -PathType Leaf)) '重复显式清理删除了非托管文件或用户数据'
    foreach ($dataFile in $knownDataFiles) {
        Assert-Smoke (-not (Test-Path -LiteralPath (Join-Path $dataDir "LumaClip/$dataFile"))) "重复显式清理不幂等，仍保留已知历史或设置文件：$dataFile"
    }

    $boundaryData = Join-Path $dataDir 'LumaClip'
    $boundaryHistory = Join-Path $boundaryData 'history'
    Set-Content -LiteralPath $boundaryHistory -Value 'history must survive temporary preflight failure'
    $temporaryDirectory = Join-Path $boundaryData 'history.recovery.tmp.701.801.10'
    New-Item -ItemType Directory -Path $temporaryDirectory | Out-Null
    $boundaryRejected = $false
    try {
        & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir -PurgeData
    }
    catch {
        if ($_.Exception.Message -like '*不是普通文件*') {
            $boundaryRejected = $true
        } else {
            throw
        }
    }
    Assert-Smoke $boundaryRejected '显式清理接受了目录形式的原子写临时路径'
    Assert-Smoke (Test-Path -LiteralPath $boundaryHistory -PathType Leaf) '原子写临时目录预检失败前发生了部分清理'
    Remove-Item -LiteralPath $temporaryDirectory -Force

    $junctionTarget = Join-Path $testRoot 'purge-junction-target'
    New-Item -ItemType Directory -Path $junctionTarget | Out-Null
    $temporaryJunction = Join-Path $boundaryData 'settings.tmp.702.802.11'
    New-Item -ItemType Junction -Path $temporaryJunction -Target $junctionTarget | Out-Null
    $boundaryRejected = $false
    try {
        & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $installDir -PurgeData
    }
    catch {
        if ($_.Exception.Message -like '*重解析点*') {
            $boundaryRejected = $true
        } else {
            throw
        }
    }
    Assert-Smoke $boundaryRejected '显式清理接受了重解析点形式的原子写临时路径'
    Assert-Smoke (Test-Path -LiteralPath $boundaryHistory -PathType Leaf) '原子写临时重解析点预检失败前发生了部分清理'
    Remove-Item -LiteralPath $temporaryJunction -Force

    $legacyInstall = Join-Path $testRoot 'legacy-install'
    New-Item -ItemType Directory -Force -Path (Join-Path $legacyInstall 'docs') | Out-Null
    $legacyBenchmarkDoc = Join-Path $legacyInstall 'docs/performance-benchmark.md'
    $legacySentinel = Join-Path $legacyInstall 'keep-user-file'
    Set-Content -LiteralPath $legacyBenchmarkDoc -Value 'legacy managed copy without marker'
    Set-Content -LiteralPath $legacySentinel -Value 'unknown user file'
    $legacyRejected = $false
    try {
        & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $legacyInstall
    }
    catch {
        if ($_.Exception.Message -like '*缺少托管标记*') {
            $legacyRejected = $true
        } else {
            throw
        }
    }
    Assert-Smoke $legacyRejected '无托管标记但仍有性能文档时卸载器没有停止'
    Assert-Smoke ((Test-Path -LiteralPath $legacyBenchmarkDoc -PathType Leaf) -and
        (Test-Path -LiteralPath $legacySentinel -PathType Leaf)) '无托管标记卸载停止前删除了文件'

    Set-Content -LiteralPath $history -Value 'history can be purged after the install directory was removed'
    Set-Content -LiteralPath $settings -Value @('version=1', 'auto_paste_enabled=false')
    $missingInstall = Join-Path $testRoot 'missing-install'
    & (Join-Path $scriptDirectory 'uninstall.ps1') -InstallDir $missingInstall -PurgeData
    Assert-Smoke (-not (Test-Path -LiteralPath $history)) '安装目录不存在时显式清理未删除历史'
    Assert-Smoke (-not (Test-Path -LiteralPath $settings)) '安装目录不存在时显式清理未删除设置'
    Assert-Smoke (Test-Path -LiteralPath $userNote -PathType Leaf) '安装目录不存在时显式清理删除了非历史用户数据'
    Write-Output "发布生命周期 smoke 通过：$Archive"
}
finally {
    if ($null -eq $originalLocalAppData) {
        Remove-Item Env:LOCALAPPDATA -ErrorAction SilentlyContinue
    } else {
        $env:LOCALAPPDATA = $originalLocalAppData
    }
    if (Test-Path -LiteralPath $testRoot) { Remove-Item -LiteralPath $testRoot -Recurse -Force }
}
