#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
managed_marker_name=".lumaclip-managed"
archive_stage=""
upgrade_stage=""
backup_dir=""
rollback_active=false
install_dir_existed=false
old_managed_files=()
backed_up_files=()
installed_release_files=()
created_directories=()
source_input=""
platform_input="${LUMACLIP_PLATFORM:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
install_dir="${LUMACLIP_INSTALL_DIR:-}"
install_lock_file=""
install_lock_state_dir=""
install_lock_holder_pid=""
install_lock_active=false
lock_busy_message="另一个安装或卸载正在进行，请稍后重试"

# /**
#  * 清理临时目录，并在切换失败时恢复旧托管文件
#  *
#  * @return 不返回
#  */
cleanup() {
  local exit_status=$?
  local rollback_ok=true
  trap - EXIT
  set +e
  if [[ "$rollback_active" == true ]]; then
    if ! rollback_install; then
      rollback_ok=false
    fi
  fi
  if [[ "$rollback_ok" == true ]]; then
    cleanup_created_directories
    if [[ -n "$backup_dir" && -d "$backup_dir" ]]; then
      rm -rf "$backup_dir"
    fi
  elif [[ -n "$backup_dir" ]]; then
    echo "LumaClip 安装回滚未完成，旧文件备份保留在：$backup_dir" >&2
  fi
  if [[ -n "$archive_stage" && -d "$archive_stage" ]]; then
    rm -rf "$archive_stage"
  fi
  if [[ -n "$upgrade_stage" && -d "$upgrade_stage" ]]; then
    rm -rf "$upgrade_stage"
  fi
  release_install_lock
  exit "$exit_status"
}
trap cleanup EXIT

# /**
#  * 输出安装脚本用法
#  *
#  * @return 不返回
#  */
usage() {
  cat >&2 <<'EOF'
用法：scripts/release/install.sh [归档.tar.gz|已解压目录] [--install-dir 目录] [--platform linux|macos]

默认安装目录为用户目录下的 .local/opt/LumaClip，也可以通过 LUMACLIP_INSTALL_DIR 显式指定
安装和升级不会修改或删除已有的历史与设置数据
EOF
}

# /**
#  * 以错误信息终止安装
#  *
#  * @param message 错误信息
#  * @return 不返回
#  */
fail() {
  echo "LumaClip 安装失败：$1" >&2
  exit 1
}

# /**
#  * 将平台别名转换为安装脚本使用的标准名称
#  *
#  * @param value 平台名称
#  * @return 标准平台名称
#  */
normalize_platform() {
  case "$1" in
    linux) printf '%s\n' linux ;;
    darwin|macos) printf '%s\n' macos ;;
    *) fail "不支持的平台：$1" ;;
  esac
}

# /**
#  * 解析安装脚本命令行参数
#  *
#  * @param 参数列表 归档路径、目录和可选安装选项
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
      --platform)
        (($# >= 2)) || fail "--platform 缺少平台名称"
        platform_input="$2"
        shift 2
        ;;
      --)
        shift
        (($# == 0)) || fail "安装脚本不接受额外参数"
        ;;
      -* )
        fail "未知参数：$1"
        ;;
      *)
        [[ -z "$source_input" ]] || fail "只能指定一个归档或目录"
        source_input="$1"
        shift
        ;;
    esac
  done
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
#  * 将安装目录名转换为确定的 Unicode NFC 规范形式
#  *
#  * macOS APFS 会把 NFC 与 NFD 拼写视为同一路径，计算锁路径前必须统一规范形式
#  *
#  * @param value 原始目录名
#  * @return NFC 规范化后的目录名
#  */
normalize_install_name() {
  local value="$1" normalized
  command -v perl >/dev/null 2>&1 || fail "系统缺少 perl，无法规范化安装目录名称"
  normalized="$(perl -MUnicode::Normalize -MEncode -e '
    my $value = decode("UTF-8", $ARGV[0]);
    print encode("UTF-8", NFC($value));
  ' -- "$value")" || fail "无法规范化安装目录名称：$value"
  printf '%s\n' "$normalized"
}

# /**
#  * 规范化安装目录并拒绝危险目标
#  *
#  * @return 规范化后的全局 install_dir
#  */
prepare_install_dir() {
  local install_parent install_name canonical_parent canonical_home normalized_name lock_digest
  [[ -n "$install_dir" ]] || install_dir="$(default_install_dir)"
  while [[ "$install_dir" == */ && "$install_dir" != "/" ]]; do
    install_dir="${install_dir%/}"
  done
  [[ "$install_dir" != "/" ]] || fail "拒绝把根目录作为安装目标"
  [[ -n "${HOME:-}" ]] || fail "未设置 HOME，无法校验安装目标"
  if [[ -d "$install_dir" && ! -L "$install_dir" ]]; then
    install_dir="$(cd "$install_dir" && pwd -P)" || \
      fail "无法解析安装目录：$install_dir"
  else
    install_parent="$(dirname "$install_dir")"
    install_name="$(basename "$install_dir")"
    [[ -n "$install_name" && "$install_name" != "." && "$install_name" != ".." ]] || \
      fail "安装目标名称无效：$install_dir"
    mkdir -p "$install_parent" || fail "无法创建安装目录的父目录：$install_parent"
    canonical_parent="$(cd "$install_parent" && pwd -P)" || \
      fail "无法解析安装目录的父目录：$install_parent"
    install_dir="${canonical_parent%/}/$install_name"
  fi
  canonical_home="$(cd "$HOME" && pwd -P)" || fail "无法解析 HOME：$HOME"
  [[ "$install_dir" != "/" && "$install_dir" != "$canonical_home" ]] || \
    fail "安装目标过于宽泛：$install_dir"
  normalized_name="$(normalize_install_name "$(basename "$install_dir")")"
  lock_digest="$(install_lock_hash "$(printf '%s' "$normalized_name" | tr '[:upper:]' '[:lower:]')")"
  install_lock_file="$(dirname "$install_dir")/.lumaclip-${lock_digest}.lock"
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
#  * 校验归档内的路径，拒绝绝对路径和路径穿越
#  *
#  * @param archive 待校验的 tar.gz 归档
#  * @return 路径安全时返回零
#  * @throws tar 无法读取或发现危险路径时退出非零状态
#  */
validate_archive_members() {
  local archive="$1"
  local member normalized entry_type
  if ! tar -tzf "$archive" >/dev/null 2>&1; then
    fail "无法读取归档：$archive"
  fi
  while IFS= read -r member; do
    entry_type="${member:0:1}"
    case "$entry_type" in
      -|d) ;;
      *)
        fail "归档包含不支持的成员类型：$member"
        ;;
    esac
  done < <(tar -tvzf "$archive")
  while IFS= read -r member; do
    normalized="${member#./}"
    [[ -z "$normalized" || "$normalized" == */ ]] && continue
    case "$normalized" in
      /*|..|../*|*/../*|*/..)
        fail "归档包含不安全路径：$member"
        ;;
    esac
  done < <(tar -tzf "$archive")
}

# /**
#  * 校验已安装目录中的托管子目录不是符号链接
#  *
#  * @return 子目录类型安全时返回零
#  * @throws 托管子目录是符号链接或普通文件时退出非零状态
#  */
validate_managed_directories() {
  local directory path
  for directory in bin docs share share/applications; do
    path="$install_dir/$directory"
    [[ ! -L "$path" ]] || fail "托管目录不能是符号链接：$path"
    [[ ! -e "$path" || -d "$path" ]] || fail "托管目录被普通文件占用：$path"
  done
}

# /**
#  * 校验归档旁边的 SHA256 文件
#  *
#  * @param archive 待校验的归档
#  * @return 校验成功时返回零
#  * @throws 缺少校验文件或摘要不匹配时退出非零状态
#  */
verify_archive_checksum() {
  local archive="$1"
  local checksum_file="$archive.sha256"
  local expected_hash actual_hash
  [[ -f "$checksum_file" ]] || fail "归档缺少 SHA256 校验文件：$checksum_file"
  expected_hash="$(awk 'NF { print $1; exit }' "$checksum_file")"
  [[ "$expected_hash" =~ ^[[:xdigit:]]{64}$ ]] || fail "SHA256 校验文件格式无效：$checksum_file"
  if command -v sha256sum >/dev/null 2>&1; then
    actual_hash="$(sha256sum "$archive" | awk '{ print $1 }')"
  else
    actual_hash="$(shasum -a 256 "$archive" | awk '{ print $1 }')"
  fi
  actual_hash="$(printf '%s' "$actual_hash" | tr '[:upper:]' '[:lower:]')"
  expected_hash="$(printf '%s' "$expected_hash" | tr '[:upper:]' '[:lower:]')"
  [[ "$actual_hash" == "$expected_hash" ]] || fail "SHA256 校验失败：$archive"
}

# /**
#  * 判断目录树是否包含符号链接
#  *
#  * @param directory 待扫描目录
#  * @return 包含符号链接时返回零，不包含时返回一
#  * @throws 无法完整扫描目录时退出非零状态
#  */
directory_contains_symlink() {
  local directory="$1"
  local links
  if ! links="$(find "$directory" -type l -print)"; then
    fail "无法扫描安装源中的符号链接：$directory"
  fi
  [[ -n "$links" ]]
}

# /**
#  * 准备归档或已解压目录作为安装源
#  *
#  * @return 全局 source_input 指向可读取的目录
#  * @throws 输入不存在、归档不安全或解压失败时退出非零状态
#  */
prepare_source() {
  [[ -n "$source_input" ]] || source_input="$script_dir"
  if [[ -f "$source_input" ]]; then
    case "$source_input" in
      *.tar.gz|*.tgz) ;;
      *) fail "Unix 安装源必须是 .tar.gz 或 .tgz：$source_input" ;;
    esac
    [[ -f "$source_input.sha256" ]] || fail "归档旁边缺少 SHA256 校验文件：$source_input.sha256"
    verify_archive_checksum "$source_input"
    validate_archive_members "$source_input"
    archive_stage="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-install.XXXXXX")"
    tar -xzf "$source_input" -C "$archive_stage"
    if directory_contains_symlink "$archive_stage"; then
      fail "归档包含符号链接，已拒绝安装"
    fi
    source_input="$archive_stage"
  elif [[ -d "$source_input" ]]; then
    source_input="$(cd "$source_input" && pwd)"
    if directory_contains_symlink "$source_input"; then
      fail "安装目录包含符号链接，已拒绝安装"
    fi
  else
    fail "找不到安装源：$source_input"
  fi
}

# /**
#  * 校验安装源中的必需文件和入口版本输出
#  *
#  * @return 校验成功时返回零
#  * @throws 缺少发布文件或入口版本不符合约定时退出非零状态
#  */
validate_source() {
  local required_file version_output
  for required_file in "${release_files[@]}"; do
    [[ -f "$source_input/$required_file" ]] || fail "安装源缺少文件：$required_file"
  done
  [[ -x "$source_input/bin/lumaclip-native" ]] || fail "入口不可执行：$source_input/bin/lumaclip-native"
  if [[ "$platform_input" == "macos" ]]; then
    [[ -f "$source_input/bin/lumaclip-macos-pasteboard-helper" && \
      -x "$source_input/bin/lumaclip-macos-pasteboard-helper" ]] || \
      fail "macOS pasteboard helper 不可执行：$source_input/bin/lumaclip-macos-pasteboard-helper"
  fi
  version_output="$("$source_input/bin/lumaclip-native" --version)" || fail "无法运行入口版本检查"
  [[ "$version_output" == "lumaclip-native "* ]] || fail "入口版本输出不符合约定：$version_output"
}

# /**
#  * 校验托管清单中的相对路径
#  *
#  * @param relative_path 待校验的相对路径
#  * @return 路径安全时返回零
#  * @throws 清单路径不是普通相对文件路径时退出非零状态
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
#  * 读取并校验已有安装的托管文件清单
#  *
#  * @param marker_file 托管标记文件
#  * @return 清单通过校验时返回零
#  * @throws 标记文件损坏时退出非零状态
#  */
validate_existing_marker() {
  local marker_file="$1"
  local header relative_path
  [[ -f "$marker_file" && ! -L "$marker_file" ]] || fail "托管标记不是普通文件：$marker_file"
  header="$(head -n 1 "$marker_file")"
  [[ "$header" == "LumaClip portable install v1" ]] || fail "无法识别托管标记：$marker_file"
  while IFS= read -r relative_path; do
    [[ -z "$relative_path" ]] && continue
    validate_manifest_path "$relative_path"
  done < <(awk '$1 == "file" && NF == 2 { print $2 }' "$marker_file")
}

# /**
#  * 读取已有安装的托管文件清单
#  *
#  * @param marker_file 托管标记文件
#  * @return 全局 old_managed_files 包含清单中的全部相对路径
#  */
load_existing_managed_files() {
  local marker_file="$1"
  local relative_path
  old_managed_files=()
  while IFS= read -r relative_path; do
    [[ -n "$relative_path" ]] || continue
    validate_manifest_path "$relative_path"
    old_managed_files+=("$relative_path")
  done < <(awk '$1 == "file" && NF == 2 { print $2 }' "$marker_file")
}

# /**
#  * 判断安装目录是否为空
#  *
#  * @param directory 待检查目录
#  * @return 目录没有任何普通、隐藏或符号链接条目时返回零
#  */
directory_is_empty() {
  local directory="$1"
  local entry
  for entry in "$directory"/* "$directory"/.[!.]* "$directory"/..?*; do
    [[ -e "$entry" || -L "$entry" ]] && return 1
  done
  return 0
}

# /**
#  * 检查安装目录是否可安全复用
#  *
#  * @return 目录为空或属于本安装器时返回零
#  * @throws 目录包含未知内容或不是目录时退出非零状态
#  */
validate_destination() {
  local marker_file="$install_dir/$managed_marker_name"
  local relative_path target
  if [[ ! -e "$install_dir" ]]; then
    return 0
  fi
  [[ -d "$install_dir" && ! -L "$install_dir" ]] || fail "安装目标不是普通目录：$install_dir"
  if [[ -e "$marker_file" ]]; then
    validate_existing_marker "$marker_file"
    load_existing_managed_files "$marker_file"
    validate_managed_directories
    for relative_path in "${release_files[@]}"; do
      target="$install_dir/$relative_path"
      if [[ -e "$target" || -L "$target" ]]; then
        if ! awk -v wanted="$relative_path" '
          $1 == "file" && NF == 2 && $2 == wanted { found = 1 }
          END { exit(found ? 0 : 1) }
        ' "$marker_file"; then
          fail "安装目标已有未托管的同名文件：$relative_path"
        fi
      fi
    done
    return 0
  fi
  directory_is_empty "$install_dir" || \
    fail "安装目标已有未托管文件，为避免覆盖请换目录：$install_dir"
}

# /**
#  * 校验目标相对路径经过的现有父目录均不是符号链接或普通文件
#  *
#  * @param relative_path 目标文件相对路径
#  * @return 现有父目录类型安全时返回零，发现异常时返回一
#  */
validate_install_parent_directories() {
  local relative_path="$1"
  local remaining current="$install_dir" component
  remaining="$(dirname "$relative_path")"
  [[ "$remaining" != "." ]] || return 0
  while :; do
    component="${remaining%%/*}"
    current="$current/$component"
    [[ ! -L "$current" ]] || return 1
    if [[ ! -e "$current" ]]; then
      return 0
    fi
    [[ -d "$current" ]] || return 1
    if [[ "$remaining" != */* ]]; then
      break
    fi
    remaining="${remaining#*/}"
  done
}

# /**
#  * 逐级创建目标父目录并记录本次新建的目录
#  *
#  * @param relative_path 目标文件相对路径
#  * @return 父目录存在且类型安全时返回零
#  */
ensure_install_parent_directories() {
  local relative_path="$1"
  local remaining current="$install_dir" component
  remaining="$(dirname "$relative_path")"
  [[ "$remaining" != "." ]] || return 0
  while :; do
    component="${remaining%%/*}"
    current="$current/$component"
    [[ ! -L "$current" ]] || fail "托管目录不能是符号链接：$current"
    if [[ ! -e "$current" ]]; then
      mkdir "$current" || fail "无法创建托管目录：$current"
      created_directories+=("$current")
    elif [[ ! -d "$current" ]]; then
      fail "托管目录被普通文件占用：$current"
    fi
    if [[ "$remaining" != */* ]]; then
      break
    fi
    remaining="${remaining#*/}"
  done
}

# /**
#  * 将新安装托管清单写入指定文件
#  *
#  * @param marker_file 待写入的清单路径
#  * @return 清单写入成功时返回零
#  */
write_marker_file() {
  local marker_file="$1"
  local relative_path
  {
    printf '%s\n' 'LumaClip portable install v1'
    printf '%s\n' 'platform unix'
    printf '%s\n' 'policy preserve-user-data'
    for relative_path in "${release_files[@]}"; do
      printf 'file %s\n' "$relative_path"
    done
  } > "$marker_file" || fail "无法写入安装托管清单：$marker_file"
}

# /**
#  * 在安装目录同级完整复制并逐文件校验新发布内容
#  *
#  * @return 新发布文件与新标记均已完整暂存时返回零
#  */
prepare_upgrade_stage() {
  local stage_parent relative_path source_file staged_file
  local copied_count=0 hook_value
  stage_parent="$(dirname "$install_dir")"
  upgrade_stage="$(mktemp -d "$stage_parent/.lumaclip-stage.XXXXXX")" || \
    fail "无法创建升级暂存目录：$stage_parent"
  for relative_path in "${release_files[@]}"; do
    source_file="$source_input/$relative_path"
    staged_file="$upgrade_stage/$relative_path"
    mkdir -p "$(dirname "$staged_file")" || fail "无法创建暂存子目录：$relative_path"
    cp -p "$source_file" "$staged_file" || fail "无法暂存发布文件：$relative_path"
    cmp -s "$source_file" "$staged_file" || fail "暂存发布文件校验失败：$relative_path"
    copied_count=$((copied_count + 1))
    # 发布 smoke 用该注入点验证暂存失败时旧安装保持不变
    hook_value="${LUMACLIP_TEST_INSTALL_FAIL_AFTER_COPY:-}"
    if [[ "$hook_value" =~ ^[0-9]+$ ]]; then
      hook_value=$((10#$hook_value))
      if ((copied_count >= hook_value)); then
        fail "测试注入：暂存复制在完成 $copied_count 个文件后失败"
      fi
    fi
  done
  chmod +x "$upgrade_stage/bin/lumaclip-native" "$upgrade_stage/install.sh" \
    "$upgrade_stage/start.sh" "$upgrade_stage/uninstall.sh" || \
    fail "无法设置暂存入口的可执行权限"
  if [[ "$platform_input" == "macos" ]]; then
    chmod +x "$upgrade_stage/bin/lumaclip-macos-pasteboard-helper" || \
      fail "无法设置暂存 macOS pasteboard helper 的可执行权限"
  fi
  for relative_path in "${release_files[@]}"; do
    staged_file="$upgrade_stage/$relative_path"
    [[ -f "$staged_file" && ! -L "$staged_file" ]] || \
      fail "暂存发布文件不是普通文件：$relative_path"
    cmp -s "$source_input/$relative_path" "$staged_file" || \
      fail "暂存发布文件最终校验失败：$relative_path"
  done
  write_marker_file "$upgrade_stage/$managed_marker_name"
  validate_existing_marker "$upgrade_stage/$managed_marker_name"
}

# /**
#  * 在切换前备份旧安装中实际存在的全部托管文件
#  *
#  * @return 备份完成或没有旧托管文件时返回零
#  */
backup_previous_files() {
  local relative_path target backup_file link_target
  backup_dir="$(mktemp -d "$(dirname "$install_dir")/.lumaclip-backup.XXXXXX")" || \
    fail "无法创建升级备份目录"
  backed_up_files=()
  if ((${#old_managed_files[@]} == 0)); then
    return 0
  fi
  for relative_path in "${old_managed_files[@]}"; do
    validate_manifest_path "$relative_path"
    validate_install_parent_directories "$relative_path" || \
      fail "托管路径的父目录不安全：$relative_path"
    target="$install_dir/$relative_path"
    if [[ -L "$target" ]]; then
      backup_file="$backup_dir/$relative_path"
      mkdir -p "$(dirname "$backup_file")" || fail "无法创建备份子目录：$relative_path"
      link_target="$(readlink "$target")" || fail "无法读取托管符号链接：$relative_path"
      ln -s "$link_target" "$backup_file" || fail "无法备份托管符号链接：$relative_path"
      backed_up_files+=("$relative_path")
    elif [[ -f "$target" ]]; then
      backup_file="$backup_dir/$relative_path"
      mkdir -p "$(dirname "$backup_file")" || fail "无法创建备份子目录：$relative_path"
      cp -p "$target" "$backup_file" || fail "无法备份托管文件：$relative_path"
      backed_up_files+=("$relative_path")
    elif [[ -e "$target" ]]; then
      fail "托管路径不是普通文件或符号链接：$relative_path"
    fi
  done
}

# /**
#  * 判断相对路径是否属于当前发布清单
#  *
#  * @param relative_path 待检查的相对路径
#  * @return 属于当前发布清单时返回零
#  */
is_release_file() {
  local relative_path="$1"
  local release_path
  for release_path in "${release_files[@]}"; do
    if [[ "$release_path" == "$relative_path" ]]; then
      return 0
    fi
  done
  return 1
}

# /**
#  * 将完整暂存的新发布文件切换到安装目录
#  *
#  * @return 所有托管文件切换成功时返回零
#  */
replace_release_files() {
  local relative_path target staged_file
  local replaced_count=0 hook_value
  installed_release_files=()
  for relative_path in "${release_files[@]}"; do
    ensure_install_parent_directories "$relative_path"
    target="$install_dir/$relative_path"
    staged_file="$upgrade_stage/$relative_path"
    [[ ! -d "$target" || -L "$target" ]] || \
      fail "托管路径意外变成目录：$relative_path"
    if [[ -L "$target" ]]; then
      rm -f -- "$target" || fail "无法替换托管符号链接：$relative_path"
    fi
    mv -f "$staged_file" "$target" || fail "无法替换托管文件：$relative_path"
    installed_release_files+=("$relative_path")
    replaced_count=$((replaced_count + 1))
    # 发布 smoke 用该注入点验证切换中途失败后的完整回滚
    hook_value="${LUMACLIP_TEST_INSTALL_FAIL_AFTER_REPLACE:-}"
    if [[ "$hook_value" =~ ^[0-9]+$ ]]; then
      hook_value=$((10#$hook_value))
      if ((replaced_count >= hook_value)); then
        fail "测试注入：文件替换在完成 $replaced_count 个文件后失败"
      fi
    fi
  done
}

# /**
#  * 删除旧清单中存在但新发布不再提供的托管文件
#  *
#  * @return 旧托管文件清理成功时返回零
#  */
remove_obsolete_managed_files() {
  local relative_path target
  if ((${#old_managed_files[@]} == 0)); then
    return 0
  fi
  for relative_path in "${old_managed_files[@]}"; do
    is_release_file "$relative_path" && continue
    validate_install_parent_directories "$relative_path" || \
      fail "托管路径的父目录不安全：$relative_path"
    target="$install_dir/$relative_path"
    if [[ -L "$target" || -f "$target" ]]; then
      rm -f -- "$target" || fail "无法清理旧托管文件：$relative_path"
    fi
  done
}

# /**
#  * 在切换失败时恢复旧托管文件与原有目录状态
#  *
#  * @return 全部恢复成功时返回零
#  */
rollback_install() {
  local relative_path target backup_file
  if ((${#installed_release_files[@]} > 0)); then
    for relative_path in "${installed_release_files[@]}"; do
      validate_install_parent_directories "$relative_path" || return 1
      target="$install_dir/$relative_path"
      if [[ -L "$target" || -f "$target" ]]; then
        rm -f -- "$target" || return 1
      fi
    done
  fi
  if ((${#backed_up_files[@]} > 0)); then
    for relative_path in "${backed_up_files[@]}"; do
      validate_install_parent_directories "$relative_path" || return 1
      target="$install_dir/$relative_path"
      backup_file="$backup_dir/$relative_path"
      if [[ -L "$target" ]]; then
        [[ -L "$backup_file" && "$(readlink "$target")" == "$(readlink "$backup_file")" ]] || \
          return 1
        rm -f -- "$backup_file" || return 1
      elif [[ -f "$target" ]]; then
        [[ -f "$backup_file" && ! -L "$backup_file" ]] && cmp -s "$target" "$backup_file" || \
          return 1
        rm -f -- "$backup_file" || return 1
      elif [[ -e "$target" ]]; then
        return 1
      else
        mv -f "$backup_file" "$target" || return 1
      fi
    done
  fi
  return 0
}

# /**
#  * 回滚时按创建顺序的逆序移除本次新建的空目录
#  *
#  * @return 不返回
#  */
cleanup_created_directories() {
  local index
  if ((${#created_directories[@]} > 0)); then
    for ((index = ${#created_directories[@]} - 1; index >= 0; index--)); do
      rmdir "${created_directories[$index]}" 2>/dev/null || true
    done
  fi
  if [[ "$install_dir_existed" == false && -n "$install_dir" ]]; then
    rmdir "$install_dir" 2>/dev/null || true
  fi
}

parse_arguments "$@"
platform_input="$(normalize_platform "$platform_input")"
release_files=(
  "bin/lumaclip-native"
  "README.md"
  "LICENSE-MIT"
  "LICENSE-APACHE"
  "docs/release.md"
  "docs/platform-capabilities.md"
  "docs/performance-benchmark.md"
  "install.sh"
  "start.sh"
  "uninstall.sh"
)
if [[ "$platform_input" == "linux" ]]; then
  release_files+=("share/applications/org.lumaclip.LumaClip.desktop")
fi
if [[ "$platform_input" == "macos" ]]; then
  release_files+=("bin/lumaclip-macos-pasteboard-helper")
fi
prepare_install_dir
acquire_install_lock
prepare_source
validate_source
validate_destination
[[ "$source_input" != "$install_dir" ]] || fail "安装源不能与安装目标相同；更新时请提供新的发布归档"
if [[ -d "$install_dir" ]]; then
  install_dir_existed=true
else
  mkdir "$install_dir" || fail "无法创建安装目录：$install_dir"
fi
prepare_upgrade_stage
backup_previous_files
rollback_active=true
replace_release_files
remove_obsolete_managed_files
mv -f "$upgrade_stage/$managed_marker_name" "$install_dir/$managed_marker_name" || \
  fail "无法切换安装托管标记"
rollback_active=false
echo "LumaClip 已安装到：$install_dir"
echo "启动命令：LUMACLIP_INSTALL_DIR='$install_dir' '$install_dir/start.sh'"
