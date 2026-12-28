#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
system_name="$(uname -s)"
binary="${LUMACLIP_NATIVE_BINARY:-$repo_root/target/release/lumaclip-native}"
sample_count="${LUMACLIP_NATIVE_BENCHMARK_SAMPLES:-5}"
native_records="${LUMACLIP_NATIVE_BENCHMARK_RECORDS:-200}"
native_scroll_steps="${LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS:-60}"
native_idle_ms="${LUMACLIP_NATIVE_BENCHMARK_IDLE_MS:-1500}"
native_timeout_seconds="${LUMACLIP_NATIVE_BENCHMARK_TIMEOUT_SECONDS:-60}"
require_desktop="${LUMACLIP_NATIVE_BENCHMARK_REQUIRE_DESKTOP:-0}"
output_dir="${LUMACLIP_NATIVE_BENCHMARK_OUTPUT_DIR:-}"

if [[ "$sample_count" =~ ^[1-9][0-9]*$ ]]; then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_SAMPLES 必须是正整数：$sample_count" >&2
  exit 2
fi
if [[ "$native_records" =~ ^[1-9][0-9]*$ ]] && (( native_records <= 10000 )); then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_RECORDS 必须在 1..=10000 内：$native_records" >&2
  exit 2
fi
if [[ "$native_scroll_steps" =~ ^[1-9][0-9]*$ ]] && (( native_scroll_steps <= 1000 )); then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS 必须在 1..=1000 内：$native_scroll_steps" >&2
  exit 2
fi
if [[ "$native_idle_ms" =~ ^[0-9]+$ ]] && (( native_idle_ms <= 60000 )); then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_IDLE_MS 必须在 0..=60000 内：$native_idle_ms" >&2
  exit 2
fi
if [[ "$native_timeout_seconds" =~ ^[1-9][0-9]*$ ]]; then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_TIMEOUT_SECONDS 必须是正整数：$native_timeout_seconds" >&2
  exit 2
fi
if [[ "$require_desktop" == "0" || "$require_desktop" == "1" ]]; then :; else
  echo "LUMACLIP_NATIVE_BENCHMARK_REQUIRE_DESKTOP 必须是 0 或 1：$require_desktop" >&2
  exit 2
fi

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-native-window.XXXXXX")"
active_launcher_pid=""
active_native_pid=""
# /**
#  * 终止原生窗口采样进程并删除临时目录
#  *
#  * @return 不返回
#  */
cleanup() {
  if [[ -n "$active_launcher_pid" ]] && kill -0 "$active_launcher_pid" 2>/dev/null; then
    kill "$active_launcher_pid" 2>/dev/null || true
    wait "$active_launcher_pid" 2>/dev/null || true
  fi
  if [[ -n "$active_native_pid" ]] && kill -0 "$active_native_pid" 2>/dev/null; then
    kill "$active_native_pid" 2>/dev/null || true
    wait "$active_native_pid" 2>/dev/null || true
  fi
  rm -rf "$work_dir"
}
trap cleanup EXIT

# /**
#  * 从日志文件读取指定名称的指标值
#  *
#  * @param log_file 原生窗口采样日志文件
#  * @param prefix 指标名称
#  * @return 返回最后一个匹配的指标值，找不到时返回非零
#  */
extract_metric() {
  local log_file="$1"
  local prefix="$2"
  awk -F= -v prefix="$prefix" '
    $1 == prefix { value = $2; found = 1 }
    END {
      if (!found) {
        exit 1
      }
      print value
    }
  ' "$log_file"
}

# /**
#  * 读取原生进程的常驻内存和线程数
#  *
#  * @param pid 原生进程编号
#  * @return 返回 RSS 和线程数两行文本，无法读取时返回非零
#  */
read_process_resources() {
  local pid="$1"
  local rss threads
  rss="$(ps -o rss= -p "$pid" | awk 'NR == 1 { gsub(/[[:space:]]/, "", $1); print $1 }')"
  if [[ "$system_name" == "Linux" ]]; then
    threads="$(ps -o nlwp= -p "$pid" | awk 'NR == 1 { gsub(/[[:space:]]/, "", $1); print $1 }')"
  elif [[ "$system_name" == "Darwin" ]]; then
    threads="$(ps -M -p "$pid" | awk 'NR > 1 { count += 1 } END { print count + 0 }')"
  else
    threads=""
  fi
  if [[ ! "$rss" =~ ^[0-9]+$ || ! "$threads" =~ ^[0-9]+$ ]]; then
    return 1
  fi
  printf '%s\n%s\n' "$rss" "$threads"
}

# /**
#  * 检查当前系统是否具备真实桌面窗口采样条件
#  *
#  * @return 条件满足时返回零，否则返回非零
#  */
desktop_probe() {
  case "$system_name" in
    Darwin)
      command -v open >/dev/null 2>&1 || {
        echo "macOS 缺少 open，无法激活真实桌面窗口" >&2
        return 1
      }
      command -v ps >/dev/null 2>&1 || {
        echo "macOS 缺少 ps，无法采样原生进程资源" >&2
        return 1
      }
      ;;
    Linux)
      if [[ -z "${DISPLAY:-}" ]]; then
        echo "Linux 没有 DISPLAY，未检测到真实 X11 桌面会话" >&2
        return 1
      fi
      if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
        echo "Linux 同时设置了 WAYLAND_DISPLAY，无法证明原生窗口采样使用 X11；请先清除该变量" >&2
        return 1
      fi
      command -v xdpyinfo >/dev/null 2>&1 || {
        echo "Linux 缺少 xdpyinfo，无法确认真实 X11 显示" >&2
        return 1
      }
      command -v xprop >/dev/null 2>&1 || {
        echo "Linux 缺少 xprop，无法确认真实窗口管理器" >&2
        return 1
      }
      if ps -eo args= 2>/dev/null | grep -Eq '(^|[[:space:]])[Xx][Vv]fb([[:space:]]|$)'; then
        echo "Linux 当前 DISPLAY 由 Xvfb 提供，不能作为真实桌面或 GPU 窗口证据" >&2
        return 1
      fi
      xdpyinfo >/dev/null 2>&1 || {
        echo "Linux DISPLAY 不可连接，未检测到真实 X11 桌面会话" >&2
        return 1
      }
      wm_check="$(xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null || true)"
      if [[ ! "$wm_check" =~ window[[:space:]]id ]]; then
        echo "Linux X11 根窗口没有报告窗口管理器，不能作为真实桌面窗口证据" >&2
        return 1
      fi
      command -v ps >/dev/null 2>&1 || {
        echo "Linux 缺少 ps，无法采样原生进程资源" >&2
        return 1
      }
      ;;
    *)
      echo "当前 Unix 平台不支持原生窗口采样：$system_name" >&2
      return 1
      ;;
  esac
}

# /**
#  * 输出缺少真实桌面时的跳过结果
#  *
#  * @param reason 跳过原因
#  * @return 缺少强制桌面要求时返回零，否则以错误码退出
#  */
emit_skipped() {
  local reason="$1"
  echo "benchmark.native.status=skipped"
  echo "benchmark.native.skipped_reason=$reason"
  if [[ "$require_desktop" == "1" ]]; then
    echo "原生窗口采样被要求必须运行，但没有可用的真实桌面会话：$reason" >&2
    exit 3
  fi
}

# /**
#  * 校验原生窗口采样日志中的完成、激活、隐藏和滚动指标
#  *
#  * @param log_file 原生窗口采样日志文件
#  * @return 指标符合要求时返回零，否则返回非零
#  */
validate_native_log() {
  local log_file="$1"
  local status_value window_active idle_hidden scroll_count error_code
  status_value="$(extract_metric "$log_file" "benchmark.native.status" || true)"
  if [[ "$status_value" != "completed" ]]; then
    error_code="$(extract_metric "$log_file" "benchmark.native.error_code" || true)"
    echo "原生窗口采样未完成，状态为 ${status_value:-missing}，错误码为 ${error_code:-unknown}" >&2
    return 1
  fi
  window_active="$(extract_metric "$log_file" "benchmark.native.window_active" || true)"
  if [[ "$window_active" != "true" ]]; then
    echo "原生窗口采样未观察到真实窗口激活，实际为 ${window_active:-missing}" >&2
    return 1
  fi
  idle_hidden="$(extract_metric "$log_file" "benchmark.native.idle_window_hidden" || true)"
  if [[ "$idle_hidden" != "true" ]]; then
    echo "原生窗口采样在空闲阶段前没有隐藏窗口，实际为 ${idle_hidden:-missing}" >&2
    return 1
  fi
  scroll_count="$(extract_metric "$log_file" "benchmark.native.scroll_frames_count" || true)"
  if [[ "$scroll_count" != "$native_scroll_steps" ]]; then
    echo "原生窗口采样滚动帧数量不符，期望 ${native_scroll_steps}，实际为 ${scroll_count:-missing}" >&2
    return 1
  fi
}

# /**
#  * 创建用于 LaunchServices 启动的临时 macOS 应用包
#  *
#  * @param bundle 临时应用包目录
#  * @param pid_file 记录原生进程编号的文件
#  * @return 返回零
#  */
write_macos_bundle() {
  local bundle="$1"
  local pid_file="$2"
  mkdir -p "$bundle/Contents/MacOS"
  cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>LumaClipNativeBenchmark</string>
  <key>CFBundleDisplayName</key><string>LumaClipNativeBenchmark</string>
  <key>CFBundleIdentifier</key><string>com.lumaclip.native-window-benchmark.$$</string>
  <key>CFBundleExecutable</key><string>LumaClipNativeBenchmark</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
  cat > "$bundle/Contents/MacOS/LumaClipNativeBenchmark" <<EOF
#!/bin/sh
printf '%s\\n' "\$\$" > "$pid_file"
exec "$binary" --native-benchmark
EOF
  chmod +x "$bundle/Contents/MacOS/LumaClipNativeBenchmark"
}

# /**
#  * 复制单个样本的标准输出和错误日志到证据目录
#  *
#  * @param sample 样本编号
#  * @param out_log 标准输出日志路径
#  * @param err_log 标准错误日志路径
#  * @return 返回零
#  */
copy_evidence() {
  local sample="$1"
  local out_log="$2"
  local err_log="$3"
  if [[ -n "$output_dir" ]]; then
    mkdir -p "$output_dir"
    if [[ -f "$out_log" ]]; then
      cp "$out_log" "$output_dir/native-$sample.stdout.log"
    fi
    if [[ -f "$err_log" ]]; then
      cp "$err_log" "$output_dir/native-$sample.stderr.log"
    fi
  fi
}

# /**
#  * 启动并采集一个真实原生窗口样本
#  *
#  * @param sample 样本编号
#  * @return 样本完成且指标有效时返回零，否则返回非零
#  */
measure_native_sample() {
  local sample="$1"
  local out_log="$work_dir/native-$sample.out.log"
  local err_log="$work_dir/native-$sample.err.log"
  local history_file="$work_dir/native-$sample.history"
  local pid_file="$work_dir/native-$sample.pid"
  local launcher_pid=""
  local pid=""
  local rss=""
  local threads=""
  local resources=""
  local attempt
  local max_attempts=$((native_timeout_seconds * 20))
  local exit_code=0

  if [[ "$system_name" == "Darwin" ]]; then
    local bundle="$work_dir/native-$sample.app"
    write_macos_bundle "$bundle" "$pid_file"
    open -W -n \
      --env LUMACLIP_HISTORY="$history_file" \
      --env LUMACLIP_NATIVE_BENCHMARK_RECORDS="$native_records" \
      --env LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS="$native_scroll_steps" \
      --env LUMACLIP_NATIVE_BENCHMARK_IDLE_MS="$native_idle_ms" \
      --stdout "$out_log" --stderr "$err_log" \
      "$bundle" &
    launcher_pid=$!
    active_launcher_pid="$launcher_pid"
  else
    LUMACLIP_HISTORY="$history_file" \
    WAYLAND_DISPLAY="" \
    LUMACLIP_NATIVE_BENCHMARK_RECORDS="$native_records" \
    LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS="$native_scroll_steps" \
    LUMACLIP_NATIVE_BENCHMARK_IDLE_MS="$native_idle_ms" \
      "$binary" --native-benchmark >"$out_log" 2>"$err_log" &
    launcher_pid=$!
    pid="$launcher_pid"
    active_native_pid="$pid"
    active_launcher_pid="$launcher_pid"
  fi

  for ((attempt = 0; attempt < max_attempts; attempt++)); do
    if [[ -z "$pid" && -s "$pid_file" ]]; then
      pid="$(sed -n '1p' "$pid_file")"
      active_native_pid="$pid"
    fi
    if [[ -z "$rss" && -f "$out_log" ]] && grep -q '^benchmark.native.idle_ready=1$' "$out_log"; then
      if [[ -n "$pid" ]] && resources="$(read_process_resources "$pid" 2>/dev/null)"; then
        rss="${resources%%$'\n'*}"
        threads="${resources#*$'\n'}"
      fi
    fi
    if ! kill -0 "$launcher_pid" 2>/dev/null; then
      break
    fi
    sleep 0.05
  done

  if kill -0 "$launcher_pid" 2>/dev/null; then
    kill "$launcher_pid" 2>/dev/null || true
    wait "$launcher_pid" 2>/dev/null || true
    if [[ -n "$active_native_pid" ]] && kill -0 "$active_native_pid" 2>/dev/null; then
      kill "$active_native_pid" 2>/dev/null || true
      wait "$active_native_pid" 2>/dev/null || true
    fi
    active_launcher_pid=""
    active_native_pid=""
    cat "$out_log" >&2 2>/dev/null || true
    cat "$err_log" >&2 2>/dev/null || true
    echo "原生窗口采样在 ${native_timeout_seconds} 秒内没有结束，已终止采样进程" >&2
    return 1
  fi
  if [[ "$system_name" != "Darwin" ]]; then
    wait "$launcher_pid" 2>/dev/null || exit_code=$?
  else
    wait "$launcher_pid" 2>/dev/null || true
  fi
  active_launcher_pid=""
  active_native_pid=""
  copy_evidence "$sample" "$out_log" "$err_log"
  if ! validate_native_log "$out_log"; then
    cat "$out_log" >&2 2>/dev/null || true
    cat "$err_log" >&2 2>/dev/null || true
    return 1
  fi
  if [[ "$exit_code" -ne 0 ]]; then
    echo "原生窗口采样进程退出码非零：$exit_code" >&2
    cat "$err_log" >&2 2>/dev/null || true
    return 1
  fi
  if [[ -z "$rss" || -z "$threads" ]]; then
    cat "$out_log" >&2 2>/dev/null || true
    cat "$err_log" >&2 2>/dev/null || true
    echo "原生窗口采样没有在隐藏窗口空闲阶段读取到 RSS 与线程数" >&2
    return 1
  fi

  local render_value presented_value width height scroll_p50 scroll_p95 scroll_max scroll_min
  render_value="$(extract_metric "$out_log" "benchmark.native.first_frame_render_ms")"
  presented_value="$(extract_metric "$out_log" "benchmark.native.first_frame_presented_ms")"
  width="$(extract_metric "$out_log" "benchmark.native.window_width_px")"
  height="$(extract_metric "$out_log" "benchmark.native.window_height_px")"
  scroll_p50="$(extract_metric "$out_log" "benchmark.native.scroll_frames_p50_ms")"
  scroll_p95="$(extract_metric "$out_log" "benchmark.native.scroll_frames_p95_ms")"
  scroll_max="$(extract_metric "$out_log" "benchmark.native.scroll_frames_max_ms")"
  scroll_min="$(extract_metric "$out_log" "benchmark.native.scroll_frames_min_ms")"
  printf '%s\n' "$render_value" >> "$work_dir/first_frame_render_ms.values"
  printf '%s\n' "$presented_value" >> "$work_dir/first_frame_presented_ms.values"
  printf '%s\n' "$scroll_p50" >> "$work_dir/scroll_frames_p50_ms.values"
  printf '%s\n' "$scroll_p95" >> "$work_dir/scroll_frames_p95_ms.values"
  printf '%s\n' "$scroll_max" >> "$work_dir/scroll_frames_max_ms.values"
  printf '%s\n' "$scroll_min" >> "$work_dir/scroll_frames_min_ms.values"
  printf '%s\n' "$rss" >> "$work_dir/idle_rss_kib.values"
  printf '%s\n' "$threads" >> "$work_dir/idle_threads.values"
  echo "benchmark.native.sample.$sample.first_frame_render_ms=$render_value"
  echo "benchmark.native.sample.$sample.first_frame_presented_ms=$presented_value"
  echo "benchmark.native.sample.$sample.window_width_px=$width"
  echo "benchmark.native.sample.$sample.window_height_px=$height"
  echo "benchmark.native.sample.$sample.scroll_frames_count=$native_scroll_steps"
  echo "benchmark.native.sample.$sample.scroll_frames_p50_ms=$scroll_p50"
  echo "benchmark.native.sample.$sample.scroll_frames_p95_ms=$scroll_p95"
  echo "benchmark.native.sample.$sample.scroll_frames_max_ms=$scroll_max"
  echo "benchmark.native.sample.$sample.scroll_frames_min_ms=$scroll_min"
  echo "benchmark.native.sample.$sample.idle_rss_kib=$rss"
  echo "benchmark.native.sample.$sample.idle_threads=$threads"
  if [[ -n "$output_dir" ]]; then
    mkdir -p "$output_dir"
    {
      echo "benchmark.native.sample=$sample"
      echo "benchmark.native.sample.$sample.first_frame_render_ms=$render_value"
      echo "benchmark.native.sample.$sample.first_frame_presented_ms=$presented_value"
      echo "benchmark.native.sample.$sample.window_width_px=$width"
      echo "benchmark.native.sample.$sample.window_height_px=$height"
      echo "benchmark.native.sample.$sample.scroll_frames_count=$native_scroll_steps"
      echo "benchmark.native.sample.$sample.scroll_frames_p50_ms=$scroll_p50"
      echo "benchmark.native.sample.$sample.scroll_frames_p95_ms=$scroll_p95"
      echo "benchmark.native.sample.$sample.scroll_frames_max_ms=$scroll_max"
      echo "benchmark.native.sample.$sample.scroll_frames_min_ms=$scroll_min"
      echo "benchmark.native.sample.$sample.idle_rss_kib=$rss"
      echo "benchmark.native.sample.$sample.idle_threads=$threads"
    } > "$output_dir/native-$sample.metrics.log"
  fi
}

# /**
#  * 计算指标样本的中位数
#  *
#  * @param values_file 指标样本文件
#  * @return 返回中位数
#  */
metric_median() {
  sort -n "$1" | awk '{ values[NR] = $1 } END { if (NR % 2 == 1) print values[(NR + 1) / 2]; else print (values[NR / 2] + values[NR / 2 + 1]) / 2 }'
}

# /**
#  * 计算指标样本的 P95 值
#  *
#  * @param values_file 指标样本文件
#  * @return 返回 P95 值
#  */
metric_p95() {
  sort -n "$1" | awk '{ values[NR] = $1 } END { rank = int((95 * NR + 99) / 100); if (rank < 1) rank = 1; if (rank > NR) rank = NR; print values[rank] }'
}

# /**
#  * 输出一个指标的中位数、P95 和最大值
#  *
#  * @param metric 指标名称
#  * @return 返回零
#  */
print_summary() {
  local metric="$1"
  local values_file="$work_dir/$metric.values"
  echo "benchmark.native.$metric.median=$(metric_median "$values_file")"
  echo "benchmark.native.$metric.p95=$(metric_p95 "$values_file")"
  echo "benchmark.native.$metric.max=$(sort -n "$values_file" | tail -n 1)"
}

echo "benchmark.native.platform=$(printf '%s' "$system_name" | tr '[:upper:]' '[:lower:]')"
echo "benchmark.native.samples=$sample_count"
echo "benchmark.native.records=$native_records"
echo "benchmark.native.scroll_steps=$native_scroll_steps"
echo "benchmark.native.idle_ms=$native_idle_ms"

if ! desktop_probe; then
  emit_skipped "requires-interactive-${system_name}-desktop"
  exit 0
fi
if [[ ! -x "$binary" ]]; then
  echo "原生窗口采样二进制不存在或不可执行：$binary" >&2
  exit 1
fi

for ((sample = 1; sample <= sample_count; sample++)); do
  echo "benchmark.native.sample=$sample"
  measure_native_sample "$sample"
done

print_summary "first_frame_render_ms"
print_summary "first_frame_presented_ms"
print_summary "scroll_frames_p50_ms"
print_summary "scroll_frames_p95_ms"
print_summary "scroll_frames_max_ms"
print_summary "scroll_frames_min_ms"
print_summary "idle_rss_kib"
print_summary "idle_threads"
echo "benchmark.native.status=completed"
