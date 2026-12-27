#!/usr/bin/env bash
set -euo pipefail

archive="${1:-}"
expected_os="${2:-$(uname -s | tr '[:upper:]' '[:lower:]')}"

# /**
#  * 在解压前拒绝路径穿越、链接和设备节点
#  *
#  * @param source_archive 待验证的 Unix 发布归档
#  * @return 成员类型与路径安全时返回零
#  * @throws 归档包含危险成员时退出非零状态
#  */
validate_archive_members() {
  local source_archive="$1"
  local member normalized entry_type
  if ! tar -tzf "$source_archive" >/dev/null 2>&1; then
    echo "无法读取发布归档：$source_archive" >&2
    exit 1
  fi
  while IFS= read -r member; do
    entry_type="${member:0:1}"
    case "$entry_type" in
      -|d) ;;
      *)
        echo "归档包含不支持的成员类型：$member" >&2
        exit 1
        ;;
    esac
  done < <(tar -tvzf "$source_archive")
  while IFS= read -r member; do
    normalized="${member#./}"
    [[ -z "$normalized" || "$normalized" == */ ]] && continue
    case "$normalized" in
      /*|..|../*|*/../*|*/..)
        echo "归档包含不安全路径：$member" >&2
        exit 1
        ;;
    esac
  done < <(tar -tzf "$source_archive")
}

if [[ -z "$archive" || ! -f "$archive" ]]; then
  echo "用法：scripts/release/verify.sh <tar.gz> [linux|darwin|macos]" >&2
  exit 2
fi
if [[ "$archive" != *.tar.gz ]]; then
  echo "Unix 发布归档必须是 .tar.gz：$archive" >&2
  exit 2
fi
case "$expected_os" in
  linux|darwin|macos) ;;
  *)
    echo "不支持的发布平台：$expected_os" >&2
    exit 2
    ;;
esac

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
  [[ "$expected_hash" =~ ^[[:xdigit:]]{64}$ && "$expected_hash" == "$actual_hash" ]] || {
    echo "SHA256 校验失败：$archive" >&2
    exit 1
  }
fi

validate_archive_members "$archive"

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
for required_file in README.md LICENSE docs/release.md docs/platform-capabilities.md \
  docs/performance-benchmark.md install.sh start.sh uninstall.sh; do
  [[ -f "$stage_dir/$required_file" ]] || {
    echo "归档缺少文件 $required_file：$archive" >&2
    exit 1
  }
done
for forbidden_file in LICENSE-APACHE LICENSE-MIT; do
  if [[ -e "$stage_dir/$forbidden_file" || -L "$stage_dir/$forbidden_file" ]]; then
    echo "归档不应包含旧许可文件 $forbidden_file：$archive" >&2
    exit 1
  fi
done
for executable_file in bin/lumaclip-native install.sh start.sh uninstall.sh; do
  [[ -x "$stage_dir/$executable_file" ]] || {
    echo "归档文件不可执行 $executable_file：$archive" >&2
    exit 1
  }
done

helper="$stage_dir/bin/lumaclip-macos-pasteboard-helper"
if [[ "$expected_os" == "linux" ]]; then
  [[ -f "$stage_dir/share/applications/org.lumaclip.LumaClip.desktop" ]] || {
    echo "Linux 归档缺少 XDG desktop entry：$archive" >&2
    exit 1
  }
  if [[ -e "$helper" ]]; then
    echo "Linux 归档不应包含 macOS pasteboard helper：$archive" >&2
    exit 1
  fi
else
  if [[ -e "$stage_dir/share/applications/org.lumaclip.LumaClip.desktop" ]]; then
    echo "非 Linux 归档不应包含 XDG desktop entry：$archive" >&2
    exit 1
  fi
  [[ -f "$helper" && -x "$helper" ]] || {
    echo "macOS 归档缺少可执行的 bin/lumaclip-macos-pasteboard-helper：$archive" >&2
    exit 1
  }
fi

version_output="$($binary --version)"
[[ "$version_output" == lumaclip-native\ * ]] || {
  echo "入口版本输出不符合约定：$version_output" >&2
  exit 1
}
echo "发布归档验证通过：$archive ($version_output)"
