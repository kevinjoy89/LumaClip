#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$script_dir/installed-clipboard-smoke-clipboard.sh"

test_root="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-installed-smoke-test.XXXXXX")"
fake_bin="$test_root/bin"
mkdir -p "$fake_bin"

# /**
#  * 删除测试夹具创建的临时目录
#  *
#  * @return 不返回
#  */
cleanup() {
  rm -rf "$test_root"
}
trap cleanup EXIT

# /**
#  * 创建可按场景返回结果的 xclip 外部命令夹具
#  *
#  * @return 返回零
#  */
create_fake_xclip() {
  cat > "$fake_bin/xclip" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

case "${FAKE_XCLIP_MODE:-}" in
  text)
    printf 'previous clipboard\n'
    ;;
  empty-owner)
    if [[ " $* " == *" -target TARGETS "* ]]; then
      echo 'Error: target TARGETS not available' >&2
    else
      echo 'Error: target STRING not available' >&2
    fi
    exit 1
    ;;
  modern-empty-owner)
    echo 'xclip: Error: There is no owner for the CLIPBOARD selection' >&2
    exit 1
    ;;
  owner-save-failure)
    if [[ " $* " == *" -target TARGETS "* ]]; then
      printf 'UTF8_STRING\n'
    else
      echo 'Error: conversion failed' >&2
      exit 1
    fi
    ;;
  display-failure)
    echo "Error: Can't open display" >&2
    exit 1
    ;;
  *)
    echo "unexpected fake xclip mode: ${FAKE_XCLIP_MODE:-}" >&2
    exit 1
    ;;
esac
EOF
  chmod +x "$fake_bin/xclip"
}

# /**
#  * 断言 xclip 快照函数返回指定状态并写入指定文本
#  *
#  * @param mode xclip 夹具场景
#  * @param expected_status 期望的快照状态
#  * @param expected_text 期望写入文件的文本
#  * @return 返回零
#  */
assert_xclip_snapshot() {
  local mode="$1"
  local expected_status="$2"
  local expected_text="$3"
  local output_file="$test_root/${mode}.txt"
  local actual_status=0
  rm -f "$output_file"
  FAKE_XCLIP_MODE="$mode" PATH="$fake_bin:$PATH" \
    linux_clipboard_snapshot "$output_file" || actual_status=$?
  [[ "$actual_status" -eq "$expected_status" ]] || {
    echo "${mode}: 快照状态为 ${actual_status}，期望 ${expected_status}" >&2
    return 1
  }
  if [[ -n "$expected_text" ]]; then
    printf '%s' "$expected_text" | cmp -s - "$output_file" || {
      echo "${mode}: 快照内容不匹配" >&2
      return 1
    }
  else
    [[ ! -e "$output_file" ]] || {
      echo "${mode}: 失败快照不应留下输出文件" >&2
      return 1
    }
  fi
}

create_fake_xclip
assert_xclip_snapshot text 0 $'previous clipboard\n'
[[ "$LUMACLIP_CLIPBOARD_COMMAND" == xclip ]] || {
  echo '文本快照未选择 xclip 恢复命令' >&2
  exit 1
}
assert_xclip_snapshot empty-owner 2 ''
[[ -z "$LUMACLIP_CLIPBOARD_COMMAND" ]] || {
  echo '没有 owner 时不应选择剪切板恢复命令' >&2
  exit 1
}
assert_xclip_snapshot modern-empty-owner 2 ''
assert_xclip_snapshot owner-save-failure 1 ''
assert_xclip_snapshot display-failure 1 ''
echo 'installed clipboard smoke clipboard handling tests passed'
