#!/usr/bin/env bash
set -euo pipefail

# /**
#  * 私有 KWin Wayland 会话中的真实集成测试入口
#  *
#  * 该脚本必须由 `dbus-run-session -- bash scripts/ci/wayland-kwin.sh` 启动
#  * 脚本创建隔离的 HOME 与 XDG 目录，启动虚拟 KWin、KDE portal 后端与 portal 前端
#  * 支持 authorized 与 permission-boundary 两种会话模式
#  *
#  * authorized 模式预置 KGlobalAccel 授权状态，并依次执行 data-control 与 GlobalShortcuts 主用例
#  * permission-boundary 模式使用全新配置，不预置 kglobalshortcutsrc，验证首次授权需要用户确认
#  * 两种模式必须由 CI 分别置于独立的 dbus-run-session 中执行，避免授权配置和 portal 状态污染
#  * 关闭 portal 的 data-control 降级用例暂未纳入，保留为后续扩展
#  *
#  * @author LumaClip Contributors
#  * @since 2026-12-26
#  */

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"
cd "$repo_root"

native_target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
native_bin_dir="$native_target_dir/debug"
if [[ ! -x "$native_bin_dir/lumaclip-native" ]]; then
  echo "未找到真实 lumaclip-native：$native_bin_dir/lumaclip-native，请先构建 native-gpui 目标" >&2
  exit 1
fi
export PATH="$native_bin_dir:$PATH"
echo "Wayland host app 可执行文件：$(command -v lumaclip-native)"

if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
  echo "必须在私有 dbus-run-session 中运行：dbus-run-session -- bash scripts/ci/wayland-kwin.sh" >&2
  exit 1
fi

mode="${1:-authorized}"
case "$mode" in
  authorized)
    ;;
  permission-boundary)
    ;;
  *)
    echo "用法：dbus-run-session -- bash scripts/ci/wayland-kwin.sh [authorized|permission-boundary]" >&2
    exit 2
    ;;
esac

root="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-kwin-ci.XXXXXX")"
kwin_pid=""
portal_kde_pid=""
portal_pid=""
original_home="${HOME:-}"
original_cargo_home="${CARGO_HOME:-}"
original_rustup_home="${RUSTUP_HOME:-}"
if [[ -z "$original_cargo_home" && -n "$original_home" ]]; then
  original_cargo_home="$original_home/.cargo"
fi
if [[ -z "$original_rustup_home" && -n "$original_home" ]]; then
  original_rustup_home="$original_home/.rustup"
fi

# /**
#  * 判断后台进程是否仍然存活
#  *
#  * @param pid 待检查的进程号
#  * @return 进程存活时返回零
#  */
process_alive() {
  local pid="${1:-}"
  if [[ -z "$pid" ]]; then
    return 1
  fi
  kill -0 "$pid" 2>/dev/null
}

# /**
#  * 终止一个后台进程并回收其退出状态
#  *
#  * 先发送 TERM 并短暂等待，仍未退出时发送 KILL，最后调用 wait 回收僵尸进程
#  *
#  * @param pid 待终止的进程号
#  */
stop_process() {
  local pid="${1:-}"
  if [[ -z "$pid" ]]; then
    return 0
  fi
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    local attempt
    for attempt in 1 2 3 4 5 6 7 8 9 10; do
      if ! kill -0 "$pid" 2>/dev/null; then
        break
      fi
      sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -9 "$pid" 2>/dev/null || true
    fi
  fi
  wait "$pid" 2>/dev/null || true
}

# /**
#  * 输出指定后台进程的日志内容到标准错误
#  *
#  * @param label 日志标签
#  * @param log_file 日志文件路径
#  */
dump_process_log() {
  local label="$1"
  local log_file="$2"
  echo "===== $label 日志（${log_file}）=====" >&2
  if [[ -f "$log_file" ]]; then
    cat "$log_file" >&2
  else
    echo "（日志文件不存在）" >&2
  fi
}

# /**
#  * 记录实际安装的 KWin、portal 与运行时依赖版本
#  */
log_package_versions() {
  echo "===== KWin Wayland CI 依赖版本 =====" >&2
  local package version kwin_version
  for package in \
    kwin-wayland kwin-common qt6-wayland \
    xdg-desktop-portal xdg-desktop-portal-kde \
    wl-clipboard dbus dbus-bin libglib2.0-bin; do
    if version="$(dpkg-query -W -f='${Version}' "$package" 2>/dev/null)"; then
      printf '%s=%s\n' "$package" "$version" >&2
    else
      printf '%s=<缺失>\n' "$package" >&2
    fi
  done
  if command -v kwin_wayland >/dev/null 2>&1; then
    kwin_version="$(kwin_wayland --version 2>&1 | head -n 1 || true)"
    printf 'kwin_wayland --version: %s\n' "$kwin_version" >&2
  fi
}

# /**
#  * 输出失败时的进程日志与版本诊断
#  */
dump_diagnostics() {
  echo "===== KWin Wayland 集成测试失败诊断 =====" >&2
  log_package_versions
  dump_process_log "kwin_wayland" "$root/kwin.log"
  dump_process_log "xdg-desktop-portal-kde" "$root/portal-kde.log"
  dump_process_log "xdg-desktop-portal" "$root/portal.log"
  echo "===== 诊断结束 =====" >&2
}

# /**
#  * 清理后台进程与临时目录，并在失败时输出诊断日志
#  */
cleanup() {
  local exit_status="$?"
  stop_process "$portal_pid"
  stop_process "$portal_kde_pid"
  stop_process "$kwin_pid"
  if [[ "$exit_status" -ne 0 && -n "$root" ]]; then
    dump_diagnostics
  fi
  if [[ -n "$root" && -d "$root" ]]; then
    rm -rf "$root"
  fi
  exit "$exit_status"
}
trap cleanup EXIT

# /**
#  * 查找 KDE portal 后端可执行文件
#  *
#  * @return 找到的可执行文件路径
#  * @throws 找不到可执行文件时返回非零状态
#  */
find_portal_backend() {
  local multiarch candidate
  multiarch="$(uname -m)-linux-gnu"
  for candidate in \
    /usr/libexec/xdg-desktop-portal-kde \
    "/usr/lib/$multiarch/libexec/xdg-desktop-portal-kde" \
    /usr/lib/xdg-desktop-portal-kde; do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  if command -v xdg-desktop-portal-kde >/dev/null 2>&1; then
    command -v xdg-desktop-portal-kde
    return 0
  fi
  return 1
}

# /**
#  * 查找 xdg-desktop-portal 前端可执行文件
#  *
#  * @return 找到的可执行文件路径
#  * @throws 找不到可执行文件时返回非零状态
#  */
find_portal_frontend() {
  local multiarch candidate
  multiarch="$(uname -m)-linux-gnu"
  for candidate in \
    /usr/libexec/xdg-desktop-portal \
    "/usr/lib/$multiarch/libexec/xdg-desktop-portal"; do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  if command -v xdg-desktop-portal >/dev/null 2>&1; then
    command -v xdg-desktop-portal
    return 0
  fi
  return 1
}

# /**
#  * 等待 Wayland socket 出现并确认 KWin 进程存活
#  *
#  * @param socket_path Wayland socket 路径
#  * @param timeout_seconds 等待秒数
#  * @param watched_pid 需要保持存活的进程号
#  * @return socket 就绪且进程存活时返回零
#  */
wait_for_wayland_socket() {
  local socket_path="$1"
  local timeout_seconds="$2"
  local watched_pid="$3"
  local deadline=$((SECONDS + timeout_seconds))
  while (( SECONDS < deadline )); do
    if ! process_alive "$watched_pid"; then
      return 1
    fi
    if [[ -S "$socket_path" ]]; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

# /**
#  * 等待 D-Bus 会话总线上出现指定总线名
#  *
#  * @param name 要等待的总线名
#  * @param timeout_seconds 等待秒数
#  * @param watched_pid 需要保持存活的进程号
#  * @return 总线名拥有者出现且进程存活时返回零
#  */
wait_for_bus_name() {
  local name="$1"
  local timeout_seconds="$2"
  local watched_pid="$3"
  local deadline=$((SECONDS + timeout_seconds))
  local reply=""
  while (( SECONDS < deadline )); do
    if ! process_alive "$watched_pid"; then
      return 1
    fi
    if reply="$(gdbus call --session \
      --dest org.freedesktop.DBus \
      --object-path /org/freedesktop/DBus \
      --method org.freedesktop.DBus.NameHasOwner \
      "$name" 2>/dev/null)" && [[ "$reply" == *true* ]]; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

# /**
#  * 等待 KGlobalAccel 加载预置的 LumaClip 组件与 open-history 动作
#  *
#  * @return 组件对象路径
#  * @throws KWin 退出或超时时返回非零状态
#  */
wait_for_kglobalaccel_shortcut() {
  local deadline=$((SECONDS + 30))
  local reply=""
  local component_path=""
  local names=""
  while (( SECONDS < deadline )); do
    if ! process_alive "$kwin_pid"; then
      return 1
    fi
    if reply="$(gdbus call --session \
      --dest org.kde.kglobalaccel \
      --object-path /kglobalaccel \
      --method org.kde.KGlobalAccel.getComponent \
      org.lumaclip.LumaClip 2>/dev/null)"; then
      component_path="$(printf '%s\n' "$reply" | sed -n 's#.*\(/component/[A-Za-z0-9_]*\).*#\1#p')"
      if [[ -n "$component_path" ]]; then
        if names="$(gdbus call --session \
          --dest org.kde.kglobalaccel \
          --object-path "$component_path" \
          --method org.kde.kglobalaccel.Component.shortcutNames 2>/dev/null)" \
          && [[ "$names" == *"open-history"* ]]; then
          printf '%s\n' "$component_path"
          return 0
        fi
      fi
    fi
    sleep 0.2
  done
  return 1
}

# /**
#  * 等待前端 portal 导出 GlobalShortcuts 接口
#  *
#  * @param timeout_seconds 等待秒数
#  * @return 接口可用时返回零
#  */
wait_for_portal_global_shortcuts() {
  local timeout_seconds="$1"
  local deadline=$((SECONDS + timeout_seconds))
  local introspection=""
  while (( SECONDS < deadline )); do
    if introspection="$(gdbus introspect --session \
      --dest org.freedesktop.portal.Desktop \
      --object-path /org/freedesktop/portal/desktop 2>/dev/null)" \
      && [[ "$introspection" == *"org.freedesktop.portal.GlobalShortcuts"* ]]; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

# /**
#  * 运行指定的 ignored 集成测试
#  *
#  * @param test_name 集成测试函数名
#  */
run_ignored_test() {
  local test_name="$1"
  echo "===== 运行真实 KWin Wayland 集成测试：$test_name ====="
  cargo test --locked -p lumaclip-application --all-features \
    --test wayland_kwin_integration -- \
    --ignored --exact --test-threads=1 "$test_name" --nocapture
}

export HOME="$root/home"
# 保留宿主 Cargo 与 rustup 目录，避免隔离 HOME 后找不到已安装工具链和依赖缓存
if [[ -n "$original_cargo_home" ]]; then
  export CARGO_HOME="$original_cargo_home"
fi
if [[ -n "$original_rustup_home" ]]; then
  export RUSTUP_HOME="$original_rustup_home"
fi
export XDG_RUNTIME_DIR="$root/run"
export XDG_CONFIG_HOME="$root/config"
export XDG_DATA_HOME="$root/data"
export XDG_CACHE_HOME="$root/cache"
export XDG_STATE_HOME="$root/state"
mkdir -p \
  "$HOME" \
  "$XDG_RUNTIME_DIR" \
  "$XDG_CONFIG_HOME" \
  "$XDG_DATA_HOME/applications" \
  "$XDG_CACHE_HOME" \
  "$XDG_STATE_HOME"
chmod 700 "$XDG_RUNTIME_DIR"

export XDG_SESSION_TYPE=wayland
export XDG_CURRENT_DESKTOP=KDE
export XDG_SESSION_DESKTOP=plasma
export DESKTOP_SESSION=plasma
export WAYLAND_DISPLAY=wayland-lumaclip
export KWIN_COMPOSE=Q
export QT_QPA_PLATFORM=wayland
unset DISPLAY
unset WAYLAND_SOCKET
unset KDEHOME
unset HYPRLAND_INSTANCE_SIGNATURE

cp packaging/linux/org.lumaclip.LumaClip.desktop \
  "$XDG_DATA_HOME/applications/org.lumaclip.LumaClip.desktop"

if [[ "$mode" == "authorized" ]]; then
  cat > "$XDG_CONFIG_HOME/kglobalshortcutsrc" <<'EOF'
[org.lumaclip.LumaClip]
_k_friendly_name=LumaClip
open-history=Ctrl+Alt+V,Ctrl+Alt+V,Open LumaClip history
EOF
  echo "会话模式：${mode}（已预置 kglobalshortcutsrc）"
else
  echo "会话模式：${mode}（全新配置，不预置 kglobalshortcutsrc）"
fi

portal_backend="$(find_portal_backend)" || {
  echo "未找到 xdg-desktop-portal-kde 可执行文件" >&2
  exit 1
}
portal_frontend="$(find_portal_frontend)" || {
  echo "未找到 xdg-desktop-portal 可执行文件" >&2
  exit 1
}

log_package_versions

kwin_wayland --virtual --width 1280 --height 800 --no-lockscreen \
  --socket wayland-lumaclip >"$root/kwin.log" 2>&1 &
kwin_pid=$!

if ! wait_for_wayland_socket "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" 30 "$kwin_pid"; then
  echo "kwin_wayland 未在 30 秒内创建 Wayland socket 或已退出" >&2
  exit 1
fi
echo "KWin Wayland socket 已就绪：$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"

if ! wait_for_bus_name org.kde.kglobalaccel 30 "$kwin_pid"; then
  echo "KWin 未提供 org.kde.kglobalaccel 总线名" >&2
  exit 1
fi

if [[ "$mode" == "authorized" ]]; then
  if ! component_path="$(wait_for_kglobalaccel_shortcut)"; then
    echo "KGlobalAccel 未加载预置的 open-history 快捷键" >&2
    exit 1
  fi
  shortcut_names="$(gdbus call --session \
    --dest org.kde.kglobalaccel \
    --object-path "$component_path" \
    --method org.kde.kglobalaccel.Component.shortcutNames)"
  echo "KGlobalAccel 组件路径：$component_path"
  echo "KGlobalAccel shortcutNames：$shortcut_names"
  if [[ "$shortcut_names" != *"open-history"* ]]; then
    echo "KGlobalAccel shortcutNames 缺少 open-history：$shortcut_names" >&2
    exit 1
  fi
fi

"$portal_backend" >"$root/portal-kde.log" 2>&1 &
portal_kde_pid=$!

if ! wait_for_bus_name org.freedesktop.impl.portal.desktop.kde 30 "$portal_kde_pid"; then
  echo "xdg-desktop-portal-kde 未提供 org.freedesktop.impl.portal.desktop.kde 总线名" >&2
  exit 1
fi

"$portal_frontend" -r >"$root/portal.log" 2>&1 &
portal_pid=$!

if ! wait_for_bus_name org.freedesktop.portal.Desktop 30 "$portal_pid"; then
  echo "xdg-desktop-portal 未提供 org.freedesktop.portal.Desktop 总线名" >&2
  exit 1
fi
if ! wait_for_portal_global_shortcuts 30; then
  echo "xdg-desktop-portal 未导出 org.freedesktop.portal.GlobalShortcuts 接口" >&2
  exit 1
fi
echo "KDE portal 后端与前端已就绪"

case "$mode" in
  authorized)
    run_ignored_test kwin_virtual_data_control_roundtrip
    run_ignored_test kwin_virtual_global_shortcuts_authorized
    ;;
  permission-boundary)
    run_ignored_test kwin_virtual_global_shortcuts_permission_boundary
    ;;
esac

echo "真实 KWin Wayland 集成测试通过：$mode"
