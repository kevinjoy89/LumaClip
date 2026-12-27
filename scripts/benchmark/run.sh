#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cargo_cmd="${CARGO:-cargo}"
rustc_cmd="${RUSTC:-rustc}"
target_input="${CARGO_TARGET_DIR:-$repo_root/target/benchmark}"
if [[ "$target_input" = /* ]]; then
  target_dir="$target_input"
else
  target_dir="$repo_root/$target_input"
fi
sample_count="${LUMACLIP_BENCHMARK_SAMPLES:-5}"
idle_wait_seconds="${LUMACLIP_BENCHMARK_IDLE_SECONDS:-1}"
profile="${LUMACLIP_BENCHMARK_PROFILE:-debug}"
profile_flag=""
profile_dir="debug"
system_name="$(uname -s)"
native_records="${LUMACLIP_NATIVE_BENCHMARK_RECORDS:-200}"
native_scroll_steps="${LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS:-60}"
native_idle_ms="${LUMACLIP_NATIVE_BENCHMARK_IDLE_MS:-1500}"

if [[ ! "$sample_count" =~ ^[1-9][0-9]*$ ]]; then
  echo "LUMACLIP_BENCHMARK_SAMPLES 必须是正整数：$sample_count" >&2
  exit 2
fi
if [[ ! "$idle_wait_seconds" =~ ^[0-9]+$ ]]; then
  echo "LUMACLIP_BENCHMARK_IDLE_SECONDS 必须是非负整数：$idle_wait_seconds" >&2
  exit 2
fi
if [[ ! "$native_records" =~ ^[0-9]+$ ]]; then
  echo "LUMACLIP_NATIVE_BENCHMARK_RECORDS 必须是非负整数：$native_records" >&2
  exit 2
fi
if [[ ! "$native_scroll_steps" =~ ^[0-9]+$ ]]; then
  echo "LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS 必须是非负整数：$native_scroll_steps" >&2
  exit 2
fi
if [[ ! "$native_idle_ms" =~ ^[0-9]+$ ]]; then
  echo "LUMACLIP_NATIVE_BENCHMARK_IDLE_MS 必须是非负整数：$native_idle_ms" >&2
  exit 2
fi
case "$profile" in
  debug) ;;
  release)
    profile_flag="--release"
    profile_dir="release"
    ;;
  *)
    echo "LUMACLIP_BENCHMARK_PROFILE 只能是 debug 或 release：$profile" >&2
    exit 2
    ;;
esac

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-benchmark.XXXXXX")"
active_pid=""
active_native_pid=""
cleanup() {
  if [[ -n "$active_pid" ]] && kill -0 "$active_pid" 2>/dev/null; then
    kill "$active_pid" 2>/dev/null || true
    wait "$active_pid" 2>/dev/null || true
  fi
  if [[ -n "$active_native_pid" ]] && kill -0 "$active_native_pid" 2>/dev/null; then
    kill "$active_native_pid" 2>/dev/null || true
  fi
  rm -rf "$work_dir"
}
trap cleanup EXIT

# 在同一输出目录运行 Cargo，避免相对 CARGO_TARGET_DIR 漂移
cargo_run() {
  CARGO_TARGET_DIR="$target_dir" "$cargo_cmd" "$@"
}

# 从测试输出中提取唯一一项结构化指标
#
# @param log_file 测试日志路径
# @param prefix 指标行前缀
# @return 指标值
# @throws 指标缺失时返回非零状态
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

# 把一个样本写入指标值文件
#
# @param metric 指标名称
# @param value 指标值
record_metric() {
  printf '%s\n' "$2" >> "$work_dir/$1.values"
}

# 计算一个指标文件的中位数
#
# @param values_file 样本文件
# @return 中位数
metric_median() {
  sort -n "$1" | awk '
    { values[NR] = $1 }
    END {
      if (NR % 2 == 1) {
        print values[(NR + 1) / 2]
      } else {
        print (values[NR / 2] + values[NR / 2 + 1]) / 2
      }
    }
  '
}

# 计算一个指标文件的最大值
#
# @param values_file 样本文件
# @return 最大值
metric_max() {
  sort -n "$1" | tail -n 1
}

# 计算一个指标文件的最近秩 P95
#
# @param values_file 样本文件
# @return P95
metric_p95() {
  sort -n "$1" | awk '
    { values[NR] = $1 }
    END {
      rank = int((95 * NR + 99) / 100)
      if (rank < 1) {
        rank = 1
      }
      if (rank > NR) {
        rank = NR
      }
      print values[rank]
    }
  '
}

# 打印一个指标的中位数、P95 和最大值
#
# @param metric 指标名称
print_summary() {
  local values_file="$work_dir/$1.values"
  local value has_numeric=0 has_unavailable=0
  while IFS= read -r value || [[ -n "$value" ]]; do
    if [[ "$value" == "unavailable" ]]; then
      has_unavailable=1
    elif [[ "$value" =~ ^-?[0-9]+([.][0-9]+)?$ ]]; then
      has_numeric=1
    else
      echo "指标 $1 包含无法汇总的值：$value" >&2
      return 1
    fi
  done < "$values_file"
  if [[ "$has_unavailable" -eq 1 && "$has_numeric" -eq 1 ]]; then
    echo "指标 $1 同时包含数值与 unavailable，拒绝汇总" >&2
    return 1
  fi
  if [[ "$has_unavailable" -eq 1 ]]; then
    echo "benchmark.$1.median=unavailable"
    echo "benchmark.$1.p95=unavailable"
    echo "benchmark.$1.max=unavailable"
    return 0
  fi
  if [[ "$has_numeric" -eq 0 ]]; then
    echo "指标 $1 没有可汇总的样本" >&2
    return 1
  fi
  echo "benchmark.$1.median=$(metric_median "$values_file")"
  echo "benchmark.$1.p95=$(metric_p95 "$values_file")"
  echo "benchmark.$1.max=$(metric_max "$values_file")"
}

# 校验持续背压样本的构建模式、完成状态与临时目录清理结果
#
# @param log_file 样本日志路径
# @throws 构建被跳过、未完成或清理失败时返回非零状态
validate_backpressure_log() {
  local log_file="$1"
  local build_profile status_value cleanup_value background_records_value
  if ! build_profile="$(extract_metric "$log_file" "benchmark.backpressure.build_profile")"; then
    echo "持续背压基准缺少构建模式，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$build_profile" != "release" ]]; then
    echo "持续背压基准必须使用 release 构建，实际为 $build_profile" >&2
    return 1
  fi
  if ! status_value="$(extract_metric "$log_file" "benchmark.backpressure.status")"; then
    echo "持续背压基准缺少完成状态，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$status_value" == "skipped" ]]; then
    echo "持续背压基准被跳过，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$status_value" != "completed" ]]; then
    echo "持续背压基准未完成，实际状态为 $status_value" >&2
    return 1
  fi
  if ! cleanup_value="$(extract_metric "$log_file" "benchmark.backpressure.cleanup")"; then
    echo "持续背压基准缺少临时目录清理状态，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$cleanup_value" != "ok" ]]; then
    echo "持续背压基准临时目录清理失败，实际状态为 $cleanup_value" >&2
    return 1
  fi
  if ! background_records_value="$(extract_metric "$log_file" "benchmark.backpressure.background_records")"; then
    echo "持续背压基准缺少背景记录数量，拒绝按通过处理" >&2
    return 1
  fi
  if [[ ! "$background_records_value" =~ ^[0-9]+$ || "$background_records_value" -ne 10000 ]]; then
    echo "持续背压基准背景记录数量必须为 10000，实际为 $background_records_value" >&2
    return 1
  fi
}

# 校验真实图片缩略图基准的构建模式、完成状态与临时目录清理结果
#
# @param log_file 样本日志路径
# @throws 构建被跳过、未完成或清理失败时返回非零状态
validate_thumbnail_log() {
  local log_file="$1"
  local build_profile status_value cleanup_value
  if ! build_profile="$(extract_metric "$log_file" "benchmark.thumbnail.build_profile")"; then
    echo "真实图片缩略图基准缺少构建模式，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$build_profile" != "release" ]]; then
    echo "真实图片缩略图基准必须使用 release 构建，实际为 $build_profile" >&2
    return 1
  fi
  if ! status_value="$(extract_metric "$log_file" "benchmark.thumbnail.status")"; then
    echo "真实图片缩略图基准缺少完成状态，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$status_value" != "completed" ]]; then
    echo "真实图片缩略图基准未完成，实际状态为 $status_value" >&2
    return 1
  fi
  if ! cleanup_value="$(extract_metric "$log_file" "benchmark.thumbnail.cleanup")"; then
    echo "真实图片缩略图基准缺少临时目录清理状态，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$cleanup_value" != "ok" ]]; then
    echo "真实图片缩略图基准临时目录清理失败，实际为 $cleanup_value" >&2
    return 1
  fi
}

# 校验原生窗口采样日志的完成状态、真实窗口激活与滚动帧数量
#
# @param log_file 原生窗口采样标准输出日志
# @param expected_scroll_steps 期望的滚动帧数量
# @throws 状态失败、窗口未激活、空闲未隐藏或滚动帧数量不符时返回非零状态
validate_native_benchmark_log() {
  local log_file="$1"
  local expected_scroll_steps="$2"
  local status_value window_active idle_hidden scroll_count error_code
  if ! status_value="$(extract_metric "$log_file" "benchmark.native.status")"; then
    echo "原生窗口采样缺少完成状态，拒绝按通过处理" >&2
    return 1
  fi
  if [[ "$status_value" != "completed" ]]; then
    error_code="$(extract_metric "$log_file" "benchmark.native.error_code" || true)"
    echo "原生窗口采样未完成，状态为 ${status_value}，错误码为 ${error_code:-unknown}；真实窗口采样需要可交互的 macOS 桌面会话" >&2
    return 1
  fi
  if ! window_active="$(extract_metric "$log_file" "benchmark.native.window_active")"; then
    echo "原生窗口采样缺少窗口激活状态" >&2
    return 1
  fi
  if [[ "$window_active" != "true" ]]; then
    echo "原生窗口采样未观察到真实窗口激活，实际为 $window_active" >&2
    return 1
  fi
  if ! idle_hidden="$(extract_metric "$log_file" "benchmark.native.idle_window_hidden")"; then
    echo "原生窗口采样缺少空闲隐藏状态" >&2
    return 1
  fi
  if [[ "$idle_hidden" != "true" ]]; then
    echo "原生窗口采样在空闲阶段前没有隐藏窗口，实际为 $idle_hidden" >&2
    return 1
  fi
  if ! scroll_count="$(extract_metric "$log_file" "benchmark.native.scroll_frames_count")"; then
    echo "原生窗口采样缺少滚动帧数量" >&2
    return 1
  fi
  if [[ "$scroll_count" != "$expected_scroll_steps" ]]; then
    echo "原生窗口采样滚动帧数量不符，期望 ${expected_scroll_steps}，实际 $scroll_count" >&2
    return 1
  fi
}

# 生成供 LaunchServices 激活的最小 macOS 应用包
#
# 裸可执行文件在后台自动化会话中可能无法成为前台应用，包装为应用包后由系统激活真实窗口
#
# @param bundle 应用包目录
# @param binary 原生常驻可执行文件路径
# @param pid_file 启动后写入进程标识的文件
# @param bundle_id 应用包标识
write_native_benchmark_bundle() {
  local bundle="$1"
  local binary="$2"
  local pid_file="$3"
  local bundle_id="$4"
  mkdir -p "$bundle/Contents/MacOS"
  cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>LumaClipNativeBenchmark</string>
  <key>CFBundleDisplayName</key><string>LumaClipNativeBenchmark</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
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
printf '%s\n' "\$\$" > "$pid_file"
exec "$binary" --native-benchmark
EOF
  chmod +x "$bundle/Contents/MacOS/LumaClipNativeBenchmark"
}

# 在 macOS 交互式桌面通过 LaunchServices 运行一个原生窗口采样样本
#
# @param binary 原生常驻可执行文件路径
# @param sample 样本序号
# @return 采样、空闲资源读取与结果校验全部成功时返回零
measure_native_benchmark_sample() {
  local binary="$1"
  local sample="$2"
  local bundle="$work_dir/native-$sample.app"
  local pid_file="$work_dir/native-$sample.pid"
  local out_log="$work_dir/native-$sample.out.log"
  local err_log="$work_dir/native-$sample.err.log"
  local history_file="$work_dir/native-$sample.history"
  local open_pid="" pid="" resources="" rss="" threads="" attempt=0
  local render_value presented_value window_width window_height scroll_p50 scroll_p95 scroll_max scroll_min
  write_native_benchmark_bundle "$bundle" "$binary" "$pid_file" "com.lumaclip.benchmark.$$.$sample"
  open -W -n \
    --env LUMACLIP_HISTORY="$history_file" \
    --env LUMACLIP_NATIVE_BENCHMARK_RECORDS="$native_records" \
    --env LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS="$native_scroll_steps" \
    --env LUMACLIP_NATIVE_BENCHMARK_IDLE_MS="$native_idle_ms" \
    --stdout "$out_log" --stderr "$err_log" \
    "$bundle" &
  open_pid=$!
  active_pid="$open_pid"
  for ((attempt = 0; attempt < 800; attempt++)); do
    if [[ -z "$rss" && -f "$out_log" ]] && grep -q '^benchmark.native.idle_ready=1$' "$out_log"; then
      if [[ -s "$pid_file" ]]; then
        pid="$(cat "$pid_file")"
        active_native_pid="$pid"
        if resources="$(read_process_resources "$pid")"; then
          rss="${resources%%$'\n'*}"
          threads="${resources#*$'\n'}"
        fi
      fi
    fi
    if ! kill -0 "$open_pid" 2>/dev/null; then
      break
    fi
    sleep 0.05
  done
  if kill -0 "$open_pid" 2>/dev/null; then
    kill "$open_pid" 2>/dev/null || true
    wait "$open_pid" 2>/dev/null || true
    if [[ -n "$active_native_pid" ]]; then
      kill "$active_native_pid" 2>/dev/null || true
      active_native_pid=""
    fi
    active_pid=""
    cat "$out_log" >&2 2>/dev/null || true
    cat "$err_log" >&2 2>/dev/null || true
    echo "原生窗口采样在限定时间内没有结束，已终止采样进程" >&2
    return 1
  fi
  wait "$open_pid" 2>/dev/null || true
  active_pid=""
  active_native_pid=""
  if ! validate_native_benchmark_log "$out_log" "$native_scroll_steps"; then
    cat "$out_log" >&2 2>/dev/null || true
    cat "$err_log" >&2 2>/dev/null || true
    return 1
  fi
  if [[ -z "$rss" || -z "$threads" ]]; then
    cat "$out_log" >&2
    cat "$err_log" >&2
    echo "原生窗口采样没有在空闲窗口内读取到进程 RSS 与线程数；可增大 LUMACLIP_NATIVE_BENCHMARK_IDLE_MS" >&2
    return 1
  fi
  render_value="$(extract_metric "$out_log" "benchmark.native.first_frame_render_ms")"
  presented_value="$(extract_metric "$out_log" "benchmark.native.first_frame_presented_ms")"
  window_width="$(extract_metric "$out_log" "benchmark.native.window_width_px")"
  window_height="$(extract_metric "$out_log" "benchmark.native.window_height_px")"
  scroll_p50="$(extract_metric "$out_log" "benchmark.native.scroll_frames_p50_ms")"
  scroll_p95="$(extract_metric "$out_log" "benchmark.native.scroll_frames_p95_ms")"
  scroll_max="$(extract_metric "$out_log" "benchmark.native.scroll_frames_max_ms")"
  scroll_min="$(extract_metric "$out_log" "benchmark.native.scroll_frames_min_ms")"
  record_metric "native_first_frame_render_ms" "$render_value"
  record_metric "native_first_frame_presented_ms" "$presented_value"
  record_metric "native_scroll_frames_p50_ms" "$scroll_p50"
  record_metric "native_scroll_frames_p95_ms" "$scroll_p95"
  record_metric "native_scroll_frames_max_ms" "$scroll_max"
  record_metric "native_scroll_frames_min_ms" "$scroll_min"
  record_metric "native_idle_rss_kib" "$rss"
  record_metric "native_idle_threads" "$threads"
  echo "benchmark.native.sample.$sample.first_frame_render_ms=$render_value"
  echo "benchmark.native.sample.$sample.first_frame_presented_ms=$presented_value"
  echo "benchmark.native.sample.$sample.window_width_px=$window_width"
  echo "benchmark.native.sample.$sample.window_height_px=$window_height"
  echo "benchmark.native.sample.$sample.scroll_frames_count=$native_scroll_steps"
  echo "benchmark.native.sample.$sample.scroll_frames_p50_ms=$scroll_p50"
  echo "benchmark.native.sample.$sample.scroll_frames_p95_ms=$scroll_p95"
  echo "benchmark.native.sample.$sample.scroll_frames_max_ms=$scroll_max"
  echo "benchmark.native.sample.$sample.scroll_frames_min_ms=$scroll_min"
  echo "benchmark.native.sample.$sample.idle_rss_kib=$rss"
  echo "benchmark.native.sample.$sample.idle_threads=$threads"
}

# 提取并记录单个持续背压样本的数值指标
#
# @param log_file 样本日志路径
# @param sample 样本序号
# @param metric 测试输出的指标名称
# @throws 指标缺失时返回非零状态
record_backpressure_metric() {
  local log_file="$1"
  local sample="$2"
  local metric="$3"
  local value
  if ! value="$(extract_metric "$log_file" "benchmark.backpressure.$metric")"; then
    echo "持续背压基准样本 $sample 缺少指标 $metric" >&2
    return 1
  fi
  record_metric "backpressure.$metric" "$value"
  echo "benchmark.backpressure.sample.$sample.$metric=$value"
}

# 读取进程常驻内存和线程数
#
# @param pid 进程标识
# @return 第一行为 KiB 单位的 RSS，第二行为线程数
# @throws 进程退出或系统工具无法采样时返回非零状态
read_process_resources() {
  local pid="$1"
  local rss threads system_name
  rss="$(ps -o rss= -p "$pid" | awk 'NR == 1 { gsub(/[[:space:]]/, "", $1); print $1 }')"
  system_name="$(uname -s)"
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

# 启动无图形依赖的常驻入口并在空闲等待后采样资源
#
# @param binary 常驻入口路径
# @param sample 样本序号
# @return 采样成功时返回零
measure_idle_resources() {
  local binary="$1"
  local sample="$2"
  local fifo="$work_dir/idle-$sample.fifo"
  local log_file="$work_dir/idle-$sample.log"
  local history_file="$work_dir/idle-$sample.history"
  local pid resources rss threads attempt

  mkfifo "$fifo"
  LUMACLIP_HISTORY="$history_file" "$binary" <"$fifo" >"$log_file" 2>&1 &
  pid=$!
  active_pid="$pid"
  exec 3>"$fifo"
  printf 'hotkey\nescape\n' >&3
  sleep "$idle_wait_seconds"
  if ! kill -0 "$pid" 2>/dev/null; then
    cat "$log_file" >&2
    exec 3>&-
    wait "$pid" || true
    active_pid=""
    return 1
  fi
  if ! resources="$(read_process_resources "$pid")"; then
    cat "$log_file" >&2
    exec 3>&-
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    active_pid=""
    return 1
  fi
  rss="${resources%%$'\n'*}"
  threads="${resources#*$'\n'}"
  record_metric "idle_rss_kib" "$rss"
  record_metric "idle_threads" "$threads"
  echo "benchmark.idle_rss_kib=$rss"
  echo "benchmark.idle_threads=$threads"

  printf 'quit\n' >&3 2>/dev/null || true
  exec 3>&-
  for ((attempt = 0; attempt < 50; attempt++)); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
  fi
  wait "$pid" 2>/dev/null || true
  active_pid=""
}

cd "$repo_root"
rustc_version="$("$rustc_cmd" --version)"
echo "benchmark.system=$(uname -s)-$(uname -m)"
echo "benchmark.rustc=$rustc_version"
echo "benchmark.profile=$profile"
echo "benchmark.capture_profile=release"
echo "benchmark.backpressure_profile=release"
echo "benchmark.thumbnail_profile=release"
echo "benchmark.fixture_count=10000"
echo "benchmark.samples=$sample_count"
echo "benchmark.idle_wait_seconds=$idle_wait_seconds"
echo "benchmark.native_records=$native_records"
echo "benchmark.native_scroll_steps=$native_scroll_steps"
echo "benchmark.native_idle_ms=$native_idle_ms"

# 先编译测试和常驻入口，避免把首次构建时间混入样本指标
cargo_run test -p lumaclip-application \
  history::tests::search_handles_10k_deterministic_fixture \
  --no-run --locked $profile_flag >/dev/null
cargo_run test -p lumaclip-gpui-shell \
  --test performance_smoke --no-run --locked $profile_flag >/dev/null
cargo_run build -p lumaclip-gpui-shell \
  --bin lumaclip --locked $profile_flag >/dev/null
# 完整捕获链路基准固定使用 release 目标，避免 debug 下的 10,000 条背景准备过慢
cargo_run test -p lumaclip-application \
  --test capture_latency_benchmark --release --locked --no-run >/dev/null
# 生产异步常驻宿主基准固定使用 release 目标，避免 debug 下的 10,000 条背景准备过慢
cargo_run test -p lumaclip-gpui-shell \
  --test async_host_benchmark --release --locked --no-run >/dev/null
# 持续大对象背压基准固定使用 release 目标，避免 debug 构建跳过基准
cargo_run test -p lumaclip-gpui-shell \
  --test async_host_backpressure --release --locked --no-run >/dev/null
# 真实图片缩略图基准固定使用 release 目标，避免 debug 构建跳过基准
cargo_run test -p lumaclip-application \
  --test thumbnail_benchmark --release --locked --no-run >/dev/null
if [[ "$system_name" == "Darwin" ]]; then
  # 原生窗口采样固定使用 release 目标，并由 LaunchServices 激活真实应用窗口
  cargo_run build --release -p lumaclip-gpui-shell \
    --bin lumaclip-native --all-features --locked >/dev/null
fi

capture_log="$work_dir/capture.log"
if ! env CARGO_TARGET_DIR="$target_dir" \
  LUMACLIP_BENCHMARK_SAMPLES="$sample_count" \
  LUMACLIP_BENCHMARK_RUSTC="$rustc_version" \
  "$cargo_cmd" test -p lumaclip-application \
  --test capture_latency_benchmark --release --locked -- --nocapture \
  >"$capture_log" 2>&1; then
  cat "$capture_log" >&2
  exit 1
fi
if ! awk '/^benchmark\.capture\.status=completed$/ { found = 1 } END { exit(found ? 0 : 1) }' \
  "$capture_log"; then
  cat "$capture_log" >&2
  echo "完整捕获链路基准未完成，拒绝按通过处理" >&2
  exit 1
fi
awk '/^benchmark\.capture\./ { print }' "$capture_log"

async_host_log="$work_dir/async-host.log"
if ! env CARGO_TARGET_DIR="$target_dir" \
  LUMACLIP_BENCHMARK_SAMPLES="$sample_count" \
  LUMACLIP_BENCHMARK_RUSTC="$rustc_version" \
  "$cargo_cmd" test -p lumaclip-gpui-shell \
  --test async_host_benchmark --release --locked -- --nocapture \
  >"$async_host_log" 2>&1; then
  cat "$async_host_log" >&2
  exit 1
fi
if ! awk '/^benchmark\.async_host\.status=completed$/ { found = 1 } END { exit(found ? 0 : 1) }' \
  "$async_host_log"; then
  cat "$async_host_log" >&2
  echo "生产异步常驻宿主端到端基准未完成，拒绝按通过处理" >&2
  exit 1
fi
awk '/^benchmark\.async_host\./ { print }' "$async_host_log"

thumbnail_log="$work_dir/thumbnail.log"
if ! env CARGO_TARGET_DIR="$target_dir" \
  LUMACLIP_BENCHMARK_SAMPLES="$sample_count" \
  LUMACLIP_BENCHMARK_RUSTC="$rustc_version" \
  "$cargo_cmd" test -p lumaclip-application \
  --test thumbnail_benchmark --release --locked -- --nocapture \
  >"$thumbnail_log" 2>&1; then
  cat "$thumbnail_log" >&2
  exit 1
fi
if ! validate_thumbnail_log "$thumbnail_log"; then
  cat "$thumbnail_log" >&2
  exit 1
fi
awk '/^benchmark\.thumbnail\./ { print }' "$thumbnail_log"

for ((sample = 1; sample <= sample_count; sample++)); do
  backpressure_log="$work_dir/backpressure-$sample.log"
  if ! env CARGO_TARGET_DIR="$target_dir" RUSTC="$rustc_cmd" \
    "$cargo_cmd" test -p lumaclip-gpui-shell \
    --test async_host_backpressure \
    async_host_sustained_backpressure_benchmark \
    --release --locked -- --exact --nocapture \
    >"$backpressure_log" 2>&1; then
    cat "$backpressure_log" >&2
    exit 1
  fi
  if ! validate_backpressure_log "$backpressure_log"; then
    cat "$backpressure_log" >&2
    exit 1
  fi
  batches_value="$(extract_metric "$backpressure_log" "benchmark.backpressure.batches")"
  object_bytes_value="$(extract_metric "$backpressure_log" "benchmark.backpressure.object_bytes")"
  backpressure_cap_note_value="$(extract_metric "$backpressure_log" "benchmark.backpressure.backpressure_cap_note")"
  echo "benchmark.backpressure.sample.$sample.batches=$batches_value"
  echo "benchmark.backpressure.sample.$sample.object_bytes=$object_bytes_value"
  echo "benchmark.backpressure.sample.$sample.backpressure_cap_note=$backpressure_cap_note_value"
  record_backpressure_metric "$backpressure_log" "$sample" "elapsed_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_mib"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_initial_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_at_background_ready_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_at_worker_backpressure_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_at_queue_saturation_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "peak_rss_after_commits_bytes"
  record_backpressure_metric "$backpressure_log" "$sample" "background_records"
  record_backpressure_metric "$backpressure_log" "$sample" "backpressure_cap"
  record_backpressure_metric "$backpressure_log" "$sample" "worker_stall_before_ticks"
  record_backpressure_metric "$backpressure_log" "$sample" "observer_max_poll_gap_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "ui_tick_count"
  record_backpressure_metric "$backpressure_log" "$sample" "ui_tick_p50_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "ui_tick_p95_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "ui_tick_max_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "heartbeat_count"
  record_backpressure_metric "$backpressure_log" "$sample" "heartbeat_p50_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "heartbeat_p95_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "heartbeat_max_ms"
  record_backpressure_metric "$backpressure_log" "$sample" "heartbeat_unaccounted"
  record_backpressure_metric "$backpressure_log" "$sample" "final_history_revision"
  record_backpressure_metric "$backpressure_log" "$sample" "delivered_records"
  record_backpressure_metric "$backpressure_log" "$sample" "verified_search_queries"
done

resident_binary="$target_dir/$profile_dir/lumaclip"
for ((sample = 1; sample <= sample_count; sample++)); do
  echo "benchmark.sample=$sample"

  search_log="$work_dir/search-$sample.log"
  if ! cargo_run test -p lumaclip-application \
    history::tests::search_handles_10k_deterministic_fixture \
    --locked $profile_flag -- --nocapture >"$search_log" 2>&1; then
    cat "$search_log" >&2
    exit 1
  fi
  search_value="$(extract_metric "$search_log" "test.search_10k_ms")"
  search_warm_value="$(extract_metric "$search_log" "test.search_10k_warm_ms")"
  record_metric "search_10k_ms" "$search_value"
  record_metric "search_10k_warm_ms" "$search_warm_value"
  echo "benchmark.search_10k_ms=$search_value"
  echo "benchmark.search_10k_warm_ms=$search_warm_value"

  shell_log="$work_dir/shell-$sample.log"
  if ! cargo_run test -p lumaclip-gpui-shell \
    --test performance_smoke --locked $profile_flag -- --nocapture >"$shell_log" 2>&1; then
    cat "$shell_log" >&2
    exit 1
  fi
  cold_start="$(extract_metric "$shell_log" "benchmark.cold_start_ms")"
  hotkey_state="$(extract_metric "$shell_log" "benchmark.hotkey_to_first_frame_state_ms")"
  scroll_state="$(extract_metric "$shell_log" "benchmark.scroll_state_updates_ms")"
  record_metric "cold_start_ms" "$cold_start"
  record_metric "hotkey_to_first_frame_state_ms" "$hotkey_state"
  record_metric "scroll_state_updates_ms" "$scroll_state"
  echo "benchmark.cold_start_ms=$cold_start"
  echo "benchmark.hotkey_to_first_frame_state_ms=$hotkey_state"
  echo "benchmark.scroll_state_updates_ms=$scroll_state"

  measure_idle_resources "$resident_binary" "$sample"
done

if [[ "$system_name" == "Darwin" ]]; then
  native_binary="$target_dir/release/lumaclip-native"
  for ((sample = 1; sample <= sample_count; sample++)); do
    echo "benchmark.native.sample=$sample"
    if ! measure_native_benchmark_sample "$native_binary" "$sample"; then
      exit 1
    fi
  done
else
  echo "benchmark.native.status=skipped"
  echo "benchmark.native.skipped_reason=requires-macos-interactive-desktop"
fi

print_summary "search_10k_ms"
print_summary "search_10k_warm_ms"
print_summary "cold_start_ms"
print_summary "hotkey_to_first_frame_state_ms"
print_summary "scroll_state_updates_ms"
print_summary "idle_rss_kib"
print_summary "idle_threads"
print_summary "backpressure.background_records"
print_summary "backpressure.elapsed_ms"
print_summary "backpressure.peak_rss_mib"
print_summary "backpressure.peak_rss_bytes"
print_summary "backpressure.peak_rss_initial_bytes"
print_summary "backpressure.peak_rss_at_background_ready_bytes"
print_summary "backpressure.peak_rss_at_worker_backpressure_bytes"
print_summary "backpressure.peak_rss_at_queue_saturation_bytes"
print_summary "backpressure.peak_rss_after_commits_bytes"
print_summary "backpressure.backpressure_cap"
print_summary "backpressure.worker_stall_before_ticks"
print_summary "backpressure.observer_max_poll_gap_ms"
print_summary "backpressure.ui_tick_p50_ms"
print_summary "backpressure.ui_tick_p95_ms"
print_summary "backpressure.ui_tick_max_ms"
print_summary "backpressure.heartbeat_p50_ms"
print_summary "backpressure.heartbeat_p95_ms"
print_summary "backpressure.heartbeat_max_ms"
print_summary "backpressure.heartbeat_unaccounted"
if [[ "$system_name" == "Darwin" ]]; then
  print_summary "native_first_frame_render_ms"
  print_summary "native_first_frame_presented_ms"
  print_summary "native_scroll_frames_p50_ms"
  print_summary "native_scroll_frames_p95_ms"
  print_summary "native_scroll_frames_max_ms"
  print_summary "native_scroll_frames_min_ms"
  print_summary "native_idle_rss_kib"
  print_summary "native_idle_threads"
  native_scope="-plus-native-macos-first-frame-scroll-idle-process"
  native_note="真实图片缩略图基准以 4096×4096 PNG 驱动真实 AsyncThumbnailStore 的后台解码、缩放、PNG 编码与缓存命中；原生窗口采样在 macOS 交互式桌面通过 LaunchServices 运行 release lumaclip-native，覆盖热键到首帧 render 进入、下一帧回调确认呈现的上界、连续 ArrowDown 滚动帧与窗口隐藏后的空闲 RSS 和线程数，其中呈现与滚动耗时包含等待下一帧信号的间隔，属于保守上界；"
else
  native_scope="-native-window-sampling-skipped-requires-macos-desktop"
  native_note="真实图片缩略图基准以 4096×4096 PNG 驱动真实 AsyncThumbnailStore 的后台解码、缩放、PNG 编码与缓存命中；原生窗口采样只在 macOS 交互式桌面执行，本平台输出 skipped 并留给对应平台 runner 补充；"
fi
echo "benchmark.scope=application-service-and-gpui-shell-state-plus-resident-cli-process-resources-plus-persistent-sqlite-capture-chain-plus-async-resident-host-plus-sustained-backpressure-plus-real-thumbnail-generation${native_scope}"
echo "benchmark.note=完整捕获链路覆盖真实 ApplicationService 与 PersistentHistory 临时 SQLite，异步宿主基准覆盖真实 ClipboardIoWorker、CaptureStorageActor、AsyncResidentHost 与 ShellProjection 的 10,000 条背景和 16 MiB 文本对象，持续背压基准覆盖 fake 平台端口下 10,000 条背景历史叠加默认 10×16 MiB 连续捕获、峰值 RSS、宿主 tick 与心跳，三项均在 release 构建下运行；backpressure_cap 为宿主暂停 tick 饱和窗口的累计轮询计数，不是实时队列占用；${native_note}其余基准仍不包含真实平台端口、真实 GPU 合成耗时分解、真实桌面下 10,000 条背景叠加持续写入或平台权限路径，这些指标需要在对应目标系统发布 runner 上补充测量。"
