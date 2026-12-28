#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
dist_dir="${LUMACLIP_DIST_DIR:-$repo_root/dist}"
version="${LUMACLIP_VERSION:-$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$repo_root/crates/gpui-shell/Cargo.toml" | head -n 1)}"
os_name="${LUMACLIP_OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
arch_name="${LUMACLIP_ARCH:-$(uname -m)}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-package.XXXXXX")"
dmg_stage_dir=""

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

# /**
#  * 为发布产物生成只记录文件名的 SHA256 校验文件
#  *
#  * @param artifact_path 发布产物完整路径
#  * @return 写入成功时返回零
#  */
write_checksum() {
  local artifact_path="$1"
  local artifact_dir artifact_name
  artifact_dir="$(dirname "$artifact_path")"
  artifact_name="$(basename "$artifact_path")"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$artifact_dir" && sha256sum "$artifact_name" > "$artifact_name.sha256")
  else
    (cd "$artifact_dir" && shasum -a 256 "$artifact_name" > "$artifact_name.sha256")
  fi
}

cleanup() {
  rm -rf "$stage_dir"
  if [[ -n "$dmg_stage_dir" ]]; then
    rm -rf "$dmg_stage_dir"
  fi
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

if [[ "$os_name" == "darwin" || "$os_name" == "macos" ]]; then
  if [[ ! "$version" =~ ^[0-9A-Za-z][0-9A-Za-z._+-]*$ ]]; then
    fail_package "版本包含不适合 Info.plist 的字符：$version"
  fi
  for required_cmd in codesign ditto hdiutil plutil; do
    command -v "$required_cmd" >/dev/null 2>&1 || fail_package "缺少 macOS 打包命令：$required_cmd"
  done
fi

cd "$repo_root"
cargo build --release --workspace --all-features --locked

main_binary="$target_dir/release/lumaclip-native"
if [[ ! -f "$main_binary" ]]; then
  echo "没有找到 LumaClip 可执行文件；请先提供 lumaclip-native binary target。" >&2
  exit 2
fi

mkdir -p "$dist_dir"

if [[ "$os_name" == "darwin" || "$os_name" == "macos" ]]; then
  helper_binary="$target_dir/release/lumaclip-macos-pasteboard-helper"
  if [[ ! -f "$helper_binary" ]]; then
    echo "没有找到 macOS pasteboard helper 可执行文件；请先构建 lumaclip-macos-pasteboard-helper。" >&2
    exit 2
  fi

  app_dir="$stage_dir/LumaClip.app"
  macos_dir="$app_dir/Contents/MacOS"
  resources_dir="$app_dir/Contents/Resources"
  mkdir -p "$macos_dir" "$resources_dir"

  cp "$main_binary" "$macos_dir/lumaclip-native"
  cp "$helper_binary" "$macos_dir/lumaclip-macos-pasteboard-helper"
  chmod +x "$macos_dir/lumaclip-native" "$macos_dir/lumaclip-macos-pasteboard-helper"

  bash "$repo_root/packaging/macos/generate-icon.sh" "$resources_dir/AppIcon.icns"

  plist_template="$repo_root/packaging/macos/Info.plist.in"
  [[ -f "$plist_template" ]] || fail_package "缺少 Info.plist 模板：$plist_template"
  sed "s/@VERSION@/$version/g" "$plist_template" > "$app_dir/Contents/Info.plist"
  plutil -lint "$app_dir/Contents/Info.plist" >/dev/null

  codesign --force --deep --sign - "$app_dir"
  codesign --verify --deep --strict "$app_dir"

  # 在线更新载荷：仅包含签名后的 LumaClip.app
  app_archive="$dist_dir/lumaclip-${version}-darwin-${arch_name}-app.tar.gz"
  rm -f "$app_archive" "$app_archive.sha256"
  tar -C "$stage_dir" -czf "$app_archive" LumaClip.app
  write_checksum "$app_archive"

  # 首次安装载体：压缩只读 UDZO DMG
  dmg_stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-dmg.XXXXXX")"
  ditto "$app_dir" "$dmg_stage_dir/LumaClip.app"
  ln -s /Applications "$dmg_stage_dir/Applications"
  cp "$repo_root/LICENSE" "$repo_root/README.md" "$dmg_stage_dir/"

  dmg_path="$dist_dir/lumaclip-${version}-darwin-${arch_name}.dmg"
  rm -f "$dmg_path" "$dmg_path.sha256"
  hdiutil create -volname "LumaClip" -srcfolder "$dmg_stage_dir" -ov -format UDZO "$dmg_path" >/dev/null
  write_checksum "$dmg_path"

  echo "$dmg_path"
  echo "$app_archive"
  exit 0
fi

# Linux 便携 tar.gz 分发与更新归档
mkdir -p "$stage_dir/bin" "$stage_dir/docs" "$stage_dir/share/applications"
cp "$main_binary" "$stage_dir/bin/lumaclip-native"
chmod +x "$stage_dir/bin/lumaclip-native"
cp "$repo_root/README.md" "$repo_root/LICENSE" "$stage_dir/"
cp "$repo_root/docs/release.md" \
  "$repo_root/docs/platform-capabilities.md" \
  "$repo_root/docs/performance-benchmark.md" \
  "$stage_dir/docs/"
cp "$repo_root/scripts/release/install.sh" \
  "$repo_root/scripts/release/start.sh" \
  "$repo_root/scripts/release/uninstall.sh" \
  "$stage_dir/"
chmod +x "$stage_dir/install.sh" "$stage_dir/start.sh" "$stage_dir/uninstall.sh"
cp "$repo_root/packaging/linux/org.lumaclip.LumaClip.desktop" "$stage_dir/share/applications/"

archive="$dist_dir/lumaclip-${version}-${os_name}-${arch_name}.tar.gz"
rm -f "$archive" "$archive.sha256"
tar -C "$stage_dir" -czf "$archive" .
write_checksum "$archive"
echo "$archive"
