#!/usr/bin/env bash
set -euo pipefail

archive="${1:-}"
expected_os="${2:-$(uname -s | tr '[:upper:]' '[:lower:]')}"

if [[ -z "$archive" || ! -f "$archive" ]]; then
  echo "用法：scripts/release/verify.sh <tar.gz> [linux|darwin]" >&2
  exit 2
fi
if [[ "$archive" != *.tar.gz ]]; then
  echo "Unix 发布归档必须是 .tar.gz：$archive" >&2
  exit 2
fi

archive_dir="$(cd "$(dirname "$archive")" && pwd)"
archive_name="$(basename "$archive")"
checksum_file="$archive.sha256"
if [[ ! -f "$checksum_file" ]]; then
  echo "缺少 SHA256 校验文件：$checksum_file" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$archive_dir" && sha256sum -c "$archive_name.sha256")
else
  expected_hash="$(awk 'NR == 1 { print $1 }' "$checksum_file")"
  actual_hash="$(shasum -a 256 "$archive" | awk '{ print $1 }')"
  [[ -n "$expected_hash" && "$expected_hash" == "$actual_hash" ]] || {
    echo "SHA256 校验失败：$archive" >&2
    exit 1
  }
fi

stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-verify.XXXXXX")"
cleanup() {
  rm -rf "$stage_dir"
}
trap cleanup EXIT

tar -xzf "$archive" -C "$stage_dir"
binary="$stage_dir/bin/lumaclip-native"
[[ -x "$binary" ]] || {
  echo "归档缺少可执行的 bin/lumaclip-native：$archive" >&2
  exit 1
}
for required_file in README.md LICENSE-MIT LICENSE-APACHE docs/release.md docs/platform-capabilities.md; do
  [[ -f "$stage_dir/$required_file" ]] || {
    echo "归档缺少文件 $required_file：$archive" >&2
    exit 1
  }
done

if [[ "$expected_os" == "linux" ]]; then
  [[ -f "$stage_dir/share/applications/org.lumaclip.LumaClip.desktop" ]] || {
    echo "Linux 归档缺少 XDG desktop entry：$archive" >&2
    exit 1
  }
else
  if [[ -e "$stage_dir/share/applications/org.lumaclip.LumaClip.desktop" ]]; then
    echo "非 Linux 归档不应包含 XDG desktop entry：$archive" >&2
    exit 1
  fi
fi

version_output="$($binary --version)"
[[ "$version_output" == lumaclip-native\ * ]] || {
  echo "入口版本输出不符合约定：$version_output" >&2
  exit 1
}
echo "发布归档验证通过：$archive ($version_output)"
