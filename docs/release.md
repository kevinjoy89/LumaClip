# 发布与恢复说明

## 构建质量门槛

每次发布前在三种 CI 操作系统上执行以下检查。

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --all-features --locked
```

## 发布产物

仓库提供可重复执行的打包入口。Unix 目标生成 `dist/lumaclip-<version>-<os>-<arch>.tar.gz`，Windows 目标生成同名 ZIP；包内包含 `bin/`、许可证和平台说明。

```bash
# Windows/macOS/Linux 的 Unix shell
LUMACLIP_VERSION=0.1.0 scripts/release/package.sh

# Windows PowerShell
$env:LUMACLIP_VERSION = "0.1.0"
./scripts/release/package.ps1
```

脚本要求 release 构建产物中存在 `lumaclip-native` 或 `lumaclip-native.exe`，找不到可执行文件会失败，不会生成伪安装包；CI seam 的 `lumaclip` 不会进入发布包。每个归档旁边都会生成同名 `.sha256` 校验文件。Linux 归档还包含 `share/applications/org.lumaclip.LumaClip.desktop`，供安装时注册 XDG host app。GitHub Actions 的 `Release artifacts` workflow 在版本 tag 或手动触发时为三种 CI 系统分别生成归档。安装验证必须从干净目录解压，运行 `bin/lumaclip-native --version`，然后移除解压目录即可完成卸载。

Release workflow 会在上传前执行归档 smoke test，校验 SHA256、许可证、平台说明、`lumaclip-native --version` 和 Linux `.desktop` 条件。Unix 目标可以在本地复现：

```bash
archive="$(find dist -maxdepth 1 -type f -name '*.tar.gz' -print -quit)"
bash scripts/release/verify.sh "$archive" "$(uname -s | tr '[:upper:]' '[:lower:]')"
```

该 smoke test 证明归档内容和入口契约，不替代 Windows/macOS/Linux X11 的真实剪切板、权限、安装器或 Wayland compositor 实机验收

## 性能检查

质量检查应使用 `clipboard_domain::fixtures::generate_records(10_000)` 生成确定性数据，记录以下指标并附在发布说明中。

- 冷启动到服务可用
- 全局快捷键事件到 Quick Picker 首帧状态
- 10,000 条记录的搜索耗时和分页耗时
- 10,000 条记录的列表滚动状态更新耗时
- 后台空闲时的进程和线程占用

测试以应用服务端口为边界，不连接真实数据库、剪切板或网络。平台构建负责验证条件编译和适配器边界，平台集成测试负责验证真实权限和窗口行为。

## 历史恢复

正常退出或进程被终止后，下一次启动会重新打开本地历史文件及表示伴随文件。文件无法读取或编码损坏时，服务返回稳定的 `history_read_failed` 或 `history_decode_failed` 错误代码，界面应提示用户备份并删除损坏数据后重启。损坏历史不能阻止 Quick Picker 显示能力状态。

应用数据目录由平台 adapter 提供；默认实现必须将历史、`.representations` 和 `.ignored-sources` 放在同一私有数据目录。用户文档和卸载器应同时说明该目录位置及“退出应用后删除目录”这一完整删除方式。

## 隐私回归

发布前应确认敏感内容不会出现在历史文件、`.representations` 文件、缩略图缓存、通知正文或诊断日志中。暂停采集期间的内容不得在恢复后补录，来源应用忽略规则应在重启后继续生效。

## Wayland 发布说明

发布说明必须列出测试过的 compositor、data-control、GlobalShortcuts portal 和自动粘贴权限。未探测到能力时使用“能力不可用”或“手动复制降级”描述，避免把单一 compositor 的结果描述成通用支持。

当前自动化只覆盖 GNOME、KDE 和 Hyprland 风格的注入式能力矩阵，以及 portal 快捷键格式和失败降级契约；没有把 macOS 或无 compositor 的 CI 运行误报为 Wayland 实机验证
