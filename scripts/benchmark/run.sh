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

for ((sample = 1; sample <= sample_count; sample++)); do
  echo "benchmark.sample=$sample"
  CARGO_TARGET_DIR="$target_dir" cargo test -p lumaclip-application \
    history::tests::search_handles_10k_deterministic_fixture -- --nocapture
done

echo "benchmark.note=application-service seam; use a release build and platform runner for native hotkey, frame, scroll, and idle-resource measurements."
