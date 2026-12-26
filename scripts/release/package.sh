#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
dist_dir="${LUMACLIP_DIST_DIR:-$repo_root/dist}"
version="${LUMACLIP_VERSION:-$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$repo_root/crates/gpui-shell/Cargo.toml" | head -n 1)}"
os_name="${LUMACLIP_OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
arch_name="${LUMACLIP_ARCH:-$(uname -m)}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-package.XXXXXX")"

# /**
#  * 以错误信息终止打包
#  *
#  * @param message 错误信息
#  * @return 不返回
#  */
fail_package() {
  echo "LumaClip 打包失败：$1" >&2
  exit 1
}

# /**
#  * 校验会进入归档文件名的标识，避免写到指定目录之外
#  *
#  * @param label 字段名称
#  * @param value 字段值
#  * @return 文件名字段安全时返回零
#  */
validate_filename_component() {
  local label="$1"
  local value="$2"
  [[ -n "$value" ]] || fail_package "$label 不能为空"
  case "$value" in
    .|..|*/*|*\\*|*..*|*[[:space:]]*)
      fail_package "$label 包含不安全的文件名字符：$value"
      ;;
  esac
}

cleanup() {
  rm -rf "$stage_dir"
}
trap cleanup EXIT

validate_filename_component "版本" "$version"
validate_filename_component "平台" "$os_name"
validate_filename_component "架构" "$arch_name"
case "$os_name" in
  linux|darwin|macos) ;;
  *)
    fail_package "不支持的 Unix 发布平台：$os_name"
    ;;
esac

cd "$repo_root"
cargo build --release --workspace --all-features --locked

binary_paths=()
for candidate in "$target_dir/release/lumaclip-native" "$target_dir/release/lumaclip-native.exe"; do
  if [[ -f "$candidate" ]]; then
    binary_paths+=("$candidate")
  fi
done

if ((${#binary_paths[@]} == 0)); then
  echo "没有找到 LumaClip 可执行文件；请先提供 lumaclip-native binary target。" >&2
  exit 2
fi

helper_binary="$target_dir/release/lumaclip-macos-pasteboard-helper"
if [[ "$os_name" == "darwin" || "$os_name" == "macos" ]]; then
  if [[ ! -f "$helper_binary" ]]; then
    echo "没有找到 macOS pasteboard helper 可执行文件；请先构建 lumaclip-macos-pasteboard-helper。" >&2
    exit 2
  fi
fi

mkdir -p "$stage_dir/bin" "$stage_dir/docs"
for binary in "${binary_paths[@]}"; do
  cp "$binary" "$stage_dir/bin/"
done
if [[ "$os_name" == "darwin" || "$os_name" == "macos" ]]; then
  cp "$helper_binary" "$stage_dir/bin/"
  chmod +x "$stage_dir/bin/lumaclip-macos-pasteboard-helper"
fi
cp "$repo_root/README.md" "$repo_root/LICENSE-MIT" "$repo_root/LICENSE-APACHE" "$stage_dir/"
cp "$repo_root/docs/release.md" \
  "$repo_root/docs/platform-capabilities.md" \
  "$repo_root/docs/performance-benchmark.md" \
  "$stage_dir/docs/"
cp "$repo_root/scripts/release/install.sh" \
  "$repo_root/scripts/release/start.sh" \
  "$repo_root/scripts/release/uninstall.sh" \
  "$stage_dir/"
chmod +x "$stage_dir/install.sh" "$stage_dir/start.sh" "$stage_dir/uninstall.sh"
if [[ "$os_name" == "linux" ]]; then
  mkdir -p "$stage_dir/share/applications"
  cp "$repo_root/packaging/linux/org.lumaclip.LumaClip.desktop" "$stage_dir/share/applications/"
fi

mkdir -p "$dist_dir"
archive="$dist_dir/lumaclip-${version}-${os_name}-${arch_name}.tar.gz"
archive_name="$(basename "$archive")"
tar -C "$stage_dir" -czf "$archive" .
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$dist_dir" && sha256sum "$archive_name" > "$archive_name.sha256")
else
  (cd "$dist_dir" && shasum -a 256 "$archive_name" > "$archive_name.sha256")
fi
echo "$archive"
