#!/usr/bin/env bash
set -euo pipefail

managed_marker_name=".lumaclip-managed"
install_dir="${LUMACLIP_INSTALL_DIR:-}"
purge_data=false
install_parent_ready=false
install_lock_file=""
install_lock_state_dir=""
install_lock_holder_pid=""
install_lock_active=false
lock_busy_message="另一个安装或卸载正在进行，请稍后重试"

# /**
#  * 退出时释放安装或卸载互斥锁
#  *
#  * @return 不返回
#  */
cleanup() {
  local exit_status=$?
  trap - EXIT
  set +e
  release_install_lock
  exit "$exit_status"
}
trap cleanup EXIT

# /**
#  * 输出卸载脚本用法
#  *
#  * @return 不返回
#  */
usage() {
  cat <<'EOF'
用法：scripts/release/uninstall.sh [--install-dir 目录] [--purge-data]

默认只移除托管应用文件并保留历史与设置数据
--purge-data 只删除默认数据目录中清单内的已知历史、settings 与原子写崩溃临时文件
EOF
}

# /**
#  * 以错误信息终止卸载
#  *
#  * @param message 错误信息
#  * @return 不返回
#  */
fail() {
  echo "LumaClip 卸载失败：$1" >&2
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
#  * 返回默认数据目录
#  *
#  * @return 当前平台默认数据目录
#  */
default_data_dir() {
  local system_name="$(uname -s | tr '[:upper:]' '[:lower:]')"
  [[ -n "${HOME:-}" ]] || fail "未设置 HOME，无法选择默认数据目录"
  if [[ "$system_name" == "darwin" ]]; then
    printf '%s\n' "$HOME/Library/Application Support/LumaClip"
  elif [[ -n "${XDG_DATA_HOME:-}" ]]; then
    printf '%s\n' "$XDG_DATA_HOME/LumaClip"
  else
    printf '%s\n' "$HOME/.local/share/LumaClip"
  fi
}

# /**
#  * 计算稳定锁文件名使用的短摘要
#  *
#  * @param value 安装目录名
#  * @return SHA-256 前 32 位十六进制摘要
#  */
install_lock_hash() {
  local value="$1" digest
  if command -v sha256sum >/dev/null 2>&1; then
    digest="$(printf '%s' "$value" | sha256sum | awk '{ print $1 }')"
  elif command -v shasum >/dev/null 2>&1; then
    digest="$(printf '%s' "$value" | shasum -a 256 | awk '{ print $1 }')"
  else
    fail "系统缺少 SHA-256 工具，无法确定安装或卸载互斥锁路径"
  fi
  [[ "$digest" =~ ^[[:xdigit:]]{64}$ ]] || fail "无法计算安装或卸载互斥锁路径"
  printf '%s\n' "${digest:0:32}"
}

# /**
#  * 将卸载目录名转换为确定的 Unicode NFC 规范形式
#  *
#  * 与安装器使用同一规范化规则，确保 NFC/NFD 等价路径映射到同一个稳定锁文件
#  *
#  * @param value 原始目录名
#  * @return NFC 规范化后的目录名
#  */
normalize_install_name() {
  local value="$1" normalized
  command -v perl >/dev/null 2>&1 || fail "系统缺少 perl，无法规范化卸载目录名称"
  normalized="$(perl -MUnicode::Normalize -MEncode -e '
    my $value = decode("UTF-8", $ARGV[0]);
    print encode("UTF-8", NFC($value));
  ' -- "$value")" || fail "无法规范化卸载目录名称：$value"
  printf '%s\n' "$normalized"
}

# /**
#  * 规范化安装目录并确定与安装器共享的稳定锁路径
#  *
#  * @return 成功时返回零并更新 install_dir 与 install_lock_file
#  */
prepare_install_dir_for_uninstall() {
  local install_parent install_name canonical_parent canonical_home normalized_name lock_digest
  while [[ "$install_dir" == */ && "$install_dir" != "/" ]]; do
    install_dir="${install_dir%/}"
  done
  [[ "$install_dir" != "/" ]] || fail "拒绝把根目录作为卸载目标"
  if [[ -d "$install_dir" && ! -L "$install_dir" ]]; then
    install_dir="$(cd "$install_dir" && pwd -P)" || \
      fail "无法解析安装目录：$install_dir"
    install_parent_ready=true
  else
    install_parent="$(dirname "$install_dir")"
    install_name="$(basename "$install_dir")"
    [[ -n "$install_name" && "$install_name" != "." && "$install_name" != ".." ]] || \
      fail "卸载目标名称无效：$install_dir"
    if [[ -d "$install_parent" ]]; then
      canonical_parent="$(cd "$install_parent" && pwd -P)" || \
        fail "无法解析安装目录的父目录：$install_parent"
      install_dir="${canonical_parent%/}/$install_name"
      install_parent_ready=true
    else
      install_parent_ready=false
    fi
  fi
  if [[ -n "${HOME:-}" ]]; then
    canonical_home="$(cd "$HOME" && pwd -P)" || fail "无法解析 HOME：$HOME"
    [[ "$install_dir" != "$canonical_home" ]] || fail "拒绝把 HOME 直接作为卸载目标"
  fi
  if [[ "$install_parent_ready" == true ]]; then
    normalized_name="$(normalize_install_name "$(basename "$install_dir")")"
    lock_digest="$(install_lock_hash "$(printf '%s' "$normalized_name" | tr '[:upper:]' '[:lower:]')")"
    install_lock_file="$(dirname "$install_dir")/.lumaclip-${lock_digest}.lock"
  fi
}

# /**
#  * 释放安装或卸载互斥锁及其监督进程
#  *
#  * @return 不返回
#  */
release_install_lock() {
  local holder_pid="$install_lock_holder_pid"
  install_lock_holder_pid=""
  install_lock_active=false
  if [[ -n "$holder_pid" ]]; then
    kill -KILL "$holder_pid" 2>/dev/null || true
    wait "$holder_pid" 2>/dev/null || true
  fi
  if [[ -n "$install_lock_state_dir" && -d "$install_lock_state_dir" ]]; then
    rm -rf -- "$install_lock_state_dir"
  fi
  install_lock_state_dir=""
}

# /**
#  * 在稳定目标路径上取得跨进程独占锁
#  *
#  * 锁由独立 Perl 监督进程持有，父脚本崩溃退出时监督进程会自动结束并释放内核锁
#  *
#  * @return 取得锁时返回零
#  * @throws 另一个安装或卸载持锁时以固定提示退出
#  */
acquire_install_lock() {
  local status_file attempt=0 supervisor_status
  command -v perl >/dev/null 2>&1 || fail "系统缺少 perl，无法取得安装或卸载互斥锁"
  [[ -n "$install_lock_file" ]] || fail "无法确定安装或卸载互斥锁路径"
  [[ ! -L "$install_lock_file" && ! -d "$install_lock_file" ]] || \
    fail "安装或卸载互斥锁路径不是普通文件：$install_lock_file"
  install_lock_state_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-lock.XXXXXX")" || \
    fail "无法创建安装或卸载互斥锁状态目录"
  perl -MFcntl=:flock,O_CREAT,O_RDWR -MErrno=EWOULDBLOCK,EAGAIN -e '
    use strict;
    use warnings;
    my ($lock_file, $state_dir, $expected_parent_pid) = @ARGV;
    if (getppid() != ($expected_parent_pid + 0)) {
      rmdir $state_dir;
      exit 5;
    }
    $SIG{INT} = "IGNORE";
    $SIG{TERM} = "IGNORE";
    $SIG{HUP} = "IGNORE";
    $SIG{QUIT} = "IGNORE";
    sub write_status {
      my ($value) = @_;
      my $temporary = "$state_dir/status.$$";
      open(my $handle, ">", $temporary) or exit 4;
      print {$handle} "$value\n" or exit 4;
      close($handle) or exit 4;
      rename($temporary, "$state_dir/status") or exit 4;
    }
    my $lock_handle;
    if (!sysopen($lock_handle, $lock_file, O_RDWR | O_CREAT, 0600)) {
      write_status("error");
      exit 2;
    }
    if (!flock($lock_handle, LOCK_EX | LOCK_NB)) {
      my $error = 0 + $!;
      write_status(($error == EWOULDBLOCK || $error == EAGAIN) ? "busy" : "error");
      exit 3;
    }
    if (getppid() != ($expected_parent_pid + 0)) {
      close($lock_handle);
      rmdir $state_dir;
      exit 5;
    }
    write_status("locked");
    while (getppid() == ($expected_parent_pid + 0)) {
      select(undef, undef, undef, 0.05);
    }
    unlink "$state_dir/status";
    rmdir $state_dir;
    exit 0;
  ' "$install_lock_file" "$install_lock_state_dir" "$$" </dev/null >/dev/null 2>&1 &
  install_lock_holder_pid=$!
  status_file="$install_lock_state_dir/status"
  while [[ ! -e "$status_file" && "$attempt" -lt 200 ]]; do
    if ! kill -0 "$install_lock_holder_pid" 2>/dev/null; then
      break
    fi
    sleep 0.05
    attempt=$((attempt + 1))
  done
  if [[ ! -e "$status_file" ]]; then
    release_install_lock
    fail "无法初始化安装或卸载互斥锁"
  fi
  supervisor_status="$(cat "$status_file")"
  case "$supervisor_status" in
    locked)
      install_lock_active=true
      ;;
    busy)
      release_install_lock
      fail "$lock_busy_message"
      ;;
    *)
      release_install_lock
      fail "无法初始化安装或卸载互斥锁"
      ;;
  esac
}

# /**
#  * 解析卸载脚本参数
#  *
#  * @param 参数列表 安装目录和数据清理选项
#  * @return 解析成功时返回零
#  */
parse_arguments() {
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
      --purge-data)
        purge_data=true
        shift
        ;;
      *)
        fail "未知参数：$1"
        ;;
    esac
  done
}

# /**
#  * 校验托管清单中的相对路径
#  *
#  * @param relative_path 待校验的相对路径
#  * @return 路径安全时返回零
#  * @throws 清单路径不安全时退出非零状态
#  */
validate_manifest_path() {
  local relative_path="$1"
  [[ -n "$relative_path" ]] || fail "安装清单包含空路径"
  case "$relative_path" in
    /*|..|../*|*/../*|*/..|*" "*)
      fail "安装清单包含不安全路径：$relative_path"
      ;;
  esac
}

# /**
#  * 判断文件名是否为应用原子写产生的崩溃临时文件
#  *
#  * @param file_name 数据目录中的单层文件名
#  * @return 严格匹配三个已知前缀与纯数字后缀时返回零
#  */
is_atomic_temporary_file_name() {
  local file_name="$1"
  [[ "$file_name" =~ ^(history|history\.recovery|settings)\.tmp\.[0-9]+\.[0-9]+\.[0-9]+$ ]]
}

# /**
#  * 枚举数据目录中名称严格匹配原子写临时文件的直接子项
#  *
#  * @param data_dir 数据目录
#  * @return 逐行输出匹配项，不递归扫描或拼接清单中的外部路径
#  */
list_atomic_temporary_files() {
  local data_dir="$1"
  local candidate file_name
  local -a candidates=()
  [[ -d "$data_dir" ]] || return 0
  shopt -s nullglob
  candidates=(
    "$data_dir"/history.tmp.*
    "$data_dir"/history.recovery.tmp.*
    "$data_dir"/settings.tmp.*
  )
  shopt -u nullglob
  # Bash 3.2 在 set -u 下展开空数组会报未绑定变量，无匹配时直接返回
  ((${#candidates[@]} > 0)) || return 0
  for candidate in "${candidates[@]}"; do
    file_name="${candidate##*/}"
    if is_atomic_temporary_file_name "$file_name"; then
      printf '%s\n' "$candidate"
    fi
  done
}

# /**
#  * 只删除默认数据目录中清单内的已知历史与设置文件
#  *
#  * @return 数据清理完成时返回零
#  * @throws 数据目录或已知路径是符号链接、目录时退出非零状态
#  */
purge_default_data() {
  local data_dir="$1"
  local data_file target temporary_file
  local -a purge_targets=()
  local -a known_files=(
    "history"
    "history.sqlite"
    "history.sqlite-journal"
    "history.sqlite-wal"
    "history.sqlite-shm"
    "history.representations"
    "history.ignored-sources"
    "history.recovery"
    "history.recovery.sqlite"
    "history.recovery.sqlite-journal"
    "history.recovery.sqlite-wal"
    "history.recovery.sqlite-shm"
    "history.recovery.representations"
    "history.recovery.ignored-sources"
    "settings"
  )
  [[ -n "$data_dir" && "$data_dir" != "/" ]] || fail "拒绝清理过于宽泛的数据目录：$data_dir"
  [[ ! -L "$data_dir" ]] || fail "拒绝通过符号链接清理数据：$data_dir"
  if [[ -e "$data_dir" && ! -d "$data_dir" ]]; then
    fail "数据目录不是普通目录：$data_dir"
  fi
  # 先校验全部已知路径，避免遇到符号链接或目录时留下部分清理结果
  for data_file in "${known_files[@]}"; do
    purge_targets+=("$data_dir/$data_file")
  done
  while IFS= read -r temporary_file; do
    [[ -n "$temporary_file" ]] || continue
    purge_targets+=("$temporary_file")
  done < <(list_atomic_temporary_files "$data_dir")
  for target in "${purge_targets[@]}"; do
    [[ ! -L "$target" ]] || fail "拒绝清理符号链接：$target"
    if [[ -e "$target" && ! -f "$target" ]]; then
      fail "已知数据或原子写临时路径不是普通文件：$target"
    fi
  done
  for target in "${purge_targets[@]}"; do
    rm -f -- "$target"
  done
  rmdir "$data_dir" 2>/dev/null || true
}

# /**
#  * 删除托管应用文件并保留用户自行放入的文件
#  *
#  * @return 卸载完成时返回零
#  * @throws 托管标记损坏或路径不安全时退出非零状态
#  */
uninstall_managed_files() {
  local marker_file="$install_dir/$managed_marker_name"
  local relative_path target
  [[ -d "$install_dir" && ! -L "$install_dir" ]] || fail "安装目标不是普通目录：$install_dir"
  if [[ ! -e "$marker_file" ]]; then
    local -a known_files=(
      "bin/lumaclip-native"
      "bin/lumaclip-macos-pasteboard-helper"
      "README.md"
      "LICENSE-MIT"
      "LICENSE-APACHE"
      "docs/release.md"
      "docs/platform-capabilities.md"
      "docs/performance-benchmark.md"
      "install.sh"
      "start.sh"
      "uninstall.sh"
      "share/applications/org.lumaclip.LumaClip.desktop"
    )
    for relative_path in "${known_files[@]}"; do
      [[ ! -e "$install_dir/$relative_path" ]] || \
        fail "安装目录缺少托管标记但仍有托管文件，为避免误删已停止：$install_dir"
    done
    echo "LumaClip 托管文件已不存在，保留目录中的非托管文件"
    return 0
  fi
  [[ -f "$marker_file" && ! -L "$marker_file" ]] || fail "安装目录托管标记不是普通文件：$marker_file"
  [[ "$(head -n 1 "$marker_file")" == "LumaClip portable install v1" ]] || \
    fail "安装目录托管标记无效：$marker_file"
  while IFS= read -r relative_path; do
    [[ -z "$relative_path" ]] && continue
    validate_manifest_path "$relative_path"
    target="$install_dir/$relative_path"
    [[ ! -d "$target" ]] || fail "托管路径意外变成目录：$relative_path"
    rm -f -- "$target"
  done < <(awk '$1 == "file" && NF == 2 { print $2 }' "$marker_file")
  rm -f -- "$marker_file"
  rmdir "$install_dir/bin" "$install_dir/docs" "$install_dir/share/applications" \
    "$install_dir/share" "$install_dir" 2>/dev/null || true
}

parse_arguments "$@"
[[ -n "$install_dir" ]] || install_dir="$(default_install_dir)"
prepare_install_dir_for_uninstall
if [[ "$install_parent_ready" != true ]]; then
  # 父目录不存在时目标不可能存在，直接返回可避免与随后创建父目录的安装器产生未加锁竞态
  if [[ "$purge_data" == true ]]; then
    purge_default_data "$(default_data_dir)"
    echo "LumaClip 安装目录不存在，已清理默认数据中的已知历史与设置文件：$install_dir"
  else
    echo "LumaClip 安装目录不存在，视为已卸载：$install_dir"
  fi
  exit 0
fi
acquire_install_lock

if [[ ! -e "$install_dir" ]]; then
  if [[ "$purge_data" == true ]]; then
    purge_default_data "$(default_data_dir)"
    echo "LumaClip 安装目录不存在，已清理默认数据中的已知历史与设置文件：$install_dir"
  else
    echo "LumaClip 安装目录不存在，视为已卸载：$install_dir"
  fi
  exit 0
fi
uninstall_managed_files
if [[ "$purge_data" == true ]]; then
  purge_default_data "$(default_data_dir)"
  echo "已删除默认数据中的已知历史与设置文件"
else
  echo "已保留默认历史与设置数据；如需删除请显式使用 --purge-data"
fi
echo "LumaClip 已卸载：$install_dir"
