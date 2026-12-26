#!/usr/bin/env bash
set -euo pipefail

install_dir="${LUMACLIP_INSTALL_DIR:-}"
START_APPLICATION_ARGS=()

# /**
#  * 输出启动脚本用法
#  *
#  * @return 不返回
#  */
usage() {
  cat <<'EOF'
用法：scripts/release/start.sh [--install-dir 目录] [--] [应用参数]

默认从 LUMACLIP_INSTALL_DIR 启动，未设置时使用用户目录下的 .local/opt/LumaClip
EOF
}

# /**
#  * 以错误信息终止启动
#  *
#  * @param message 错误信息
#  * @return 不返回
#  */
fail() {
  echo "LumaClip 启动失败：$1" >&2
  exit 1
}

# /**
#  * 返回用户目录下的默认安装目录
#  *
#  * @return 默认安装目录
#  */
default_install_dir() {
  [[ -n "${HOME:-}" ]] || fail "未设置 HOME，无法选择默认安装目录"
  printf '%s\n' "$HOME/.local/opt/LumaClip"
}

# /**
#  * 解析启动脚本参数并保留应用参数
#  *
#  * @param 参数列表 安装目录选项和应用参数
#  * @return 解析成功时返回零
#  */
parse_arguments() {
  local -a application_args=()
  while (($# > 0)); do
    case "$1" in
      --help|-h)
        usage
        exit 0
        ;;
      --install-dir)
        (($# >= 2)) || fail "--install-dir 缺少目录"
        install_dir="$2"
        shift 2
        ;;
      --)
        shift
        application_args+=("$@")
        break
        ;;
      *)
        application_args+=("$1")
        shift
        ;;
    esac
  done
  if ((${#application_args[@]} > 0)); then
    START_APPLICATION_ARGS=("${application_args[@]}")
  fi
}

# /**
#  * 判断应用参数是否只请求元信息
#  *
#  * @param 参数列表应用参数
#  * @return 只请求版本或帮助时返回零
#  */
metadata_only_request() {
  (($# == 1)) && [[ "$1" == "--version" || "$1" == "-V" || "$1" == "--help" || "$1" == "-h" ]]
}

# /**
#  * 在 Linux 上检查 X11 启动条件并提示 Wayland 边界
#  *
#  * @param 参数列表应用参数
#  * @return 环境可启动时返回零
#  * @throws 缺少 X11 DISPLAY 且不是元信息请求时退出非零状态
#  */
check_linux_display() {
  (($# > 0)) || true
  if [[ "$(uname -s | tr '[:upper:]' '[:lower:]')" != "linux" ]]; then
    return 0
  fi
  if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
    echo "提示：当前检测到 Wayland；剪切板、全局快捷键和自动粘贴能力将按 compositor 与 portal 状态降级" >&2
  elif [[ -z "${DISPLAY:-}" ]]; then
    metadata_only_request "$@" && return 0
    fail "Linux X11 启动需要 DISPLAY；未检测到可用 X11 会话"
  fi
}

# /**
#  * 校验安装托管标记和启动入口
#  *
#  * @return 入口可执行时返回零
#  * @throws 安装目录或托管标记无效时退出非零状态
#  */
validate_installation() {
  local marker_file="$install_dir/.lumaclip-managed"
  local binary="$install_dir/bin/lumaclip-native"
  [[ -d "$install_dir" && ! -L "$install_dir" ]] || fail "找不到普通安装目录：$install_dir"
  [[ -f "$marker_file" && ! -L "$marker_file" ]] || fail "安装目录缺少托管标记：$install_dir"
  [[ "$(head -n 1 "$marker_file")" == "LumaClip portable install v1" ]] || \
    fail "安装目录托管标记无效：$marker_file"
  [[ -f "$binary" && ! -L "$binary" && -x "$binary" ]] || fail "找不到普通可执行入口：$binary"
}

parse_arguments "$@"
[[ -n "$install_dir" ]] || install_dir="$(default_install_dir)"
check_linux_display ${START_APPLICATION_ARGS[@]+"${START_APPLICATION_ARGS[@]}"}
validate_installation
exec "$install_dir/bin/lumaclip-native" ${START_APPLICATION_ARGS[@]+"${START_APPLICATION_ARGS[@]}"}
