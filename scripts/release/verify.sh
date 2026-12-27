#!/usr/bin/env bash
set -euo pipefail

archive="${1:-}"
expected_os="${2:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
stage_dir=""
mount_dir=""

# /**
#  * 清理临时解压目录并在退出前卸载只读挂载的 DMG
#  *
#  * @return 不返回
#  */
cleanup() {
  if [[ -n "$mount_dir" && -d "$mount_dir" ]]; then
    hdiutil detach "$mount_dir" -quiet 2>/dev/null || hdiutil detach "$mount_dir" -force -quiet 2>/dev/null || true
  fi
  if [[ -n "$stage_dir" && -d "$stage_dir" ]]; then
    rm -rf "$stage_dir"
  fi
}
trap cleanup EXIT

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

# /**
#  * 校验归档对应的同名 SHA256 文件
#  *
#  * @param target_archive 发布产物路径
#  * @return 校验通过时返回零
#  */
verify_checksum() {
  local target_archive="$1"
  local target_dir target_name checksum_file expected_hash actual_hash
  target_dir="$(cd "$(dirname "$target_archive")" && pwd)"
  target_name="$(basename "$target_archive")"
  checksum_file="$target_archive.sha256"
  if [[ ! -f "$checksum_file" ]]; then
    echo "缺少 SHA256 校验文件：$checksum_file" >&2
    exit 1
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$target_dir" && sha256sum -c "$target_name.sha256")
  else
    expected_hash="$(awk 'NR == 1 { print $1 }' "$checksum_file")"
    actual_hash="$(shasum -a 256 "$target_archive" | awk '{ print $1 }')"
    [[ "$expected_hash" =~ ^[[:xdigit:]]{64}$ && "$expected_hash" == "$actual_hash" ]] || {
      echo "SHA256 校验失败：$target_archive" >&2
      exit 1
    }
  fi
}

# /**
#  * 拒绝目录树中任何残余旧许可文件
#  *
#  * @param root_dir 待扫描的根目录
#  * @param source_archive 关联的发布产物路径
#  * @return 不存在旧许可文件时返回零
#  */
reject_legacy_licenses() {
  local root_dir="$1"
  local source_archive="$2"
  local legacy_name found
  for legacy_name in LICENSE-APACHE LICENSE-MIT; do
    found="$(find "$root_dir" -name "$legacy_name" -print -quit)"
    if [[ -n "$found" ]]; then
      echo "发布产物不应包含旧许可文件 ${legacy_name}：$source_archive" >&2
      exit 1
    fi
  done
}

# /**
#  * 校验 macOS LumaClip.app 包结构、Info.plist、图标、双二进制与签名
#  *
#  * @param app_path LumaClip.app 路径
#  * @param source_archive 关联的发布产物路径
#  * @return 校验通过时输出版本行并返回零
#  */
verify_macos_app_bundle() {
  local app_path="$1"
  local source_archive="$2"
  local plist="$app_path/Contents/Info.plist"
  local bundle_id executable lsui_element icon_file icon_path
  local main_bin helper_bin version_output

  [[ -d "$app_path" ]] || {
    echo "缺少 LumaClip.app 应用包：$source_archive" >&2
    exit 1
  }
  [[ -f "$plist" ]] || {
    echo "LumaClip.app 缺少 Contents/Info.plist：$source_archive" >&2
    exit 1
  }
  plutil -lint "$plist" >/dev/null || {
    echo "LumaClip.app 的 Info.plist 格式无效：$source_archive" >&2
    exit 1
  }

  bundle_id="$(plutil -extract CFBundleIdentifier raw -o - "$plist" 2>/dev/null || true)"
  [[ "$bundle_id" == "org.lumaclip.LumaClip" ]] || {
    echo "CFBundleIdentifier 不符合约定（期望 org.lumaclip.LumaClip，实际 ${bundle_id}）：$source_archive" >&2
    exit 1
  }

  executable="$(plutil -extract CFBundleExecutable raw -o - "$plist" 2>/dev/null || true)"
  [[ "$executable" == "lumaclip-native" ]] || {
    echo "CFBundleExecutable 不符合约定（期望 lumaclip-native，实际 ${executable}）：$source_archive" >&2
    exit 1
  }

  lsui_element="$(plutil -extract LSUIElement raw -o - "$plist" 2>/dev/null || true)"
  [[ "$lsui_element" == "true" || "$lsui_element" == "1" ]] || {
    echo "LSUIElement 必须为 true（实际 ${lsui_element}）：$source_archive" >&2
    exit 1
  }

  icon_file="$(plutil -extract CFBundleIconFile raw -o - "$plist" 2>/dev/null || true)"
  [[ -n "$icon_file" ]] || {
    echo "Info.plist 缺少 CFBundleIconFile：$source_archive" >&2
    exit 1
  }
  icon_path="$app_path/Contents/Resources/$icon_file"
  if [[ ! -f "$icon_path" && "$icon_file" != *.icns ]]; then
    icon_path="$app_path/Contents/Resources/${icon_file}.icns"
  fi
  [[ -s "$icon_path" ]] || {
    echo "LumaClip.app 缺少图标资源 ${icon_file}：$source_archive" >&2
    exit 1
  }

  main_bin="$app_path/Contents/MacOS/lumaclip-native"
  helper_bin="$app_path/Contents/MacOS/lumaclip-macos-pasteboard-helper"
  [[ -f "$main_bin" && -x "$main_bin" ]] || {
    echo "LumaClip.app 缺少可执行的 Contents/MacOS/lumaclip-native：$source_archive" >&2
    exit 1
  }
  [[ -f "$helper_bin" && -x "$helper_bin" ]] || {
    echo "LumaClip.app 缺少可执行的 Contents/MacOS/lumaclip-macos-pasteboard-helper：$source_archive" >&2
    exit 1
  }

  reject_legacy_licenses "$app_path" "$source_archive"

  codesign --verify --deep --strict "$app_path" >/dev/null 2>&1 || {
    echo "LumaClip.app 代码签名校验失败：$source_archive" >&2
    exit 1
  }

  version_output="$("$main_bin" --version)"
  [[ "$version_output" == lumaclip-native\ * ]] || {
    echo "入口版本输出不符合约定：$version_output" >&2
    exit 1
  }
  printf '%s\n' "$version_output"
}

if [[ -z "$archive" || ! -f "$archive" ]]; then
  echo "用法：scripts/release/verify.sh <tar.gz|dmg|-app.tar.gz> [linux|darwin|macos]" >&2
  exit 2
fi
case "$expected_os" in
  linux|darwin|macos) ;;
  *)
    echo "不支持的发布平台：$expected_os" >&2
    exit 2
    ;;
esac

if [[ "$expected_os" == "darwin" || "$expected_os" == "macos" ]]; then
  for required_cmd in codesign hdiutil plutil; do
    command -v "$required_cmd" >/dev/null 2>&1 || {
      echo "缺少 macOS 校验命令：$required_cmd" >&2
      exit 1
    }
  done
  verify_checksum "$archive"

  if [[ "$archive" == *.dmg ]]; then
    stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-verify.XXXXXX")"
    mount_dir="$stage_dir/mount"
    mkdir -p "$mount_dir"
    hdiutil attach -nobrowse -readonly -mountpoint "$mount_dir" "$archive" >/dev/null

    [[ -L "$mount_dir/Applications" && "$(readlink "$mount_dir/Applications")" == "/Applications" ]] || {
      echo "DMG 缺少指向 /Applications 的 Applications 快捷方式：$archive" >&2
      exit 1
    }
    for required_file in LICENSE README.md; do
      [[ -f "$mount_dir/$required_file" && ! -L "$mount_dir/$required_file" ]] || {
        echo "DMG 缺少文件 ${required_file}：$archive" >&2
        exit 1
      }
    done
    reject_legacy_licenses "$mount_dir" "$archive"
    version_output="$(verify_macos_app_bundle "$mount_dir/LumaClip.app" "$archive")"
    echo "macOS DMG 校验通过：$archive ($version_output)"
    exit 0
  elif [[ "$archive" == *-app.tar.gz ]]; then
    validate_archive_members "$archive"
    stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-verify.XXXXXX")"
    tar -xzf "$archive" -C "$stage_dir"
    reject_legacy_licenses "$stage_dir" "$archive"
    version_output="$(verify_macos_app_bundle "$stage_dir/LumaClip.app" "$archive")"
    echo "macOS 更新归档校验通过：$archive ($version_output)"
    exit 0
  else
    echo "macOS 发布产物必须是 .dmg 或 -app.tar.gz（已不再使用便携 CLI .tar.gz）：$archive" >&2
    exit 2
  fi
fi

# Linux 便携 .tar.gz 校验
if [[ "$archive" != *.tar.gz ]]; then
  echo "Linux 发布归档必须是 .tar.gz：$archive" >&2
  exit 2
fi
verify_checksum "$archive"
validate_archive_members "$archive"

stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-verify.XXXXXX")"
tar -xzf "$archive" -C "$stage_dir"
binary="$stage_dir/bin/lumaclip-native"
[[ -x "$binary" ]] || {
  echo "归档缺少可执行的 bin/lumaclip-native：$archive" >&2
  exit 1
}
for required_file in README.md LICENSE docs/release.md docs/platform-capabilities.md \
  docs/performance-benchmark.md install.sh start.sh uninstall.sh; do
  [[ -f "$stage_dir/$required_file" ]] || {
    echo "归档缺少文件 ${required_file}：$archive" >&2
    exit 1
  }
done
for forbidden_file in LICENSE-APACHE LICENSE-MIT; do
  if [[ -e "$stage_dir/$forbidden_file" || -L "$stage_dir/$forbidden_file" ]]; then
    echo "归档不应包含旧许可文件 ${forbidden_file}：$archive" >&2
    exit 1
  fi
done
for executable_file in bin/lumaclip-native install.sh start.sh uninstall.sh; do
  [[ -x "$stage_dir/$executable_file" ]] || {
    echo "归档文件不可执行 ${executable_file}：$archive" >&2
    exit 1
  }
done

helper="$stage_dir/bin/lumaclip-macos-pasteboard-helper"
[[ -f "$stage_dir/share/applications/org.lumaclip.LumaClip.desktop" ]] || {
  echo "Linux 归档缺少 XDG desktop entry：$archive" >&2
  exit 1
}
if [[ -e "$helper" ]]; then
  echo "Linux 归档不应包含 macOS pasteboard helper：$archive" >&2
  exit 1
fi

version_output="$("$binary" --version)"
[[ "$version_output" == lumaclip-native\ * ]] || {
  echo "入口版本输出不符合约定：$version_output" >&2
  exit 1
}
echo "发布归档验证通过：$archive ($version_output)"
