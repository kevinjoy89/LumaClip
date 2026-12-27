#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$script_dir/installed-clipboard-smoke-clipboard.sh"
archive="${1:-}"
expected_os="${2:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
timeout_ms="${LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS:-30000}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-installed-smoke.XXXXXX")"
restore_required=false
restore_file="$stage_dir/original-clipboard.txt"
restore_command=""
smoke_pid=""
mount_dir=""

# /**
#  * 在退出前终止 smoke 子进程、卸载 DMG、恢复剪切板并删除隔离目录
#  *
#  * @return 不返回
#  */
cleanup() {
  local result=$?
  trap - EXIT INT TERM
  if [[ -n "$smoke_pid" ]] && kill -0 "$smoke_pid" 2>/dev/null; then
    kill -TERM "$smoke_pid" 2>/dev/null || true
    sleep 0.2
    kill -KILL "$smoke_pid" 2>/dev/null || true
    wait "$smoke_pid" 2>/dev/null || true
  fi
  if [[ -n "$mount_dir" && -d "$mount_dir" ]]; then
    hdiutil detach "$mount_dir" -quiet 2>/dev/null || hdiutil detach "$mount_dir" -force -quiet 2>/dev/null || true
  fi
  if [[ "$restore_required" == true ]]; then
    if [[ "$restore_command" == "pbcopy" ]]; then
      pbcopy < "$restore_file" || result=1
    elif [[ "$restore_command" == "xclip" ]]; then
      xclip -selection clipboard -in < "$restore_file" || result=1
    elif [[ "$restore_command" == "xsel" ]]; then
      xsel --clipboard --input < "$restore_file" || result=1
    fi
  fi
  rm -rf "$stage_dir"
  exit "$result"
}
trap cleanup EXIT INT TERM

# /**
#  * 输出用法并以参数错误退出
#  *
#  * @return 不返回
#  */
usage() {
  echo "用法：scripts/release/installed-clipboard-smoke.sh <tar.gz|dmg|-app.tar.gz> [linux|darwin|macos]" >&2
  exit 2
}

[[ -n "$archive" && -f "$archive" ]] || usage
[[ "$expected_os" == "linux" || "$expected_os" == "darwin" || "$expected_os" == "macos" ]] || usage
[[ "$timeout_ms" =~ ^[0-9]+$ && "$timeout_ms" -ge 1000 && "$timeout_ms" -le 300000 ]] || {
  echo "LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS 必须在 1000..=300000 范围内" >&2
  exit 2
}

test_root="$stage_dir/runtime"
install_dir="$test_root/install"
home_dir="$test_root/home"
data_dir="$test_root/data"
mkdir -p "$home_dir" "$data_dir"

bash "$script_dir/verify.sh" "$archive" "$expected_os" >/dev/null

if [[ "$expected_os" == "darwin" || "$expected_os" == "macos" ]]; then
  command -v pbpaste >/dev/null 2>&1 || { echo '找不到 pbpaste，无法保存 macOS 剪切板' >&2; exit 1; }
  command -v pbcopy >/dev/null 2>&1 || { echo '找不到 pbcopy，无法恢复 macOS 剪切板' >&2; exit 1; }
  command -v codesign >/dev/null 2>&1 || { echo '找不到 codesign，无法校验 LumaClip.app' >&2; exit 1; }
  command -v ditto >/dev/null 2>&1 || { echo '找不到 ditto，无法复制 LumaClip.app' >&2; exit 1; }

  apps_dir="$test_root/Applications"
  mkdir -p "$apps_dir"
  copied_app="$apps_dir/LumaClip.app"

  if [[ "$archive" == *.dmg ]]; then
    mount_dir="$stage_dir/mount"
    mkdir -p "$mount_dir"
    hdiutil attach -nobrowse -readonly -mountpoint "$mount_dir" "$archive" >/dev/null
    ditto "$mount_dir/LumaClip.app" "$copied_app"
    hdiutil detach "$mount_dir" -quiet 2>/dev/null || hdiutil detach "$mount_dir" -force -quiet
    mount_dir=""
  elif [[ "$archive" == *-app.tar.gz ]]; then
    extract_dir="$stage_dir/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive" -C "$extract_dir"
    ditto "$extract_dir/LumaClip.app" "$copied_app"
  else
    usage
  fi

  codesign --verify --deep --strict "$copied_app" >/dev/null
  binary="$copied_app/Contents/MacOS/lumaclip-native"
  [[ -x "$binary" ]] || { echo 'LumaClip.app 缺少 lumaclip-native 可执行文件' >&2; exit 1; }
  [[ -x "$copied_app/Contents/MacOS/lumaclip-macos-pasteboard-helper" ]] || {
    echo 'LumaClip.app 缺少 lumaclip-macos-pasteboard-helper 可执行文件' >&2
    exit 1
  }

  pbpaste > "$restore_file"
  restore_required=true
  restore_command="pbcopy"
else
  clipboard_snapshot_status=0
  linux_clipboard_snapshot "$restore_file" || clipboard_snapshot_status=$?
  case "$clipboard_snapshot_status" in
    0)
      restore_required=true
      restore_command="$LUMACLIP_CLIPBOARD_COMMAND"
      ;;
    2)
      ;;
    3)
      echo '找不到 xclip 或 xsel，无法保存 Linux 剪切板' >&2
      exit 1
      ;;
    *)
      echo '无法保存 Linux 剪切板，拒绝继续执行真实 smoke' >&2
      exit 1
      ;;
  esac

  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/install.sh" "$archive" >/dev/null
  binary="$install_dir/bin/lumaclip-native"
  [[ -x "$binary" ]] || { echo '安装后缺少 lumaclip-native 可执行文件' >&2; exit 1; }
fi

LUMACLIP_HISTORY="$data_dir/LumaClip/history" \
HOME="$home_dir" XDG_DATA_HOME="$data_dir" LUMACLIP_INSTALL_DIR="$install_dir" \
LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS="$timeout_ms" \
  "$binary" --installed-clipboard-smoke > "$stage_dir/smoke.log" 2>&1 &
smoke_pid=$!
deadline=$(( $(date +%s) * 1000 + timeout_ms + 5000 ))
while kill -0 "$smoke_pid" 2>/dev/null; do
  now=$(( $(date +%s) * 1000 ))
  if (( now >= deadline )); then
    echo "已安装剪切板 smoke 超时（${timeout_ms}ms）" >&2
    exit 124
  fi
  sleep 0.1
done
if ! wait "$smoke_pid"; then
  smoke_pid=""
  cat "$stage_dir/smoke.log" >&2
  exit 1
fi
smoke_pid=""
grep -Fx 'installed_clipboard_smoke=write_ok' "$stage_dir/smoke.log" >/dev/null
grep -Fx 'installed_clipboard_smoke=read_ok' "$stage_dir/smoke.log" >/dev/null
grep -Fx 'installed_clipboard_smoke=completed' "$stage_dir/smoke.log" >/dev/null

if [[ "$expected_os" == "darwin" || "$expected_os" == "macos" ]]; then
  rm -rf "$copied_app"
  [[ ! -e "$copied_app" ]] || { echo '安装态剪切板 smoke 清理后仍保留 LumaClip.app' >&2; exit 1; }
else
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/uninstall.sh" >/dev/null
  [[ ! -e "$binary" ]] || { echo '安装态剪切板 smoke 卸载后仍保留入口' >&2; exit 1; }
fi
echo "已安装剪切板 smoke 通过：$archive"
