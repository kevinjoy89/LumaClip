# ADR-0006：GitHub Releases 分发形态与在线更新

- 状态：已接受
- 日期：2026-12-27
- 范围：发布分发形态、签名边界与 GitHub Releases 在线更新

## 背景

LumaClip 直接通过 GitHub Releases（`kevinjoy89/LumaClip`）面向用户分发与更新，不维护 Apple Developer ID 签名与公证。macOS 需要标准的桌面 `.dmg` 首次安装体验，同时在线更新需要在下载完成后直接原地替换并重启，且须遵守 ADR-0004 的本地优先与零遥测边界。

## 决策

- **分发与更新载体分离**：
  - macOS 主分发采用系统 `hdiutil` 构建的只读压缩 `.dmg`（内含 `LumaClip.app`、`Applications` 快捷方式、`LICENSE`、`README.md`），其中 `LumaClip.app` 使用 Bundle ID `org.lumaclip.LumaClip`、`LSUIElement = true`、自带 `AppIcon.icns`，并将 `lumaclip-macos-pasteboard-helper` 置于 `Contents/MacOS/` 与 `lumaclip-native` 同目录。
  - 在线更新使用非 DMG 归档（macOS 为 `lumaclip-<version>-darwin-<arch>-app.tar.gz`，Linux 为 `.tar.gz`，Windows 为 `.zip`），下载并校验通过后直接退出、原子替换并重启。
- **无独立开发者签名**：macOS `.app` 默认使用 ad-hoc 签名（`codesign --force --deep --sign -`），不引入 Apple Developer ID 公证或独立 Ed25519 私钥运维；发布文档提供 macOS 首次打开与 quarantine 处理说明。
- **更新安全与隐私边界（补充 ADR-0004）**：
  - 默认仅在用户手动点击“检查更新”时联网，提供默认关闭的“启动时自动检查更新”开关。
  - 仅向 GitHub Releases 发送匿名只读 HTTPS 请求，零遥测，不携带设备标识或使用数据；发现新版本后须经用户点击“下载并更新”再下载。
  - 强制校验 GitHub 官方域名白名单（`api.github.com`、`github.com`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com`）、同 Release 的 `.sha256` 校验和与严格版本递增。
  - 任意环节失败时中止替换、清理临时文件并保留旧版本完好，本地 SQLite 历史与设置原样保留。
- **发布与测试边界**：`.github/workflows/release.yml` 在推送 `v*` tag 时自动创建并发布 GitHub Release 资产；客户端更新能力通过 `UpdatePort` 隔离，全部单元测试保持离线可跑。

## 备选方案与取舍

- **macOS 继续以 `tar.gz` + `install.sh` 作为主分发**：否决。不符合桌面用户安装习惯。
- **在线更新直接下载并挂载 `.dmg`**：否决。静默挂载/卸载磁盘镜像在自重启替换流程中脆弱，不如直接解压替换应用包。
- **Apple Developer ID 签名公证或独立 Ed25519 私钥签名**：当前否决。避免额外证书费用与私钥运维负担。
- **启动时默认自动后台检查更新**：否决。违背 ADR-0004 默认不主动联网原则。

## 后果

- macOS 发布流程须同步构建并校验 `.dmg` 与 `-app.tar.gz` 两份配对产物及各自 `.sha256`。
- 非 `.app` 运行态（如本地 `cargo run`）须明确提示不支持原地替换并提供 GitHub Release 页面链接。
- macOS 用户首次打开未公证应用时会看到系统安全提示，需要发布文档清晰引导。
