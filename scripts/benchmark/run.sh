#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target/benchmark}"
sample_count="${LUMACLIP_BENCHMARK_SAMPLES:-1}"

cd "$repo_root"
echo "benchmark.system=$(uname -s)-$(uname -m)"
echo "benchmark.rustc=$(rustc --version)"
echo "benchmark.fixture_count=10000"
echo "benchmark.samples=$sample_count"

# 先编译测试二进制，再测运行阶段，避免把首次构建时间混入搜索指标。
CARGO_TARGET_DIR="$target_dir" cargo test -p lumaclip-application \
  history::tests::search_handles_10k_deterministic_fixture --no-run --locked >/dev/null

for ((sample = 1; sample <= sample_count; sample++)); do
  echo "benchmark.sample=$sample"
  output_file="$(mktemp "${TMPDIR:-/tmp}/lumaclip-benchmark.XXXXXX")"
  started_ns="$(date +%s%N)"
  if CARGO_TARGET_DIR="$target_dir" cargo test -p lumaclip-application \
    history::tests::search_handles_10k_deterministic_fixture --locked -- --nocapture >"$output_file" 2>&1; then
    finished_ns="$(date +%s%N)"
    elapsed_ms="$(( (finished_ns - started_ns) / 1000000 ))"
    echo "benchmark.search_10k_ms=$elapsed_ms"
    cat "$output_file"
  else
    cat "$output_file"
    rm -f "$output_file"
    exit 1
  fi
  rm -f "$output_file"
done

echo "benchmark.note=application-service seam; use a release build and platform runner for native hotkey, frame, scroll, and idle-resource measurements."
