[CmdletBinding()]
param(
    [string]$Binary = "",
    [int]$Samples = 0,
    [int]$Records = 0,
    [int]$ScrollSteps = 0,
    [int]$IdleMilliseconds = 0,
    [int]$TimeoutSeconds = 0,
    [string]$OutputDirectory = "",
    [switch]$RequireDesktop
)

$ErrorActionPreference = 'Stop'

# /**
#  * 读取并校验环境变量中的整数参数
#  *
#  * @param Name 环境变量名称
#  * @param Default 未设置时的默认值
#  * @param Minimum 允许的最小值
#  * @param Maximum 允许的最大值
#  * @return 返回校验后的整数
#  */
function Get-EnvironmentInteger {
    param(
        [string]$Name,
        [int]$Default,
        [int]$Minimum,
        [int]$Maximum
    )
    $raw = [Environment]::GetEnvironmentVariable($Name)
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $Default
    }
    $value = 0
    if (-not [int]::TryParse($raw, [Globalization.NumberStyles]::Integer, [Globalization.CultureInfo]::InvariantCulture, [ref]$value)) {
        throw "$Name 必须是整数：$raw"
    }
    if ($value -lt $Minimum -or $value -gt $Maximum) {
        throw "$Name 必须在 $Minimum..$Maximum 内：$value"
    }
    return $value
}

if ([string]::IsNullOrWhiteSpace($Binary)) {
    $Binary = Join-Path (Get-Location) 'target/release/lumaclip-native.exe'
}
if ($Samples -eq 0) {
    $Samples = Get-EnvironmentInteger 'LUMACLIP_NATIVE_BENCHMARK_SAMPLES' 5 1 100
}
if ($Records -eq 0) {
    $Records = Get-EnvironmentInteger 'LUMACLIP_NATIVE_BENCHMARK_RECORDS' 200 1 10000
}
if ($ScrollSteps -eq 0) {
    $ScrollSteps = Get-EnvironmentInteger 'LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS' 60 1 1000
}
if ($IdleMilliseconds -eq 0) {
    $IdleMilliseconds = Get-EnvironmentInteger 'LUMACLIP_NATIVE_BENCHMARK_IDLE_MS' 1500 0 60000
}
if ($TimeoutSeconds -eq 0) {
    $TimeoutSeconds = Get-EnvironmentInteger 'LUMACLIP_NATIVE_BENCHMARK_TIMEOUT_SECONDS' 60 1 600
}
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $OutputDirectory = [Environment]::GetEnvironmentVariable('LUMACLIP_NATIVE_BENCHMARK_OUTPUT_DIR')
}
$requireDesktop = $RequireDesktop.IsPresent -or ([Environment]::GetEnvironmentVariable('LUMACLIP_NATIVE_BENCHMARK_REQUIRE_DESKTOP') -eq '1')

# /**
#  * 检查当前 Windows 会话是否具备交互式桌面
#  *
#  * @return 具备交互式桌面时返回真，否则返回假
#  */
function Test-InteractiveDesktop {
    try {
        Add-Type -AssemblyName System.Windows.Forms
        return [System.Windows.Forms.SystemInformation]::UserInteractive
    }
    catch {
        return [Environment]::UserInteractive
    }
}

# /**
#  * 从原生窗口采样日志读取指定指标
#  *
#  * @param Path 原生窗口采样日志路径
#  * @param Prefix 指标名称
#  * @return 返回指标值，找不到时抛出异常
#  */
function Get-Metric {
    param(
        [string]$Path,
        [string]$Prefix
    )
    $value = $null
    foreach ($line in (Get-Content -LiteralPath $Path)) {
        $parts = $line -split '=', 2
        if ($parts.Count -eq 2 -and $parts[0] -eq $Prefix) {
            $value = $parts[1]
        }
    }
    if ($null -eq $value) {
        throw "缺少指标：$Prefix"
    }
    return $value
}

# /**
#  * 校验单个原生窗口采样日志的关键状态和滚动数量
#  *
#  * @param Path 原生窗口采样日志路径
#  * @return 校验通过时不返回，失败时抛出异常
#  */
function Assert-NativeBenchmarkLog {
    param(
        [string]$Path
    )
    $status = Get-Metric $Path 'benchmark.native.status'
    if ($status -ne 'completed') {
        $errorCode = ''
        try { $errorCode = Get-Metric $Path 'benchmark.native.error_code' } catch { $errorCode = 'unknown' }
        throw "原生窗口采样未完成，状态为 $status，错误码为 $errorCode"
    }
    if ((Get-Metric $Path 'benchmark.native.window_active') -ne 'true') {
        throw '原生窗口采样未观察到真实窗口激活'
    }
    if ((Get-Metric $Path 'benchmark.native.idle_window_hidden') -ne 'true') {
        throw '原生窗口采样在空闲阶段前没有隐藏窗口'
    }
    if ((Get-Metric $Path 'benchmark.native.scroll_frames_count') -ne [string]$ScrollSteps) {
        throw "原生窗口采样滚动帧数量不符，期望 $ScrollSteps"
    }
}

# /**
#  * 将指标文本转换为不变文化的小数
#  *
#  * @param Value 指标文本
#  * @return 返回解析后的双精度数值
#  */
function Convert-MetricNumber {
    param([string]$Value)
    return [double]::Parse($Value, [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture)
}

# /**
#  * 输出一组指标的中位数、P95 和最大值
#  *
#  * @param Name 指标名称
#  * @param Values 指标样本列表
#  * @return 返回零
#  */
function Write-NativeSummary {
    param(
        [string]$Name,
        [System.Collections.Generic.List[double]]$Values
    )
    if ($Values.Count -eq 0) {
        throw "指标没有样本：$Name"
    }
    $sorted = @($Values | Sort-Object)
    $median = if ($sorted.Count % 2 -eq 1) {
        $sorted[[int](($sorted.Count - 1) / 2)]
    }
    else {
        ($sorted[[int]($sorted.Count / 2 - 1)] + $sorted[[int]($sorted.Count / 2)]) / 2
    }
    $rank = [math]::Ceiling($sorted.Count * 0.95)
    if ($rank -lt 1) { $rank = 1 }
    if ($rank -gt $sorted.Count) { $rank = $sorted.Count }
    $p95 = $sorted[[int]$rank - 1]
    $max = $sorted[$sorted.Count - 1]
    Write-Output ("benchmark.native.{0}.median={1:F3}" -f $Name, $median)
    Write-Output ("benchmark.native.{0}.p95={1:F3}" -f $Name, $p95)
    Write-Output ("benchmark.native.{0}.max={1:F3}" -f $Name, $max)
}

$workDirectory = Join-Path ([IO.Path]::GetTempPath()) ("lumaclip-native-window-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $workDirectory | Out-Null
$metrics = @{}
foreach ($name in @(
        'first_frame_render_ms',
        'first_frame_presented_ms',
        'scroll_frames_p50_ms',
        'scroll_frames_p95_ms',
        'scroll_frames_max_ms',
        'scroll_frames_min_ms',
        'idle_rss_kib',
        'idle_threads'
    )) {
    $metrics[$name] = [System.Collections.Generic.List[double]]::new()
}
$activeProcess = $null
$activeStdoutTask = $null
$activeStderrTask = $null

try {
    Write-Output 'benchmark.native.platform=windows'
    Write-Output ("benchmark.native.samples={0}" -f $Samples)
    Write-Output ("benchmark.native.records={0}" -f $Records)
    Write-Output ("benchmark.native.scroll_steps={0}" -f $ScrollSteps)
    Write-Output ("benchmark.native.idle_ms={0}" -f $IdleMilliseconds)

    if (-not (Test-InteractiveDesktop)) {
        Write-Output 'benchmark.native.status=skipped'
        Write-Output 'benchmark.native.skipped_reason=requires-interactive-windows-desktop'
        if ($requireDesktop) {
            throw '原生窗口采样被要求必须运行，但当前 Windows runner 没有交互式桌面会话'
        }
        return
    }
    if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
        throw "原生窗口采样二进制不存在：$Binary"
    }

    for ($sample = 1; $sample -le $Samples; $sample++) {
        $outLog = Join-Path $workDirectory ("native-{0}.stdout.log" -f $sample)
        $errLog = Join-Path $workDirectory ("native-{0}.stderr.log" -f $sample)
        $historyPath = Join-Path $workDirectory ("native-{0}.history" -f $sample)
        $startInfo = [Diagnostics.ProcessStartInfo]::new()
        $startInfo.FileName = $Binary
        $startInfo.Arguments = '--native-benchmark'
        $startInfo.WorkingDirectory = Split-Path -Parent $Binary
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $false
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        $startInfo.EnvironmentVariables['LUMACLIP_HISTORY'] = $historyPath
        $startInfo.EnvironmentVariables['LUMACLIP_NATIVE_BENCHMARK_RECORDS'] = [string]$Records
        $startInfo.EnvironmentVariables['LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS'] = [string]$ScrollSteps
        $startInfo.EnvironmentVariables['LUMACLIP_NATIVE_BENCHMARK_IDLE_MS'] = [string]$IdleMilliseconds
        $process = [Diagnostics.Process]::new()
        $process.StartInfo = $startInfo
        $activeProcess = $process
        if (-not $process.Start()) {
            throw "无法启动原生窗口采样进程：$Binary"
        }
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $activeStdoutTask = $stdoutTask
        $activeStderrTask = $stderrTask
        $idleResources = $null
        $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
        while (-not $process.HasExited -and [DateTime]::UtcNow -lt $deadline) {
            try {
                $process.Refresh()
                $idleResources = @{
                    rss = [math]::Round($process.WorkingSet64 / 1KB)
                    threads = $process.Threads.Count
                }
            }
            catch {
            }
            Start-Sleep -Milliseconds 50
        }
        if (-not $process.HasExited) {
            try { $process.Kill($true) } catch { try { $process.Kill() } catch {} }
            $process.WaitForExit()
            [IO.File]::WriteAllText($outLog, $stdoutTask.GetAwaiter().GetResult())
            [IO.File]::WriteAllText($errLog, $stderrTask.GetAwaiter().GetResult())
            throw "原生窗口采样在 $TimeoutSeconds 秒内没有结束"
        }
        $process.WaitForExit()
        [IO.File]::WriteAllText($outLog, $stdoutTask.GetAwaiter().GetResult())
        [IO.File]::WriteAllText($errLog, $stderrTask.GetAwaiter().GetResult())
        $exitCode = $process.ExitCode
        $process.Dispose()
        $activeProcess = $null
        $activeStdoutTask = $null
        $activeStderrTask = $null
        if ($OutputDirectory) {
            New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
            Copy-Item -LiteralPath $outLog -Destination (Join-Path $OutputDirectory ("native-{0}.stdout.log" -f $sample)) -Force
            Copy-Item -LiteralPath $errLog -Destination (Join-Path $OutputDirectory ("native-{0}.stderr.log" -f $sample)) -Force
        }
        Assert-NativeBenchmarkLog $outLog
        if ($exitCode -ne 0) {
            throw "原生窗口采样进程退出码非零：$exitCode"
        }
        if ($null -eq $idleResources) {
            throw '原生窗口采样没有在隐藏窗口空闲阶段读取到 RSS 与线程数'
        }
        foreach ($name in @(
                'first_frame_render_ms',
                'first_frame_presented_ms',
                'scroll_frames_p50_ms',
                'scroll_frames_p95_ms',
                'scroll_frames_max_ms',
                'scroll_frames_min_ms'
            )) {
            [void]$metrics[$name].Add((Convert-MetricNumber (Get-Metric $outLog ("benchmark.native.{0}" -f $name))))
        }
        [void]$metrics['idle_rss_kib'].Add([double]$idleResources.rss)
        [void]$metrics['idle_threads'].Add([double]$idleResources.threads)
        foreach ($name in @(
                'first_frame_render_ms',
                'first_frame_presented_ms',
                'scroll_frames_p50_ms',
                'scroll_frames_p95_ms',
                'scroll_frames_max_ms',
                'scroll_frames_min_ms'
            )) {
            Write-Output ("benchmark.native.sample.{0}.{1}={2}" -f $sample, $name, (Get-Metric $outLog ("benchmark.native.{0}" -f $name)))
        }
        Write-Output ("benchmark.native.sample.{0}.scroll_frames_count={1}" -f $sample, $ScrollSteps)
        Write-Output ("benchmark.native.sample.{0}.idle_rss_kib={1}" -f $sample, $idleResources.rss)
        Write-Output ("benchmark.native.sample.{0}.idle_threads={1}" -f $sample, $idleResources.threads)
        if ($OutputDirectory) {
            New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
            @(
                "benchmark.native.sample=$sample"
                "benchmark.native.sample.$sample.first_frame_render_ms=$(Get-Metric $outLog 'benchmark.native.first_frame_render_ms')"
                "benchmark.native.sample.$sample.first_frame_presented_ms=$(Get-Metric $outLog 'benchmark.native.first_frame_presented_ms')"
                "benchmark.native.sample.$sample.scroll_frames_count=$ScrollSteps"
                "benchmark.native.sample.$sample.scroll_frames_p50_ms=$(Get-Metric $outLog 'benchmark.native.scroll_frames_p50_ms')"
                "benchmark.native.sample.$sample.scroll_frames_p95_ms=$(Get-Metric $outLog 'benchmark.native.scroll_frames_p95_ms')"
                "benchmark.native.sample.$sample.scroll_frames_max_ms=$(Get-Metric $outLog 'benchmark.native.scroll_frames_max_ms')"
                "benchmark.native.sample.$sample.scroll_frames_min_ms=$(Get-Metric $outLog 'benchmark.native.scroll_frames_min_ms')"
                "benchmark.native.sample.$sample.idle_rss_kib=$($idleResources.rss)"
                "benchmark.native.sample.$sample.idle_threads=$($idleResources.threads)"
            ) | Set-Content -LiteralPath (Join-Path $OutputDirectory ("native-{0}.metrics.log" -f $sample)) -Encoding utf8
        }
    }

    foreach ($name in @(
            'first_frame_render_ms',
            'first_frame_presented_ms',
            'scroll_frames_p50_ms',
            'scroll_frames_p95_ms',
            'scroll_frames_max_ms',
            'scroll_frames_min_ms',
            'idle_rss_kib',
            'idle_threads'
        )) {
        Write-NativeSummary $name $metrics[$name]
    }
    Write-Output 'benchmark.native.status=completed'
}
finally {
    if ($null -ne $activeProcess) {
        try {
            if (-not $activeProcess.HasExited) {
                try { $activeProcess.Kill($true) } catch { try { $activeProcess.Kill() } catch {} }
                $activeProcess.WaitForExit()
            }
        }
        catch {}
    }
    if ($null -ne $activeStdoutTask) { try { $activeStdoutTask.GetAwaiter().GetResult() | Out-Null } catch {} }
    if ($null -ne $activeStderrTask) { try { $activeStderrTask.GetAwaiter().GetResult() | Out-Null } catch {} }
    if ($null -ne $activeProcess) { try { $activeProcess.Dispose() } catch {} }
    if (Test-Path -LiteralPath $workDirectory) {
        Remove-Item -LiteralPath $workDirectory -Recurse -Force
    }
}
