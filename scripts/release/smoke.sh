#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
archive="${1:-}"
expected_os="${2:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
paired_app_archive="${3:-}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lumaclip-smoke.XXXXXX")"
smoke_mount_dir=""

cleanup() {
  if [[ -n "$smoke_mount_dir" && -d "$smoke_mount_dir" ]]; then
    hdiutil detach "$smoke_mount_dir" -quiet 2>/dev/null || hdiutil detach "$smoke_mount_dir" -force -quiet 2>/dev/null || true
  fi
  rm -rf "$stage_dir"
}
trap cleanup EXIT

# /**
#  * 输出脚本用法并以参数错误退出
#  *
#  * @return 不返回
#  */
usage() {
  echo "用法：scripts/release/smoke.sh [tar.gz|dmg] [linux|darwin|macos] [app.tar.gz]" >&2
  exit 2
}

# /**
#  * 创建不依赖图形环境的最小发布归档夹具
#  *
#  * @return 夹具归档路径
#  */
create_fixture_archive() {
  local fixture_dir="$stage_dir/fixture"
  local fixture_archive="$stage_dir/lumaclip-fixture.tar.gz"
  mkdir -p "$fixture_dir/bin" "$fixture_dir/docs"
  cat > "$fixture_dir/bin/lumaclip-native" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" || "${1:-}" == "-V" ]]; then
  echo "lumaclip-native 0.1.0"
  exit 0
fi
exit 0
EOF
  chmod +x "$fixture_dir/bin/lumaclip-native"
  cp "$script_dir/../../README.md" "$fixture_dir/README.md"
  cp "$script_dir/../../LICENSE" "$fixture_dir/LICENSE"
  cp "$script_dir/../../docs/release.md" "$fixture_dir/docs/release.md"
  cp "$script_dir/../../docs/platform-capabilities.md" "$fixture_dir/docs/platform-capabilities.md"
  cp "$script_dir/../../docs/performance-benchmark.md" "$fixture_dir/docs/performance-benchmark.md"
  cp "$script_dir/install.sh" "$fixture_dir/install.sh"
  cp "$script_dir/start.sh" "$fixture_dir/start.sh"
  cp "$script_dir/uninstall.sh" "$fixture_dir/uninstall.sh"
  chmod +x "$fixture_dir/install.sh" "$fixture_dir/start.sh" "$fixture_dir/uninstall.sh"
  if [[ "$expected_os" == "linux" ]]; then
    mkdir -p "$fixture_dir/share/applications"
    cp "$script_dir/../../packaging/linux/org.lumaclip.LumaClip.desktop" \
      "$fixture_dir/share/applications/org.lumaclip.LumaClip.desktop"
  fi
  if [[ "$expected_os" == "darwin" || "$expected_os" == "macos" ]]; then
    cat > "$fixture_dir/bin/lumaclip-macos-pasteboard-helper" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
    chmod +x "$fixture_dir/bin/lumaclip-macos-pasteboard-helper"
  fi
  tar -C "$fixture_dir" -czf "$fixture_archive" .
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$stage_dir" && sha256sum "$(basename "$fixture_archive")" > "$(basename "$fixture_archive").sha256")
  else
    (cd "$stage_dir" && shasum -a 256 "$(basename "$fixture_archive")" > "$(basename "$fixture_archive").sha256")
  fi
  echo "$fixture_archive"
}

# /**
#  * 在隔离环境中执行安装生命周期 smoke
#  *
#  * @param package_archive 待验证的发布归档路径
#  * @param platform 归档目标平台名称
#  * @return 验证成功时返回零
#  * @throws 归档或生命周期契约不满足时退出非零状态
#  */
run_smoke() {
  local package_archive="$1"
  local platform="$2"
  local test_root="$stage_dir/runtime"
  local install_dir="$test_root/install"
  local home_dir="$test_root/home"
  local data_dir="$test_root/data"
  local sentinel="$install_dir/keep-user-file"
  local marker="$install_dir/.lumaclip-managed"
  local benchmark_doc="$install_dir/docs/performance-benchmark.md"
  local app_data_dir
  local history_file
  local settings_file
  local user_note
  local nested_temp_file
  local crash_secret='lumaclip-purge-secret-do-not-retain'
  local temporary_data_file
  local linux_bin="$test_root/linux-bin"
  local session_error
  local -a crash_temporary_files=(
    "history.tmp.4242.1700000000000000000.7"
    "history.recovery.tmp.4242.1700000000000000001.8"
    "settings.tmp.4242.1700000000000000002.9"
  )
  local -a retained_temporary_lookalikes=(
    "history.tmp.user-note"
    "history.tmp.4242.not-nanos.7"
    "history.tmp.4242.1700000000000000000.7.extra"
    "history.recovery.tmp.4242.1700000000000000001.8.extra"
    "settings.tmp.4242.1700000000000000002"
    "settings.tmp.4242.1700000000000000002.9.extra"
  )
  local -a data_files=(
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
  mkdir -p "$home_dir" "$data_dir"
  if [[ "$(uname -s | tr '[:upper:]' '[:lower:]')" == "darwin" ]]; then
    app_data_dir="$home_dir/Library/Application Support/LumaClip"
  else
    app_data_dir="$data_dir/LumaClip"
  fi
  history_file="$app_data_dir/history"
  settings_file="$app_data_dir/settings"
  user_note="$app_data_dir/keep-user-note"
  nested_temp_file="$app_data_dir/nested/history.tmp.900.1000.11"

  bash "$script_dir/verify.sh" "$package_archive" "$platform"
  if [[ "$platform" == "linux" ]]; then
    DISPLAY=:99 \
      LUMACLIP_INSTALL_DIR="$install_dir" \
      HOME="$home_dir" \
      XDG_DATA_HOME="$data_dir" \
      bash "$script_dir/install.sh" "$package_archive"
  else
    LUMACLIP_INSTALL_DIR="$install_dir" \
      HOME="$home_dir" \
      XDG_DATA_HOME="$data_dir" \
      bash "$script_dir/install.sh" "$package_archive"
  fi
  [[ -x "$install_dir/bin/lumaclip-native" ]] || {
    echo "smoke 安装后缺少可执行入口" >&2
    return 1
  }
  if [[ "$platform" == "darwin" || "$platform" == "macos" ]]; then
    [[ -f "$install_dir/bin/lumaclip-macos-pasteboard-helper" && \
      -x "$install_dir/bin/lumaclip-macos-pasteboard-helper" ]] || {
      echo "smoke 安装后缺少可执行的 macOS pasteboard helper" >&2
      return 1
    }
    grep -Fqx 'file bin/lumaclip-macos-pasteboard-helper' "$marker" >/dev/null || {
      echo "smoke 安装托管清单缺少 macOS pasteboard helper" >&2
      return 1
    }
  fi
  [[ -f "$install_dir/LICENSE" && ! -e "$install_dir/LICENSE-APACHE" && ! -e "$install_dir/LICENSE-MIT" ]] || {
    echo "smoke 安装后许可文件不符合单 MIT 约定" >&2
    return 1
  }
  grep -Fqx 'file LICENSE' "$marker" >/dev/null || {
    echo "smoke 安装托管清单缺少 LICENSE" >&2
    return 1
  }
  [[ -f "$benchmark_doc" ]] || {
    echo "smoke 安装后缺少性能基准文档" >&2
    return 1
  }
  grep -Fqx 'file docs/performance-benchmark.md' "$marker" >/dev/null || {
    echo "smoke 安装托管清单缺少性能基准文档" >&2
    return 1
  }
  printf '%s\n' 'user data must survive reinstall and uninstall' > "$sentinel"

  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$install_dir/start.sh" --version | grep -Fx 'lumaclip-native 0.1.0' >/dev/null
  mkdir -p "$linux_bin"
  printf '#!/usr/bin/env bash\nprintf "Linux\\n"\n' > "$linux_bin/uname"
  chmod +x "$linux_bin/uname"
  wayland_output="$(env -u DISPLAY WAYLAND_DISPLAY=wayland-lumaclip \
    PATH="$linux_bin:$PATH" \
    LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$install_dir/start.sh" --version 2>&1)"
  grep -Fx 'lumaclip-native 0.1.0' <<<"$wayland_output" >/dev/null || {
    echo "Wayland 会话下 start.sh 未能启动版本入口：$wayland_output" >&2
    return 1
  }
  grep -F '当前检测到 Wayland' <<<"$wayland_output" >/dev/null || {
    echo "Wayland 会话下 start.sh 缺少能力降级提示：$wayland_output" >&2
    return 1
  }
  if session_error="$(env -u DISPLAY -u WAYLAND_DISPLAY \
    PATH="$linux_bin:$PATH" \
    LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$install_dir/start.sh" 2>&1)"; then
    echo "Linux 缺少显示环境时仍启动了应用" >&2
    return 1
  fi
  if ! grep -F 'DISPLAY' <<<"$session_error" >/dev/null; then
    echo "Linux 缺少显示环境时的错误提示不清晰：$session_error" >&2
    return 1
  fi
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/install.sh" "$package_archive"
  [[ -f "$sentinel" ]] || {
    echo "重复安装覆盖了非托管文件" >&2
    return 1
  }
  [[ -f "$install_dir/LICENSE" && ! -e "$install_dir/LICENSE-APACHE" && ! -e "$install_dir/LICENSE-MIT" ]] || {
    echo "smoke 安装后许可文件不符合单 MIT 约定" >&2
    return 1
  }
  grep -Fqx 'file LICENSE' "$marker" >/dev/null || {
    echo "smoke 安装托管清单缺少 LICENSE" >&2
    return 1
  }
  [[ -f "$benchmark_doc" ]] || {
    echo "重复安装后缺少性能基准文档" >&2
    return 1
  }
  grep -Fqx 'file docs/performance-benchmark.md' "$marker" >/dev/null || {
    echo "重复安装后的托管清单缺少性能基准文档" >&2
    return 1
  }
  if [[ "$platform" == "darwin" || "$platform" == "macos" ]]; then
    [[ -f "$install_dir/bin/lumaclip-macos-pasteboard-helper" && \
      -x "$install_dir/bin/lumaclip-macos-pasteboard-helper" ]] || {
      echo "重复安装后缺少可执行的 macOS pasteboard helper" >&2
      return 1
    }
    grep -Fqx 'file bin/lumaclip-macos-pasteboard-helper' "$marker" >/dev/null || {
      echo "重复安装后的托管清单缺少 macOS pasteboard helper" >&2
      return 1
    }
  fi

  mkdir -p "$(dirname "$history_file")"
  for data_file in "${data_files[@]}"; do
    printf '%s\n' "known application data must survive default uninstall: $data_file" > "$app_data_dir/$data_file"
  done
  printf '%s\n' 'version=1' 'auto_paste_enabled=false' > "$settings_file"
  printf '%s\n' 'unrelated user data must survive explicit purge' > "$user_note"
  mkdir -p "$(dirname "$nested_temp_file")"
  printf '%s\n' 'nested user data must survive because cleanup is not recursive' \
    > "$nested_temp_file"
  for temporary_data_file in "${crash_temporary_files[@]}"; do
    printf '%s\n' "$crash_secret" > "$app_data_dir/$temporary_data_file"
  done
  for temporary_data_file in "${retained_temporary_lookalikes[@]}"; do
    printf '%s\n' 'user data with a temporary-looking name must survive' \
      > "$app_data_dir/$temporary_data_file"
  done
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$install_dir/uninstall.sh"
  [[ ! -e "$install_dir/bin/lumaclip-native" ]] || {
    echo "卸载后仍有托管入口" >&2
    return 1
  }
  if [[ "$platform" == "darwin" || "$platform" == "macos" ]]; then
    [[ ! -e "$install_dir/bin/lumaclip-macos-pasteboard-helper" ]] || {
      echo "卸载后仍保留 macOS pasteboard helper" >&2
      return 1
    }
  fi
  [[ ! -e "$benchmark_doc" ]] || {
    echo "卸载后仍保留性能基准文档" >&2
    return 1
  }
  [[ -f "$sentinel" && -f "$user_note" ]] || {
    echo "卸载破坏了非托管文件或用户数据" >&2
    return 1
  }
  for data_file in "${data_files[@]}"; do
    [[ -f "$app_data_dir/$data_file" ]] || {
      echo "默认卸载未保留历史或设置文件：$data_file" >&2
      return 1
    }
  done
  for temporary_data_file in "${crash_temporary_files[@]}"; do
    [[ -f "$app_data_dir/$temporary_data_file" ]] || {
      echo "默认卸载未保留崩溃临时文件：$temporary_data_file" >&2
      return 1
    }
  done
  grep -Fqx 'auto_paste_enabled=false' "$settings_file" >/dev/null || {
    echo "默认卸载破坏了设置文件内容" >&2
    return 1
  }
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/uninstall.sh"
  for data_file in "${data_files[@]}"; do
    [[ -f "$app_data_dir/$data_file" ]] || {
      echo "安装目录缺失时的默认卸载未保留历史或设置文件：$data_file" >&2
      return 1
    }
  done
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/uninstall.sh" --purge-data
  [[ -f "$sentinel" && -f "$user_note" ]] || {
    echo "无托管标记卸载删除了非托管文件或用户数据" >&2
    return 1
  }
  for data_file in "${data_files[@]}"; do
    [[ ! -e "$app_data_dir/$data_file" ]] || {
      echo "显式清理后仍保留已知历史或设置文件：$data_file" >&2
      return 1
    }
  done
  for temporary_data_file in "${crash_temporary_files[@]}"; do
    [[ ! -e "$app_data_dir/$temporary_data_file" && ! -L "$app_data_dir/$temporary_data_file" ]] || {
      echo "显式清理后仍保留原子写崩溃临时文件：$temporary_data_file" >&2
      return 1
    }
  done
  if grep -R -F "$crash_secret" "$app_data_dir" >/dev/null 2>&1; then
    echo "显式清理后数据目录仍包含崩溃临时文件中的敏感内容" >&2
    return 1
  fi
  for temporary_data_file in "${retained_temporary_lookalikes[@]}"; do
    [[ -f "$app_data_dir/$temporary_data_file" ]] || {
      echo "显式清理误删了仅形似的用户文件：$temporary_data_file" >&2
      return 1
    }
  done
  [[ -f "$nested_temp_file" ]] || {
    echo "显式清理递归进入了数据子目录或误删嵌套用户文件" >&2
    return 1
  }
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/uninstall.sh" --purge-data
  [[ -f "$sentinel" && -f "$user_note" ]] || {
    echo "重复显式清理删除了非托管文件或用户数据" >&2
    return 1
  }
  for data_file in "${data_files[@]}"; do
    [[ ! -e "$app_data_dir/$data_file" ]] || {
      echo "重复显式清理不幂等，仍保留已知历史或设置文件：$data_file" >&2
      return 1
    }
  done
  printf '%s\n' 'history can be purged after the install directory was removed' > "$history_file"
  printf '%s\n' 'version=1' 'auto_paste_enabled=false' > "$settings_file"
  LUMACLIP_INSTALL_DIR="$test_root/missing-install" HOME="$home_dir" XDG_DATA_HOME="$data_dir" \
    bash "$script_dir/uninstall.sh" --purge-data
  [[ ! -e "$history_file" && ! -e "$settings_file" && -f "$user_note" ]] || {
    echo "安装目录已删除时显式清理行为不符合约定" >&2
    return 1
  }
  echo "发布生命周期 smoke 通过：$package_archive"
}

# /**
#  * 验证显式清理拒绝经过符号链接访问数据目录或已知文件
#  *
#  * @return 符号链接目标保持不变时返回零
#  */
verify_purge_symlink_boundaries() {
  local root="$stage_dir/purge-symlink"
  local outside_dir="$root/outside"
  local home_dir="$root/home"
  local xdg_data_dir="$root/xdg-data"
  local missing_install="$root/missing-install"
  local data_dir
  local data_parent
  local purge_error
  local system_name="$(uname -s | tr '[:upper:]' '[:lower:]')"
  if [[ "$system_name" == "darwin" ]]; then
    data_dir="$home_dir/Library/Application Support/LumaClip"
    data_parent="$home_dir/Library/Application Support"
  else
    data_dir="$xdg_data_dir/LumaClip"
    data_parent="$xdg_data_dir"
  fi
  mkdir -p "$outside_dir" "$home_dir" "$xdg_data_dir" "$data_parent"
  printf '%s\n' 'outside-history' > "$outside_dir/history"
  printf '%s\n' 'outside-settings' > "$outside_dir/settings"

  # 数据目录本身是符号链接时必须拒绝清理且不触碰目标
  ln -s "$outside_dir" "$data_dir"
  if purge_error="$(LUMACLIP_INSTALL_DIR="$missing_install" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" --purge-data 2>&1)"; then
    echo "显式清理接受了符号链接数据目录" >&2
    return 1
  fi
  if ! grep -F '符号链接' <<<"$purge_error" >/dev/null; then
    echo "符号链接数据目录的拒绝原因不清晰：$purge_error" >&2
    return 1
  fi
  [[ -f "$outside_dir/history" && -f "$outside_dir/settings" ]] || {
    echo "显式清理通过符号链接删除了数据目录目标" >&2
    return 1
  }
  rm -f -- "$data_dir"

  # 已知文件是符号链接时必须拒绝，且不得跟随链接或部分清理
  mkdir -p "$data_dir"
  printf '%s\n' 'outside-target' > "$outside_dir/target"
  printf '%s\n' 'inside-history' > "$data_dir/history"
  ln -s "$outside_dir/target" "$data_dir/settings"
  if purge_error="$(LUMACLIP_INSTALL_DIR="$missing_install" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" --purge-data 2>&1)"; then
    echo "显式清理接受了符号链接数据文件" >&2
    return 1
  fi
  if ! grep -F '符号链接' <<<"$purge_error" >/dev/null; then
    echo "符号链接数据文件的拒绝原因不清晰：$purge_error" >&2
    return 1
  fi
  [[ -L "$data_dir/settings" && -f "$outside_dir/target" && -f "$data_dir/history" ]] || {
    echo "显式清理跟随或部分删除了符号链接数据文件" >&2
    return 1
  }
  if [[ "$(cat "$outside_dir/target")" != "outside-target" ]]; then
    echo "显式清理修改了符号链接指向的文件" >&2
    return 1
  fi
  rm -f -- "$data_dir/settings"

  # 原子写临时文件是符号链接、目录或特殊文件时必须在删除任何内容前失败
  printf '%s\n' 'existing-history-must-survive-preflight' > "$data_dir/history"
  printf '%s\n' 'existing-temp-history-must-survive-preflight' \
    > "$data_dir/history.tmp.500.600.7"
  printf '%s\n' 'user-lookalike-must-survive-preflight' \
    > "$data_dir/history.tmp.user-note"
  ln -s "$outside_dir/target" "$data_dir/settings.tmp.700.800.9"
  if purge_error="$(LUMACLIP_INSTALL_DIR="$missing_install" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" --purge-data 2>&1)"; then
    echo "显式清理接受了符号链接原子写临时文件" >&2
    return 1
  fi
  if ! grep -F '符号链接' <<<"$purge_error" >/dev/null; then
    echo "符号链接原子写临时文件的拒绝原因不清晰：$purge_error" >&2
    return 1
  fi
  [[ -f "$data_dir/history" && -f "$data_dir/history.tmp.500.600.7" && \
    -f "$data_dir/history.tmp.user-note" && -L "$data_dir/settings.tmp.700.800.9" ]] || {
    echo "原子写临时文件符号链接预检失败前发生了部分清理" >&2
    return 1
  }
  rm -f -- "$data_dir/settings.tmp.700.800.9"

  mkdir -p "$data_dir/history.recovery.tmp.701.801.10"
  if purge_error="$(LUMACLIP_INSTALL_DIR="$missing_install" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" --purge-data 2>&1)"; then
    echo "显式清理接受了目录形式的原子写临时路径" >&2
    return 1
  fi
  if ! grep -F '不是普通文件' <<<"$purge_error" >/dev/null; then
    echo "目录形式原子写临时路径的拒绝原因不清晰：$purge_error" >&2
    return 1
  fi
  [[ -f "$data_dir/history" && -f "$data_dir/history.tmp.500.600.7" ]] || {
    echo "原子写临时目录预检失败前发生了部分清理" >&2
    return 1
  }
  rmdir "$data_dir/history.recovery.tmp.701.801.10"

  mkfifo "$data_dir/settings.tmp.702.802.11"
  if purge_error="$(LUMACLIP_INSTALL_DIR="$missing_install" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" --purge-data 2>&1)"; then
    echo "显式清理接受了非普通文件形式的原子写临时路径" >&2
    return 1
  fi
  if ! grep -F '不是普通文件' <<<"$purge_error" >/dev/null; then
    echo "非普通文件原子写临时路径的拒绝原因不清晰：$purge_error" >&2
    return 1
  fi
  [[ -f "$data_dir/history" && -f "$data_dir/history.tmp.500.600.7" ]] || {
    echo "原子写临时普通文件预检失败前发生了部分清理" >&2
    return 1
  }
}

# /**
#  * 验证旧托管清单升级与无清单卸载的安全边界
#  *
#  * @param package_archive 待验证发布归档
#  * @return 兼容行为与未知文件保留符合约定时返回零
#  */
verify_legacy_install_compatibility() {
  local package_archive="$1"
  local root="$stage_dir/legacy-compat"
  local install_dir="$root/install"
  local marker="$install_dir/.lumaclip-managed"
  local benchmark_doc="$install_dir/docs/performance-benchmark.md"
  local obsolete_doc="$install_dir/docs/obsolete-managed.md"
  local sentinel="$install_dir/keep-user-file"
  local no_marker_dir="$root/no-marker-install"
  local no_marker_doc="$no_marker_dir/docs/performance-benchmark.md"
  local no_marker_sentinel="$no_marker_dir/keep-user-file"
  local uninstall_error
  mkdir -p "$root"

  LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null
  printf '%s\n' 'managed by previous release' > "$obsolete_doc"
  printf 'file docs/obsolete-managed.md\n' >> "$marker"
  awk '$0 != "file docs/performance-benchmark.md"' "$marker" > "$marker.next"
  mv -f "$marker.next" "$marker"
  rm -f "$benchmark_doc"
  printf '%s\n' 'unknown user file' > "$sentinel"
  LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null
  [[ -f "$benchmark_doc" && ! -e "$obsolete_doc" && -f "$sentinel" ]] || {
    echo "旧托管清单升级未补装性能文档、清理旧托管文件或保留用户文件" >&2
    return 1
  }
  grep -Fqx 'file docs/performance-benchmark.md' "$marker" >/dev/null || {
    echo "旧托管清单升级后的清单缺少性能基准文档" >&2
    return 1
  }
  if grep -Fqx 'file docs/obsolete-managed.md' "$marker" >/dev/null; then
    echo "旧托管清单中的过期文件未被移除" >&2
    return 1
  fi

  mkdir -p "$no_marker_dir/docs"
  printf '%s\n' 'legacy managed copy without marker' > "$no_marker_doc"
  printf '%s\n' 'unknown user file' > "$no_marker_sentinel"
  if uninstall_error="$(LUMACLIP_INSTALL_DIR="$no_marker_dir" \
    bash "$script_dir/uninstall.sh" 2>&1)"; then
    echo "无托管标记但仍有性能基准文档时卸载器没有停止" >&2
    return 1
  fi
  if ! grep -F '缺少托管标记' <<<"$uninstall_error" >/dev/null; then
    echo "无托管标记卸载的失败原因不清晰：$uninstall_error" >&2
    return 1
  fi
  [[ -f "$no_marker_doc" && -f "$no_marker_sentinel" ]] || {
    echo "无托管标记卸载停止前删除了文件" >&2
    return 1
  }
}

# /**
#  * 断言升级过程没有在安装目录或其父目录遗留临时 staging 与备份目录
#  *
#  * @param root 测试根目录
#  * @param install_dir 安装目录
#  * @return 无残留时返回零
#  */
assert_no_upgrade_staging_residue() {
  local root="$1"
  local install_dir="$2"
  local residue
  residue="$(find "$root" -mindepth 1 -maxdepth 1 \
    \( -name '.lumaclip-stage.*' -o -name '.lumaclip-backup.*' \) -print)" || {
    echo "无法检查升级临时目录残留" >&2
    return 1
  }
  if [[ -n "$residue" ]]; then
    echo "升级后遗留临时 staging 或备份目录：$residue" >&2
    return 1
  fi
  residue="$(find "$install_dir" -mindepth 1 \
    \( -name '.lumaclip-stage.*' -o -name '.lumaclip-backup.*' \
    -o -name '.lumaclip-managed.tmp*' \) -print)" || {
    echo "无法检查安装目录内的升级临时文件残留" >&2
    return 1
  }
  if [[ -n "$residue" ]]; then
    echo "升级在安装目录内遗留临时文件：$residue" >&2
    return 1
  fi
}

# /**
#  * 验证升级暂存或切换失败时保留旧安装、标记与可重试性
#  *
#  * @param base_archive 初始发布归档
#  * @return 故障回滚、重试和幂等升级符合约定时返回零
#  */
verify_upgrade_failure_retry() {
  local base_archive="$1"
  local root="$stage_dir/upgrade-failure"
  local install_dir="$root/install"
  local home_dir="$root/home"
  local xdg_data_dir="$root/xdg-data"
  local marker="$install_dir/.lumaclip-managed"
  local sentinel="$install_dir/keep-user-file"
  local upgrade_source="$root/upgrade-source"
  local upgrade_archive="$stage_dir/lumaclip-upgrade.tar.gz"
  local upgrade_error old_version new_version
  mkdir -p "$root" "$home_dir" "$xdg_data_dir" "$upgrade_source"
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/install.sh" "$base_archive" >/dev/null
  printf '%s\n' 'user file must survive failed and repeated upgrades' > "$sentinel"
  old_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$old_version" == "lumaclip-native 0.1.0" ]] || {
    echo "升级测试的初始版本不符合预期：$old_version" >&2
    return 1
  }

  tar -xzf "$base_archive" -C "$upgrade_source"
  cat > "$upgrade_source/bin/lumaclip-native" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" || "${1:-}" == "-V" ]]; then
  echo "lumaclip-native 0.1.1"
  exit 0
fi
exit 0
EOF
  chmod +x "$upgrade_source/bin/lumaclip-native"
  printf '%s\n' 'upgrade release must be active only after a successful retry' \
    > "$upgrade_source/README.md"
  tar -C "$upgrade_source" -czf "$upgrade_archive" .
  write_checksum "$upgrade_archive"

  if upgrade_error="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" LUMACLIP_TEST_INSTALL_FAIL_AFTER_COPY=2 \
    bash "$script_dir/install.sh" "$upgrade_archive" 2>&1)"; then
    echo "注入暂存复制失败后升级仍然成功" >&2
    return 1
  fi
  [[ -f "$marker" && -f "$sentinel" && -x "$install_dir/bin/lumaclip-native" ]] || {
    echo "暂存复制失败破坏了旧托管标记、入口或用户文件：$upgrade_error" >&2
    return 1
  }
  old_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$old_version" == "lumaclip-native 0.1.0" ]] || {
    echo "暂存复制失败后旧版本不可用：$old_version" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"

  if upgrade_error="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" LUMACLIP_TEST_INSTALL_FAIL_AFTER_REPLACE=2 \
    bash "$script_dir/install.sh" "$upgrade_archive" 2>&1)"; then
    echo "注入文件替换失败后升级仍然成功" >&2
    return 1
  fi
  [[ -f "$marker" && -f "$sentinel" && -x "$install_dir/bin/lumaclip-native" ]] || {
    echo "文件替换失败破坏了旧托管标记、入口或用户文件：$upgrade_error" >&2
    return 1
  }
  old_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$old_version" == "lumaclip-native 0.1.0" ]] || {
    echo "文件替换失败后未恢复旧版本：$old_version" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"

  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/install.sh" "$upgrade_archive" >/dev/null
  new_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$new_version" == "lumaclip-native 0.1.1" && -f "$marker" && -f "$sentinel" ]] || {
    echo "升级失败后的重试未安装新版本或破坏了用户文件" >&2
    return 1
  }
  grep -Fqx 'file bin/lumaclip-native' "$marker" >/dev/null || {
    echo "重试升级后的托管标记内容不完整" >&2
    return 1
  }
  grep -Fqx 'upgrade release must be active only after a successful retry' \
    "$install_dir/README.md" >/dev/null || {
    echo "重试升级后没有切换到新发布文件" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"

  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/install.sh" "$upgrade_archive" >/dev/null
  new_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$new_version" == "lumaclip-native 0.1.1" && -f "$marker" && -f "$sentinel" ]] || {
    echo "重复升级不幂等或破坏了用户文件" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"
}

# /**
#  * 等待并发测试同步文件出现
#  *
#  * @param file_path 待等待的文件路径
#  * @param max_attempts 最大轮询次数，每次等待 0.1 秒
#  * @return 文件在超时前出现时返回零
#  */
wait_for_file() {
  local file_path="$1"
  local max_attempts="${2:-100}"
  local attempt=0
  while [[ ! -e "$file_path" && "$attempt" -lt "$max_attempts" ]]; do
    sleep 0.1
    attempt=$((attempt + 1))
  done
  [[ -e "$file_path" ]]
}

# /**
#  * 基于基础归档创建带版本标识与可控校验延迟的升级归档
#  *
#  * @param base_archive 基础发布归档
#  * @param source_dir 解压并改写后的源目录
#  * @param archive_path 目标升级归档
#  * @param version 发布版本号
#  * @return 归档与校验文件创建成功时返回零
#  */
create_concurrent_upgrade_archive() {
  local base_archive="$1"
  local source_dir="$2"
  local archive_path="$3"
  local version="$4"
  mkdir -p "$source_dir"
  tar -xzf "$base_archive" -C "$source_dir"
  cat > "$source_dir/bin/lumaclip-native" <<EOF
#!/usr/bin/env bash
if [[ "\${1:-}" == "--version" || "\${1:-}" == "-V" ]]; then
  if [[ -n "\${LUMACLIP_TEST_VERSION_READY_FILE:-}" ]]; then
    printf '%s\n' "\$\$" > "\$LUMACLIP_TEST_VERSION_READY_FILE"
  fi
  if [[ -n "\${LUMACLIP_TEST_VERSION_DELAY:-}" ]]; then
    sleep "\$LUMACLIP_TEST_VERSION_DELAY"
  fi
  echo "lumaclip-native $version"
  exit 0
fi
exit 0
EOF
  chmod +x "$source_dir/bin/lumaclip-native"
  printf 'concurrent release version %s\n' "$version" > "$source_dir/README.md"
  printf 'performance benchmark for concurrent release %s\n' "$version" \
    > "$source_dir/docs/performance-benchmark.md"
  tar -C "$source_dir" -czf "$archive_path" .
  write_checksum "$archive_path"
}

# /**
#  * 验证并发安装与卸载通过稳定路径独占锁互斥且不破坏已提交版本
#  *
#  * @param base_archive 基础发布归档
#  * @return 单版本完整落地、用户文件保留、崩溃后可重试且无临时目录残留时返回零
#  */
verify_concurrent_install_lock() {
  local base_archive="$1"
  local root="$stage_dir/concurrent-install"
  local install_dir="$root/install"
  local home_dir="$root/home"
  local xdg_data_dir="$root/xdg-data"
  local alias_parent="$root/alias-parent"
  local alias_install_dir="$alias_parent/install"
  local marker="$install_dir/.lumaclip-managed"
  local sentinel="$install_dir/keep-user-file"
  local archive_a="$stage_dir/lumaclip-concurrent-0.2.0.tar.gz"
  local archive_b="$stage_dir/lumaclip-concurrent-0.3.0.tar.gz"
  local ready_install_a="$root/ready-install-a"
  local ready_install_b="$root/ready-install-b"
  local ready_uninstall="$root/ready-uninstall"
  local ready_crash="$root/ready-crash"
  local log_a="$root/install-a.log"
  local log_b="$root/install-b.log"
  local uninstall_output loser_log installed_version retry_output
  local winner_source winner_version
  local pid_a pid_b pid_c status_a status_b status_c
  local crash_child_pid release_file marker_line retry_attempt=0 retry_ok=false
  local lock_file
  local -a lock_files=()
  local lock_error='另一个安装或卸载正在进行，请稍后重试'
  mkdir -p "$root" "$home_dir" "$xdg_data_dir"
  create_concurrent_upgrade_archive "$base_archive" "$root/source-a" "$archive_a" '0.2.0'
  create_concurrent_upgrade_archive "$base_archive" "$root/source-b" "$archive_b" '0.3.0'
  ln -s "$root" "$alias_parent"

  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/install.sh" "$base_archive" >/dev/null
  printf '%s\n' 'user file must survive concurrent install and uninstall' > "$sentinel"

  # 先让 0.2.0 持锁进入源校验，再通过符号链接父路径并发启动 0.3.0
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_READY_FILE="$ready_install_a" LUMACLIP_TEST_VERSION_DELAY=2 \
    bash "$script_dir/install.sh" "$archive_a" >"$log_a" 2>&1 &
  pid_a=$!
  if ! wait_for_file "$ready_install_a"; then
    echo "并发安装测试的持锁进程未进入版本校验" >&2
    kill "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  LUMACLIP_INSTALL_DIR="$alias_install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_READY_FILE="$ready_install_b" LUMACLIP_TEST_VERSION_DELAY=2 \
    bash "$script_dir/install.sh" "$archive_b" >"$log_b" 2>&1 &
  pid_b=$!
  if wait "$pid_b"; then status_b=0; else status_b=$?; fi
  if ! kill -0 "$pid_a" 2>/dev/null; then
    echo "并发安装的失败者没有在持锁安装完成前快速返回" >&2
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  if wait "$pid_a"; then status_a=0; else status_a=$?; fi
  if [[ "$status_a" -eq 0 && "$status_b" -eq 0 ]]; then
    echo "并发安装两个版本都成功，安装目录缺少跨进程互斥" >&2
    return 1
  fi
  if [[ "$status_a" -ne 0 && "$status_b" -ne 0 ]]; then
    echo "并发安装两个版本都失败：A=$status_a B=$status_b" >&2
    return 1
  fi
  if [[ "$status_a" -eq 0 ]]; then
    winner_source="$root/source-a"
    winner_version='0.2.0'
    loser_log="$log_b"
  else
    winner_source="$root/source-b"
    winner_version='0.3.0'
    loser_log="$log_a"
  fi
  if ! grep -F "$lock_error" "$loser_log" >/dev/null; then
    echo "并发安装失败者没有给出固定的取锁失败提示：$(cat "$loser_log")" >&2
    return 1
  fi
  installed_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$install_dir/start.sh" --version)"
  [[ "$installed_version" == "lumaclip-native $winner_version" ]] || {
    echo "并发安装后入口版本与胜出版本不一致：$installed_version" >&2
    return 1
  }
  grep -Fqx 'LumaClip portable install v1' "$marker" >/dev/null || {
    echo "并发安装后托管标记无效" >&2
    return 1
  }
  grep -Fqx 'file bin/lumaclip-native' "$marker" >/dev/null || {
    echo "并发安装后托管标记缺少入口清单" >&2
    return 1
  }
  grep -Fqx "concurrent release version $winner_version" "$install_dir/README.md" >/dev/null || {
    echo "并发安装后 README 与胜出版本不一致" >&2
    return 1
  }
  [[ -f "$sentinel" ]] || {
    echo "并发安装删除了用户文件" >&2
    return 1
  }
  while IFS= read -r marker_line; do
    if [[ "$marker_line" != "file "* ]]; then
      continue
    fi
    release_file="${marker_line#file }"
    [[ -f "$install_dir/$release_file" && ! -L "$install_dir/$release_file" ]] || {
      echo "并发安装后缺少托管文件：$release_file" >&2
      return 1
    }
    cmp -s "$winner_source/$release_file" "$install_dir/$release_file" || {
      echo "并发安装留下了混合版本文件：$release_file" >&2
      return 1
    }
  done < "$marker"
  assert_no_upgrade_staging_residue "$root" "$install_dir"

  # 安装持锁期间并发卸载必须快速失败且不得删除托管文件
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_READY_FILE="$ready_uninstall" LUMACLIP_TEST_VERSION_DELAY=2 \
    bash "$script_dir/install.sh" "$archive_a" >"$root/install-uninstall.log" 2>&1 &
  pid_a=$!
  if ! wait_for_file "$ready_uninstall"; then
    echo "并发卸载测试的持锁安装未进入版本校验" >&2
    kill "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  if uninstall_output="$(LUMACLIP_INSTALL_DIR="$alias_install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" 2>&1)"; then
    echo "安装持锁期间并发卸载仍然成功" >&2
    kill "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  if ! grep -F "$lock_error" <<<"$uninstall_output" >/dev/null; then
    echo "并发卸载没有给出固定的取锁失败提示：$uninstall_output" >&2
    kill "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  [[ -f "$marker" && -x "$install_dir/bin/lumaclip-native" && -f "$sentinel" ]] || {
    echo "并发卸载破坏了正在升级的安装或用户文件" >&2
    kill "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  }
  if wait "$pid_a"; then status_a=0; else status_a=$?; fi
  [[ "$status_a" -eq 0 ]] || {
    echo "并发卸载失败后原升级安装未成功完成" >&2
    return 1
  }
  installed_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$install_dir/start.sh" --version)"
  [[ "$installed_version" == 'lumaclip-native 0.2.0' && -f "$sentinel" ]] || {
    echo "并发卸载测试后的安装版本或用户文件不符合预期" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"

  # 强杀持锁安装后，即使其子进程仍存活，旧锁也不得阻塞后续安装
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_READY_FILE="$ready_crash" LUMACLIP_TEST_VERSION_DELAY=5 \
    bash "$script_dir/install.sh" "$archive_b" >"$root/install-crash.log" 2>&1 &
  pid_c=$!
  if ! wait_for_file "$ready_crash"; then
    echo "崩溃恢复测试的持锁安装未进入版本校验" >&2
    kill "$pid_c" 2>/dev/null || true
    wait "$pid_c" 2>/dev/null || true
    return 1
  fi
  crash_child_pid="$(cat "$ready_crash")"
  kill -KILL "$pid_c" 2>/dev/null || true
  if wait "$pid_c" 2>/dev/null; then status_c=0; else status_c=$?; fi
  if ! kill -0 "$crash_child_pid" 2>/dev/null; then
    echo "崩溃恢复测试的子进程未保持存活，无法验证锁未被继承" >&2
    return 1
  fi
  shopt -s nullglob
  lock_files=("$root"/.lumaclip-*.lock)
  shopt -u nullglob
  [[ ${#lock_files[@]} -eq 1 && -f "${lock_files[0]}" ]] || {
    echo "崩溃恢复测试后缺少稳定锁文件" >&2
    kill "$crash_child_pid" 2>/dev/null || true
    return 1
  }
  lock_file="${lock_files[0]}"
  printf '%s\n' "$$" > "$lock_file"
  while ((retry_attempt < 30)); do
    if retry_output="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
      XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/install.sh" "$archive_a" 2>&1)"; then
      retry_ok=true
      break
    fi
    sleep 0.1
    retry_attempt=$((retry_attempt + 1))
  done
  if [[ "$retry_ok" != true ]]; then
    echo "持锁安装崩溃后旧锁持续阻塞重试：$retry_output" >&2
    kill "$crash_child_pid" 2>/dev/null || true
    return 1
  fi
  kill "$crash_child_pid" 2>/dev/null || true
  installed_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$install_dir/start.sh" --version)"
  [[ "$installed_version" == 'lumaclip-native 0.2.0' && -f "$sentinel" ]] || {
    echo "崩溃恢复后的安装版本或用户文件不符合预期" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"
}

# /**
#  * 验证锁监督进程在启动窗口内失去父脚本时不会遗留持锁孤儿
#  *
#  * @param package_archive 基础发布归档
#  * @return 监督进程自行退出且重试安装成功时返回零
#  */
verify_lock_supervisor_startup_exit() {
  local package_archive="$1"
  local root="$stage_dir/lock-startup-parent-exit"
  local install_dir="$root/install"
  local home_dir="$root/home"
  local xdg_data_dir="$root/xdg-data"
  local fake_bin="$root/fake-bin"
  local perl_wrapper="$fake_bin/perl"
  local ready_file="$root/supervisor-ready"
  local release_file="$root/supervisor-release"
  local crash_log="$root/install-crash.log"
  local retry_log="$root/install-retry.log"
  local real_perl parent_pid wrapper_pid installed_version
  local attempt=0
  real_perl="$(command -v perl)" || {
    echo "启动窗口锁测试找不到 perl" >&2
    return 1
  }
  mkdir -p "$root" "$home_dir" "$xdg_data_dir" "$fake_bin"
  LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null

  # 仅拦截锁监督进程的启动，规范化目录名等同步 perl 调用直接透传
  cat > "$perl_wrapper" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
for argument in "$@"; do
  if [[ "$argument" == -MFcntl=* ]]; then
    printf '%s\n' "$$" > "$LUMACLIP_TEST_LOCK_WRAPPER_READY"
    while [[ ! -e "$LUMACLIP_TEST_LOCK_WRAPPER_RELEASE" ]]; do
      sleep 0.05
    done
    exec "$LUMACLIP_TEST_REAL_PERL" "$@"
  fi
done
exec "$LUMACLIP_TEST_REAL_PERL" "$@"
EOF
  chmod +x "$perl_wrapper"

  PATH="$fake_bin:$PATH" LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" LUMACLIP_TEST_REAL_PERL="$real_perl" \
    LUMACLIP_TEST_LOCK_WRAPPER_READY="$ready_file" \
    LUMACLIP_TEST_LOCK_WRAPPER_RELEASE="$release_file" \
    bash "$script_dir/install.sh" "$package_archive" >"$crash_log" 2>&1 &
  parent_pid=$!
  if ! wait_for_file "$ready_file"; then
    echo "启动窗口锁测试未进入监督进程启动点" >&2
    kill -KILL "$parent_pid" 2>/dev/null || true
    wait "$parent_pid" 2>/dev/null || true
    return 1
  fi
  wrapper_pid="$(cat "$ready_file")"
  kill -KILL "$parent_pid" 2>/dev/null || true
  wait "$parent_pid" 2>/dev/null || true
  printf '%s\n' 'parent exited before supervisor checked pid' > "$release_file"
  while kill -0 "$wrapper_pid" 2>/dev/null && ((attempt < 100)); do
    sleep 0.05
    attempt=$((attempt + 1))
  done
  if kill -0 "$wrapper_pid" 2>/dev/null; then
    kill -KILL "$wrapper_pid" 2>/dev/null || true
    echo "父脚本在启动窗口退出后仍残留持锁监督进程：$wrapper_pid" >&2
    return 1
  fi

  if ! LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/install.sh" "$package_archive" \
    >"$retry_log" 2>&1; then
    echo "启动窗口崩溃后重试安装失败：$(cat "$retry_log")" >&2
    return 1
  fi
  installed_version="$(LUMACLIP_INSTALL_DIR="$install_dir" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$install_dir/start.sh" --version)"
  [[ "$installed_version" == 'lumaclip-native 0.1.0' ]] || {
    echo "启动窗口崩溃后的重试安装版本不符合预期：$installed_version" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$install_dir"
}

# /**
#  * 验证 NFC/NFD 等价的不存在目标首次并发安装共享同一把锁
#  *
#  * @param base_archive 基础发布归档
#  * @return 仅一个安装持锁成功、目录版本一致且卸载同步互斥时返回零
#  */
verify_unicode_first_install_lock() {
  local base_archive="$1"
  local root="$stage_dir/unicode-first-install"
  local home_dir="$root/home"
  local xdg_data_dir="$root/xdg-data"
  local nfc_name nfd_name parent_nfc parent_nfd symlink_parent
  local target_name_nfc target_name_nfd target_nfc target_nfd symlink_target_nfd
  local archive_a="$stage_dir/lumaclip-unicode-0.2.0.tar.gz"
  local archive_b="$stage_dir/lumaclip-unicode-0.3.0.tar.gz"
  local ready_a="$root/ready-install-a"
  local log_a="$root/install-a.log"
  local log_b="$root/install-b.log"
  local log_c="$root/install-c.log"
  local pid_a status_a status_b status_c
  local lock_error='另一个安装或卸载正在进行，请稍后重试'
  local marker marker_line release_file installed_version uninstall_output
  local -a lock_files=()
  nfc_name="$(perl -MUnicode::Normalize -MEncode -e \
    'print encode("UTF-8", NFC(chr(0xE9)))')" || {
    echo "Unicode 首次安装锁测试无法生成 NFC 目录名" >&2
    return 1
  }
  nfd_name="$(perl -MUnicode::Normalize -MEncode -e \
    'print encode("UTF-8", NFD(chr(0xE9)))')" || {
    echo "Unicode 首次安装锁测试无法生成 NFD 目录名" >&2
    return 1
  }
  mkdir -p "$root" "$home_dir" "$xdg_data_dir"

  # 仅在把 NFC/NFD 视为同一路径的文件系统上验证 APFS 等价别名
  mkdir -p "$root/probe-$nfc_name"
  if [[ ! -d "$root/probe-$nfd_name" ]]; then
    echo "当前文件系统不把 NFC/NFD 视为同一目录，跳过 Unicode 别名锁 smoke"
    return 0
  fi

  parent_nfc="$root/parent-$nfc_name"
  parent_nfd="$root/parent-$nfd_name"
  symlink_parent="$root/symlink-parent"
  target_name_nfc="target-$nfc_name"
  target_name_nfd="target-$nfd_name"
  target_nfc="$parent_nfc/$target_name_nfc"
  target_nfd="$parent_nfd/$target_name_nfd"
  symlink_target_nfd="$symlink_parent/$target_name_nfd"
  mkdir -p "$parent_nfc"
  ln -s "$parent_nfc" "$symlink_parent"
  [[ ! -e "$target_nfc" && ! -e "$target_nfd" ]] || {
    echo "Unicode 首次安装锁测试目标必须不存在" >&2
    return 1
  }
  create_concurrent_upgrade_archive "$base_archive" "$root/source-a" "$archive_a" '0.2.0'
  create_concurrent_upgrade_archive "$base_archive" "$root/source-b" "$archive_b" '0.3.0'

  LUMACLIP_INSTALL_DIR="$target_nfc" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_READY_FILE="$ready_a" LUMACLIP_TEST_VERSION_DELAY=3 \
    bash "$script_dir/install.sh" "$archive_a" >"$log_a" 2>&1 &
  pid_a=$!
  if ! wait_for_file "$ready_a"; then
    echo "Unicode 首次安装持锁进程未进入版本校验" >&2
    kill -KILL "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi

  # NFC/NFD 父目录别名首次拼写同一不存在目标时必须得到忙锁
  if LUMACLIP_INSTALL_DIR="$target_nfd" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    LUMACLIP_TEST_VERSION_DELAY=1 bash "$script_dir/install.sh" "$archive_b" \
    >"$log_b" 2>&1; then
    status_b=0
  else
    status_b=$?
  fi
  if [[ "$status_b" -eq 0 ]] || ! grep -F "$lock_error" "$log_b" >/dev/null; then
    echo "NFC/NFD 父目录别名首次安装绕过了互斥锁：$(cat "$log_b")" >&2
    kill -KILL "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi

  # 符号链接父目录与 NFD 目标名也必须命中同一把锁
  if LUMACLIP_INSTALL_DIR="$symlink_target_nfd" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" LUMACLIP_TEST_VERSION_DELAY=1 \
    bash "$script_dir/install.sh" "$archive_b" >"$log_c" 2>&1; then
    status_c=0
  else
    status_c=$?
  fi
  if [[ "$status_c" -eq 0 ]] || ! grep -F "$lock_error" "$log_c" >/dev/null; then
    echo "符号链接与 NFD 别名首次安装绕过了互斥锁：$(cat "$log_c")" >&2
    kill -KILL "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi

  # 卸载器使用 NFD 拼写时同样必须看到安装器持有的锁
  if uninstall_output="$(LUMACLIP_INSTALL_DIR="$target_nfd" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$script_dir/uninstall.sh" 2>&1)"; then
    echo "卸载器通过 NFC/NFD 别名绕过了安装互斥锁" >&2
    kill -KILL "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi
  if ! grep -F "$lock_error" <<<"$uninstall_output" >/dev/null; then
    echo "卸载器没有通过共享锁返回固定忙提示：$uninstall_output" >&2
    kill -KILL "$pid_a" 2>/dev/null || true
    wait "$pid_a" 2>/dev/null || true
    return 1
  fi

  if wait "$pid_a"; then status_a=0; else status_a=$?; fi
  [[ "$status_a" -eq 0 ]] || {
    echo "Unicode 首次安装持锁进程失败：$(cat "$log_a")" >&2
    return 1
  }
  installed_version="$(LUMACLIP_INSTALL_DIR="$target_nfc" HOME="$home_dir" \
    XDG_DATA_HOME="$xdg_data_dir" bash "$target_nfc/start.sh" --version)"
  [[ "$installed_version" == 'lumaclip-native 0.2.0' ]] || {
    echo "Unicode 首次安装后入口版本不符合预期：$installed_version" >&2
    return 1
  }
  [[ -d "$target_nfd" && -f "$target_nfd/.lumaclip-managed" ]] || {
    echo "NFD 拼写未指向与 NFC 安装相同的目录" >&2
    return 1
  }
  marker="$target_nfc/.lumaclip-managed"
  while IFS= read -r marker_line; do
    if [[ "$marker_line" != "file "* ]]; then
      continue
    fi
    release_file="${marker_line#file }"
    [[ -f "$target_nfc/$release_file" && ! -L "$target_nfc/$release_file" ]] || {
      echo "Unicode 并发安装后缺少托管文件：$release_file" >&2
      return 1
    }
    cmp -s "$root/source-a/$release_file" "$target_nfc/$release_file" || {
      echo "Unicode 并发安装留下了混合版本文件：$release_file" >&2
      return 1
    }
  done < "$marker"
  shopt -s nullglob
  lock_files=("$parent_nfc"/.lumaclip-*.lock)
  shopt -u nullglob
  [[ ${#lock_files[@]} -eq 1 ]] || {
    echo "NFC/NFD 等价目录未共享唯一稳定锁文件" >&2
    return 1
  }
  assert_no_upgrade_staging_residue "$root" "$target_nfc"

  LUMACLIP_INSTALL_DIR="$target_nfd" HOME="$home_dir" XDG_DATA_HOME="$xdg_data_dir" \
    bash "$script_dir/uninstall.sh" >/dev/null
  [[ ! -e "$target_nfc/bin/lumaclip-native" && ! -e "$marker" ]] || {
    echo "NFD 别名卸载未清理 NFC 安装的托管文件" >&2
    return 1
  }
}

# /**
#  * 验证超长安装目录名仍使用有界的稳定锁文件名
#  *
#  * @param package_archive 基础发布归档
#  * @return 超长目录名可安装卸载且保留用户文件时返回零
#  */
verify_long_install_dir_lock_name() {
  local package_archive="$1"
  local root="$stage_dir/long-install-name"
  local long_name="" index
  local install_dir marker sentinel installed_version lock_file_name
  local -a lock_files=()
  for ((index = 0; index < 245; index++)); do
    long_name="${long_name}a"
  done
  install_dir="$root/$long_name"
  marker="$install_dir/.lumaclip-managed"
  sentinel="$install_dir/keep-user-file"
  mkdir -p "$root"
  LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null
  [[ -f "$marker" && -x "$install_dir/bin/lumaclip-native" ]] || {
    echo "超长安装目录名安装后缺少托管标记或入口" >&2
    return 1
  }
  installed_version="$(LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$install_dir/start.sh" --version)"
  [[ "$installed_version" == 'lumaclip-native 0.1.0' ]] || {
    echo "超长安装目录名安装后入口版本不符合预期：$installed_version" >&2
    return 1
  }
  shopt -s nullglob
  lock_files=("$root"/.lumaclip-*.lock)
  shopt -u nullglob
  if [[ ${#lock_files[@]} -ne 1 ]]; then
    echo "超长安装目录名未生成唯一稳定锁文件" >&2
    return 1
  fi
  lock_file_name="${lock_files[0]##*/}"
  [[ ${#lock_file_name} -le 60 ]] || {
    echo "稳定锁文件名未使用有界摘要：$lock_file_name" >&2
    return 1
  }
  printf '%s\n' 'user file must survive long install directory uninstall' > "$sentinel"
  assert_no_upgrade_staging_residue "$root" "$install_dir"
  LUMACLIP_INSTALL_DIR="$install_dir" bash "$install_dir/uninstall.sh" >/dev/null
  [[ ! -e "$install_dir/bin/lumaclip-native" && ! -e "$marker" && -f "$sentinel" ]] || {
    echo "超长安装目录名卸载未清理托管文件或破坏了用户文件" >&2
    return 1
  }
}

# /**
#  * 计算归档旁边的 SHA256 校验文件
#  *
#  * @param archive 待计算摘要的归档
#  * @return 成功写入校验文件时返回零
#  */
write_checksum() {
  local archive="$1"
  local archive_name="$(basename "$archive")"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$stage_dir" && sha256sum "$archive_name" > "$archive_name.sha256")
  else
    (cd "$stage_dir" && shasum -a 256 "$archive_name" > "$archive_name.sha256")
  fi
}

# /**
#  * 验证安装器和归档校验器在解压前拒绝不安全归档
#  *
#  * @return 两个入口都安全拒绝恶意归档时返回零
#  */
verify_rejects_unsafe_archives() {
  local base_archive="$1"
  local malicious_root="$stage_dir/malicious-source"
  local malicious_archive="$stage_dir/lumaclip-malicious.tar.gz"
  local traversal_root="$stage_dir/traversal-source"
  local traversal_archive="$stage_dir/lumaclip-traversal.tar.gz"
  local traversal_outside="$stage_dir/traversal-outside"
  local installer_error verify_error
  mkdir -p "$malicious_root"
  tar -xzf "$base_archive" -C "$malicious_root"
  ln -s /tmp "$malicious_root/bin/outside"
  tar -C "$malicious_root" -czf "$malicious_archive" .
  write_checksum "$malicious_archive"

  if installer_error="$(LUMACLIP_INSTALL_DIR="$stage_dir/rejected-install" \
    bash "$script_dir/install.sh" "$malicious_archive" 2>&1)"; then
    echo "安装器接受了包含符号链接的归档" >&2
    return 1
  fi
  if ! grep -Eq '符号链接|不支持的成员类型' <<<"$installer_error"; then
    echo "安装器不是因符号链接成员而拒绝归档：$installer_error" >&2
    return 1
  fi
  if verify_error="$(bash "$script_dir/verify.sh" "$malicious_archive" "$expected_os" 2>&1)"; then
    echo "归档校验器接受了包含符号链接的归档" >&2
    return 1
  fi
  if ! grep -Eq '符号链接|不支持的成员类型' <<<"$verify_error"; then
    echo "归档校验器不是因符号链接成员而拒绝归档：$verify_error" >&2
    return 1
  fi

  mkdir -p "$traversal_root"
  printf '%s\n' '必须位于归档根目录内' > "$traversal_outside"
  # GNU tar 默认在创建归档时剥离前导 ../，使用 -P 保留穿越成员以真正覆盖拒绝逻辑
  (cd "$traversal_root" && tar -P -czf "$traversal_archive" ./../traversal-outside)
  write_checksum "$traversal_archive"
  if installer_error="$(LUMACLIP_INSTALL_DIR="$stage_dir/rejected-install" \
    bash "$script_dir/install.sh" "$traversal_archive" 2>&1)"; then
    echo "安装器接受了包含路径穿越的归档" >&2
    return 1
  fi
  if ! grep -Eq '不安全路径|路径穿越' <<<"$installer_error"; then
    echo "安装器不是因路径穿越而拒绝归档：$installer_error" >&2
    return 1
  fi
  if verify_error="$(bash "$script_dir/verify.sh" "$traversal_archive" "$expected_os" 2>&1)"; then
    echo "归档校验器接受了包含路径穿越的归档" >&2
    return 1
  fi
  if ! grep -Eq '不安全路径|路径穿越' <<<"$verify_error"; then
    echo "归档校验器不是因路径穿越而拒绝归档：$verify_error" >&2
    return 1
  fi
}

# /**
#  * 验证升级不会写穿托管文件或安装目录中的符号链接
#  *
#  * @param package_archive 待验证的发布归档路径
#  * @return 符号链接边界安全时返回零
#  */
verify_managed_symlink_boundaries() {
  local package_archive="$1"
  local root="$stage_dir/symlink-boundary"
  local install_dir="$root/install"
  local symlink_install="$root/symlink-install"
  local target_dir="$root/symlink-target"
  local outside_target="$root/outside-target"
  local marker="$install_dir/.lumaclip-managed"
  local installer_error
  mkdir -p "$root" "$target_dir"
  LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null
  printf '%s\n' 'outside-target-must-survive' > "$outside_target"
  rm -f "$install_dir/README.md"
  ln -s "$outside_target" "$install_dir/README.md"
  LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" >/dev/null
  [[ ! -L "$install_dir/README.md" && -f "$install_dir/README.md" ]] || {
    echo "重复安装没有把托管路径恢复为普通文件" >&2
    return 1
  }
  [[ "$(cat "$outside_target")" == "outside-target-must-survive" ]] || {
    echo "重复安装通过符号链接覆盖了安装目录之外的文件" >&2
    return 1
  }

  awk '$0 != "file README.md"' "$marker" > "$marker.tmp"
  mv -f "$marker.tmp" "$marker"
  rm -f "$install_dir/README.md"
  ln -s "$outside_target" "$install_dir/README.md"
  if installer_error="$(LUMACLIP_INSTALL_DIR="$install_dir" \
    bash "$script_dir/install.sh" "$package_archive" 2>&1)"; then
    echo "安装器接受未列入托管清单的同名符号链接文件" >&2
    return 1
  fi
  if ! grep -Eq '未托管的同名文件|未托管' <<<"$installer_error"; then
    echo "安装器不是因未托管冲突而拒绝安装：$installer_error" >&2
    return 1
  fi
  [[ -x "$install_dir/bin/lumaclip-native" ]] || {
    echo "安装器在冲突检查前删除了已有托管文件" >&2
    return 1
  }
  [[ "$(cat "$outside_target")" == "outside-target-must-survive" ]] || {
    echo "冲突安装修改了符号链接目标" >&2
    return 1
  }

  ln -s "$target_dir" "$symlink_install"
  if installer_error="$(LUMACLIP_INSTALL_DIR="$symlink_install" \
    bash "$script_dir/install.sh" "$package_archive" 2>&1)"; then
    echo "安装器接受了符号链接安装目录" >&2
    return 1
  fi
  if ! grep -Eq '普通目录|符号链接' <<<"$installer_error"; then
    echo "安装器不是因安装目录为符号链接而拒绝：$installer_error" >&2
    return 1
  fi
}

# /**
#  * 验证归档校验器拒绝残余旧许可文件
#  *
#  * @param package_archive 已通过校验的发布归档路径
#  * @return 残余旧许可文件均被拒绝时返回零
#  */
verify_rejects_legacy_license_files() {
  local package_archive="$1"
  local legacy_file legacy_root legacy_archive verify_error
  for legacy_file in LICENSE-APACHE LICENSE-MIT; do
    legacy_root="$stage_dir/legacy-$legacy_file"
    legacy_archive="$stage_dir/legacy-$legacy_file.tar.gz"
    mkdir -p "$legacy_root"
    tar -xzf "$package_archive" -C "$legacy_root"
    printf '%s\n' 'residual legacy license' > "$legacy_root/$legacy_file"
    tar -C "$legacy_root" -czf "$legacy_archive" .
    write_checksum "$legacy_archive"
    if verify_error="$(bash "$script_dir/verify.sh" "$legacy_archive" "$expected_os" 2>&1)"; then
      echo "归档校验器接受了包含旧许可文件 $legacy_file 的归档" >&2
      return 1
    fi
    if ! grep -Fq "旧许可文件 $legacy_file" <<<"$verify_error"; then
      echo "归档校验器不是因旧许可文件 $legacy_file 而拒绝归档：$verify_error" >&2
      return 1
    fi
  done
}

# /**
#  * 构建最小的 macOS LumaClip.app、.dmg 与 -app.tar.gz 测试夹具
#  *
#  * @return 输出 dmg 与 app_archive 路径（以换行分隔）
#  */
create_macos_fixtures() {
  local repo_root
  repo_root="$(cd "$script_dir/../.." && pwd)"
  local fixture_root="$stage_dir/macos-fixture"
  local fixture_app="$fixture_root/LumaClip.app"
  local dmg_stage="$stage_dir/macos-dmg-stage"
  local fixture_dmg="$stage_dir/lumaclip-0.1.0-darwin-fixture.dmg"
  local fixture_app_archive="$stage_dir/lumaclip-0.1.0-darwin-fixture-app.tar.gz"

  mkdir -p "$fixture_app/Contents/MacOS" "$fixture_app/Contents/Resources"
  cat > "$fixture_app/Contents/MacOS/lumaclip-native" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" || "${1:-}" == "-V" ]]; then
  echo "lumaclip-native 0.1.0"
  exit 0
fi
exit 0
EOF
  cat > "$fixture_app/Contents/MacOS/lumaclip-macos-pasteboard-helper" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
  chmod +x "$fixture_app/Contents/MacOS/lumaclip-native" \
    "$fixture_app/Contents/MacOS/lumaclip-macos-pasteboard-helper"
  bash "$repo_root/packaging/macos/generate-icon.sh" "$fixture_app/Contents/Resources/AppIcon.icns"
  sed "s/@VERSION@/0.1.0/g" "$repo_root/packaging/macos/Info.plist.in" > "$fixture_app/Contents/Info.plist"
  codesign --force --deep --sign - "$fixture_app" >/dev/null 2>&1

  tar -C "$fixture_root" -czf "$fixture_app_archive" LumaClip.app
  write_checksum "$fixture_app_archive"

  mkdir -p "$dmg_stage"
  ditto "$fixture_app" "$dmg_stage/LumaClip.app"
  ln -s /Applications "$dmg_stage/Applications"
  cp "$repo_root/LICENSE" "$repo_root/README.md" "$dmg_stage/"
  if ! hdiutil create -volname "LumaClip" -srcfolder "$dmg_stage" -ov -format UDZO "$fixture_dmg" >/dev/null; then
    echo "创建 macOS DMG 测试夹具失败：$fixture_dmg" >&2
    return 1
  fi
  write_checksum "$fixture_dmg"

  printf '%s\n%s\n' "$fixture_dmg" "$fixture_app_archive"
}

# /**
#  * 执行 macOS .dmg 与 -app.tar.gz 校验、负例拒绝、挂载复制与启动冒烟
#  *
#  * @param dmg_path .dmg 分发包路径
#  * @param app_archive_path 配对的 -app.tar.gz 更新包路径
#  * @return 全部断言通过时返回零
#  */
run_macos_smoke() {
  local dmg_path="$1"
  local app_archive_path="$2"
  local verify_error bad_dir bad_archive dmg_version app_version
  local copied_app="$stage_dir/Applications/LumaClip.app"
  local extracted_dir="$stage_dir/macos-extracted"
  local legacy_file

  [[ -f "$dmg_path" ]] || { echo "找不到 macOS DMG：$dmg_path" >&2; return 1; }
  [[ -f "$app_archive_path" ]] || { echo "找不到 macOS 更新归档：$app_archive_path" >&2; return 1; }

  # 1. 正向校验双方产物
  bash "$script_dir/verify.sh" "$dmg_path" darwin
  bash "$script_dir/verify.sh" "$app_archive_path" darwin

  # 2. 拒绝旧式便携 CLI .tar.gz
  bad_archive="$stage_dir/lumaclip-0.1.0-darwin-cli.tar.gz"
  bad_dir="$stage_dir/macos-cli-bad"
  mkdir -p "$bad_dir"
  printf 'legacy\n' > "$bad_dir/README.md"
  tar -C "$bad_dir" -czf "$bad_archive" .
  write_checksum "$bad_archive"
  if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
    echo "verify.sh 不应接受 macOS 旧式便携 CLI .tar.gz" >&2
    return 1
  fi

  # 3. 拒绝损坏的 SHA256
  bad_archive="$stage_dir/bad-checksum-app.tar.gz"
  cp "$app_archive_path" "$bad_archive"
  printf '%064d  %s\n' 0 "$(basename "$bad_archive")" > "$bad_archive.sha256"
  if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
    echo "verify.sh 接受了 SHA256 不匹配的 macOS 更新归档" >&2
    return 1
  fi

  # 4. 拒绝残余旧许可文件
  for legacy_file in LICENSE-APACHE LICENSE-MIT; do
    bad_dir="$stage_dir/macos-legacy-$legacy_file"
    bad_archive="$stage_dir/macos-legacy-$legacy_file-app.tar.gz"
    mkdir -p "$bad_dir"
    tar -xzf "$app_archive_path" -C "$bad_dir"
    printf 'residual legacy license\n' > "$bad_dir/$legacy_file"
    tar -C "$bad_dir" -czf "$bad_archive" .
    write_checksum "$bad_archive"
    if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
      echo "verify.sh 接受了包含旧许可文件 $legacy_file 的 macOS 更新归档" >&2
      return 1
    fi
    if ! grep -Fq "旧许可文件 $legacy_file" <<<"$verify_error"; then
      echo "verify.sh 不是因旧许可文件 $legacy_file 拒绝：$verify_error" >&2
      return 1
    fi
  done

  # 4b. 拒绝包含残余旧许可文件的 .dmg
  bad_dir="$stage_dir/macos-legacy-dmg-stage"
  bad_archive="$stage_dir/lumaclip-0.1.0-darwin-legacy-license.dmg"
  rm -rf "$bad_dir" "$bad_archive" "$bad_archive.sha256"
  mkdir -p "$bad_dir"
  smoke_mount_dir="$stage_dir/macos-legacy-dmg-mount"
  mkdir -p "$smoke_mount_dir"
  hdiutil attach -nobrowse -readonly -mountpoint "$smoke_mount_dir" "$dmg_path" >/dev/null
  ditto "$smoke_mount_dir/LumaClip.app" "$bad_dir/LumaClip.app"
  cp "$smoke_mount_dir/LICENSE" "$smoke_mount_dir/README.md" "$bad_dir/"
  hdiutil detach "$smoke_mount_dir" -quiet 2>/dev/null || hdiutil detach "$smoke_mount_dir" -force -quiet
  smoke_mount_dir=""
  ln -s /Applications "$bad_dir/Applications"
  printf 'residual legacy license\n' > "$bad_dir/LICENSE-APACHE"
  if ! hdiutil create -volname "LumaClip" -srcfolder "$bad_dir" -ov -format UDZO "$bad_archive" >/dev/null; then
    echo "创建包含旧许可文件的 macOS DMG 负例失败：$bad_archive" >&2
    return 1
  fi
  write_checksum "$bad_archive"
  if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
    echo "verify.sh 接受了包含旧许可文件 LICENSE-APACHE 的 macOS DMG" >&2
    return 1
  fi
  if ! grep -Fq "旧许可文件 LICENSE-APACHE" <<<"$verify_error"; then
    echo "verify.sh 不是因旧许可文件 LICENSE-APACHE 拒绝 DMG：$verify_error" >&2
    return 1
  fi

  # 5. 拒绝缺少 helper 的 LumaClip.app
  bad_dir="$stage_dir/macos-no-helper"
  bad_archive="$stage_dir/macos-no-helper-app.tar.gz"
  mkdir -p "$bad_dir"
  tar -xzf "$app_archive_path" -C "$bad_dir"
  rm -f "$bad_dir/LumaClip.app/Contents/MacOS/lumaclip-macos-pasteboard-helper"
  codesign --force --deep --sign - "$bad_dir/LumaClip.app" >/dev/null 2>&1
  tar -C "$bad_dir" -czf "$bad_archive" LumaClip.app
  write_checksum "$bad_archive"
  if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
    echo "verify.sh 接受了缺少 helper 的 LumaClip.app" >&2
    return 1
  fi

  # 6. 拒绝 LSUIElement != true 的 LumaClip.app
  bad_dir="$stage_dir/macos-lsui-false"
  bad_archive="$stage_dir/macos-lsui-false-app.tar.gz"
  mkdir -p "$bad_dir"
  tar -xzf "$app_archive_path" -C "$bad_dir"
  plutil -replace LSUIElement -bool false "$bad_dir/LumaClip.app/Contents/Info.plist"
  codesign --force --deep --sign - "$bad_dir/LumaClip.app" >/dev/null 2>&1
  tar -C "$bad_dir" -czf "$bad_archive" LumaClip.app
  write_checksum "$bad_archive"
  if verify_error="$(bash "$script_dir/verify.sh" "$bad_archive" darwin 2>&1)"; then
    echo "verify.sh 接受了 LSUIElement=false 的 LumaClip.app" >&2
    return 1
  fi

  # 7. 模拟从 DMG 拖入 Applications、卸载 DMG、验签并启动版本检查
  mkdir -p "$(dirname "$copied_app")"
  smoke_mount_dir="$stage_dir/macos-dmg-mount"
  mkdir -p "$smoke_mount_dir"
  hdiutil attach -nobrowse -readonly -mountpoint "$smoke_mount_dir" "$dmg_path" >/dev/null
  ditto "$smoke_mount_dir/LumaClip.app" "$copied_app"
  hdiutil detach "$smoke_mount_dir" -quiet 2>/dev/null || hdiutil detach "$smoke_mount_dir" -force -quiet
  smoke_mount_dir=""

  codesign --verify --deep --strict "$copied_app" >/dev/null
  [[ -x "$copied_app/Contents/MacOS/lumaclip-macos-pasteboard-helper" ]] || {
    echo "从 DMG 复制后的 LumaClip.app 缺少可执行 helper" >&2
    return 1
  }
  dmg_version="$("$copied_app/Contents/MacOS/lumaclip-native" --version)"
  [[ "$dmg_version" == lumaclip-native\ * ]] || {
    echo "从 DMG 复制后的版本输出不符合约定：$dmg_version" >&2
    return 1
  }
  rm -rf "$copied_app"

  # 8. 解压 -app.tar.gz 并核对签名及与 DMG 版本一致
  mkdir -p "$extracted_dir"
  tar -xzf "$app_archive_path" -C "$extracted_dir"
  codesign --verify --deep --strict "$extracted_dir/LumaClip.app" >/dev/null
  [[ -x "$extracted_dir/LumaClip.app/Contents/MacOS/lumaclip-macos-pasteboard-helper" ]] || {
    echo "更新归档中的 LumaClip.app 缺少可执行 helper" >&2
    return 1
  }
  app_version="$("$extracted_dir/LumaClip.app/Contents/MacOS/lumaclip-native" --version)"
  [[ "$app_version" == "$dmg_version" ]] || {
    echo "DMG ($dmg_version) 与 -app.tar.gz ($app_version) 版本不一致" >&2
    return 1
  }
  echo "macOS DMG 与更新归档冒烟通过：$dmg_path ($dmg_version)"
}

if [[ "$expected_os" == "darwin" || "$expected_os" == "macos" ]]; then
  if [[ -z "$archive" ]]; then
    macos_fixture_output="$(create_macos_fixtures)"
    archive="$(printf '%s\n' "$macos_fixture_output" | sed -n '1p')"
    paired_app_archive="$(printf '%s\n' "$macos_fixture_output" | sed -n '2p')"
  elif [[ -z "$paired_app_archive" && "$archive" == *.dmg ]]; then
    paired_app_archive="${archive%.dmg}-app.tar.gz"
  fi
  run_macos_smoke "$archive" "$paired_app_archive"
  exit 0
fi

if [[ -z "$archive" ]]; then
  archive="$(create_fixture_archive)"
fi
[[ -f "$archive" ]] || usage
verify_rejects_unsafe_archives "$archive"
verify_rejects_legacy_license_files "$archive"
verify_managed_symlink_boundaries "$archive"
verify_legacy_install_compatibility "$archive"
verify_upgrade_failure_retry "$archive"
verify_concurrent_install_lock "$archive"
verify_lock_supervisor_startup_exit "$archive"
verify_unicode_first_install_lock "$archive"
verify_long_install_dir_lock_name "$archive"
verify_purge_symlink_boundaries
run_smoke "$archive" "$expected_os"
