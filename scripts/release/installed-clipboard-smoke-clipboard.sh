#!/usr/bin/env bash

LUMACLIP_CLIPBOARD_COMMAND=""

# /**
#  * 判断 Linux 剪切板命令错误是否明确表示没有 selection owner
#
#  * @param error_text 剪切板命令的标准错误文本
#  * @return 没有 owner 时返回零，否则返回非零
#  */
linux_clipboard_error_means_no_owner() {
  local error_text="$1"
  local normalized_error
  normalized_error="$(printf '%s' "$error_text" | tr '[:upper:]' '[:lower:]')"
  [[ "$normalized_error" == *"no owner"* || \
    "$normalized_error" == *"target targets not available"* ]]
}

# /**
#  * 保存 Linux 剪切板文本并区分空 selection 与真实保存失败
#
#  * @param destination 保存剪切板文本的目标文件
#  * @return 保存成功返回零、没有 owner 返回二、真实失败返回一、没有工具返回三
#  */
linux_clipboard_snapshot() {
  local destination="$1"
  local error_file="${destination}.error"
  local text_error
  local targets_error
  LUMACLIP_CLIPBOARD_COMMAND=""
  rm -f -- "$destination" "$error_file"

  if command -v xclip >/dev/null 2>&1; then
    if xclip -selection clipboard -out >"$destination" 2>"$error_file"; then
      LUMACLIP_CLIPBOARD_COMMAND="xclip"
      rm -f -- "$error_file"
      return 0
    fi
    text_error="$(<"$error_file")"
    if xclip -selection clipboard -target TARGETS -out >/dev/null 2>"$error_file"; then
      rm -f -- "$destination" "$error_file"
      return 1
    fi
    targets_error="$(<"$error_file")"
    rm -f -- "$destination" "$error_file"
    if linux_clipboard_error_means_no_owner "$text_error" || \
      linux_clipboard_error_means_no_owner "$targets_error"; then
      return 2
    fi
    return 1
  fi

  if command -v xsel >/dev/null 2>&1; then
    if xsel --clipboard --output >"$destination" 2>"$error_file"; then
      LUMACLIP_CLIPBOARD_COMMAND="xsel"
      rm -f -- "$error_file"
      return 0
    fi
    text_error="$(<"$error_file")"
    rm -f -- "$destination" "$error_file"
    if linux_clipboard_error_means_no_owner "$text_error"; then
      return 2
    fi
    return 1
  fi

  return 3
}
