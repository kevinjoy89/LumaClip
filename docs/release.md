# 发布与恢复说明

## 构建质量门槛

每次发布前在三种 CI 操作系统上执行以下检查。

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --all-features --locked
```

当前本机验证范围只覆盖 macOS arm64 的编译、静态检查和确定性测试。最近一次完整 macOS-only 门禁使用 Rust `1.100.1` 与 GPUI `=0.3.0`，`fmt`、`diff`、`metadata`（573989 bytes）、全工作区全目标全特性 Clippy `-D warnings` 零警告、所有 shell `bash -n` 与两个 workflow YAML 解析通过；`cargo test --workspace --all-features --locked` 为 921 passed、0 failed、25 ignored（30 suites），`cargo test --workspace --locked` 为 843 passed、0 failed、24 ignored（29 suites）；`lumaclip-native` 与 `lumaclip-macos-pasteboard-helper` 已有本机构建通过记录。GitHub Actions CI run `52055450251` 的 Ubuntu、Windows、macOS 与 KWin Wayland 四个 job 全部成功，补充证明三平台 CI/Wayland 门禁已在 runner 执行；这不替代真实交互桌面、TCC/Accessibility 或物理用户操作验收。当前范围豁免：Linux 真机原生窗口未进行实测，按用户确认不纳入本次验收阻塞；Windows/macOS runner 的 native benchmark 证据保留，Linux CI/release 构建、Xvfb 或 KWin 结果不等同于 Linux GPU/原生窗口已通过。

Linux 构建原生 GPUI 入口前还需安装基础 X11、Wayland 和字体开发包。`native-gpui` 已启用 `gpui_platform/wayland` 与 `gpui_platform/x11`，`Cargo.lock` 已包含 `gpui_platform_linux 0.3.0` 的 Wayland/X11 可选依赖闭包与校验和，因此 Linux 构建会实际编译这两个 GPUI 窗口后端。静态核对确认下列 apt 清单覆盖 `pkg-config`、Fontconfig/FreeType、`libxkbcommon`/`xkbcommon-x11` 与 `libxcb` 等后端编译依赖。CI run `52055450251` 已在 Ubuntu job 实际完成 Linux 构建，并在 KWin Wayland job 成功；这些结果证明 CI/Wayland runner 范围可用，但不等同真实 Linux X11/GPU 原生窗口验收。

```bash
sudo apt-get update
sudo apt-get install -y pkg-config libfontconfig1-dev libfreetype-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-dev libxcb1-dev libxfixes-dev libxrandr-dev libxi-dev libxcursor-dev
```

CI 的 Linux job 还会安装 `xvfb`、`xclip` 和 `xdotool`，在 Xvfb 下运行原生 X11 selection owner 集成测试，并运行确定性状态层性能基准（`bash scripts/benchmark/run.sh`）；Xvfb 不被当作真实 GPU/桌面窗口证据。三平台真实 `lumaclip-native` 窗口指标使用手动 `Native desktop benchmark` workflow，入口分别为 `scripts/benchmark/native-window.sh` 和 `scripts/benchmark/native-window.ps1`；该 workflow 的 `run_linux` 默认值为 `true`，默认固定要求真实桌面会话并在缺少窗口管理器、检测到 Xvfb 或无法确认 X11 时失败。暂时没有 Linux X11/GPU runner 时可显式将 `run_linux` 设为 `false`，仅刷新当前 HEAD 的 Windows/macOS 原生窗口 artifact；这不会生成 Linux 证据，不构成三平台原生窗口验收或发布完成。逐样本 artifact 同时包含 stdout、stderr、关键帧指标、空闲 RSS 与线程数。Linux runner 可通过 workflow 输入切换为带 `x11`/`gpu` 标签的 self-hosted runner。macOS 和 Linux job 使用 Bash 3.2 兼容的生命周期 smoke test（`bash scripts/release/smoke.sh`，无归档参数时使用最小夹具），Windows job 使用 PowerShell 语法解析器检查全部发布脚本。Release workflow 按打包、归档校验、归档 smoke test 的顺序执行。`package.sh` 在 macOS 上要求并打包 `lumaclip-macos-pasteboard-helper`，`verify.sh`、`install.sh`、`uninstall.sh` 和 `smoke.sh` 同时覆盖该 helper 的归档、安装、升级、卸载与生命周期检查。CI run `52055450251` 已完成三平台 CI/Wayland 门禁，release run `52055487836` 已完成三平台归档校验、安装生命周期 smoke 与安装态剪贴板 roundtrip；native benchmark run `52060254097` 仅取得 Windows 与 `macos-15` 原生窗口证据，Linux 因没有 `DISPLAY` 未取得真实 X11/GPU 窗口证据。

### macOS 真实桌面平台测试

常规 `cargo test` 不执行真实 `NSPasteboard` 与真实全局快捷键用例。这两类用例均标记为 `#[ignore]`，无桌面环境的测试汇总会明确统计为 ignored，未执行的断言不会计为 passed。`.github/workflows/ci.yml` 的 `macos-latest` job 保持确定性测试与构建检查，headless CI 不能替代真实桌面验收。

在已登录且可交互的 macOS 桌面会话中打开 Terminal，并确认已安装 Xcode Command Line Tools（提供 `swift`、`pbpaste` 与 `osascript`），再用以下命令显式执行真实套件。

```bash
cargo test -p lumaclip-application --all-features --locked --test macos_clipboard_roundtrip -- --ignored --test-threads=1
cargo test -p lumaclip-application --all-features --locked --test macos_hotkey_registration -- --ignored --test-threads=1
cargo build -p lumaclip-application --bin lumaclip-macos-pasteboard-helper --locked
cargo test -p lumaclip-gpui-shell --test macos_image_pipeline --locked -- --ignored --exact --nocapture macos_tests::real_image_clipboard_reaches_host_projection_and_thumbnail_cache
```

`macos_clipboard_roundtrip` 的 `platform_tests()` 当前注册 23 项平台用例，其中 4 项确定性用例随常规 `cargo test` 执行，19 项需要真实 `NSPasteboard` 的用例标记为 `#[ignore]`，包括跨进程往返、多 item、独立 PNG/TIFF/RTF、文件与 URI、敏感标记、AppKit 回调与旧式文件列表、provider 延迟基准以及真实 helper 慢/挂死 provider 用例。`macos::native::tests::` 下的 36 项确定性测试没有 `#[ignore]`，已由常规测试执行，不再为该过滤组合列出 `--ignored` 命令。上述 `--ignored` 命令另覆盖 1 项真实全局快捷键注册与注销用例。`--ignored` 显式执行时不再跳过缺失能力。无法访问 `NSPasteboard`、缺少 `swift`、全局快捷键后端不可用或所有候选组合均冲突都会直接使测试失败。`--test-threads=1` 用于串行访问共享的系统剪切板与快捷键资源。粘贴板往返用例会临时覆盖当前系统剪切板并在结束时还原，快捷键用例会短暂注册并注销不常见的全局组合，请在适合交互式验收的桌面会话中运行。

当前生产 `lumaclip-native` 通过同目录的 `lumaclip-macos-pasteboard-helper` 子进程调用同一 AppKit 后端。`macos_clipboard_roundtrip` 直接驱动 AppKit 适配器，覆盖表示读写、敏感标记与 provider 回调语义，不经过 helper 的 stdio 协议、监督超时、kill/wait 或重启路径，也不测量生产 UI 心跳。真实 helper 生产路径用例的基线允许一次可恢复的初始启动，仍严格断言慢 provider、挂死 provider、`ReadSnapshot` 超时、kill/wait、退避、恢复以及最终 `spawns==reaps`；该用例连续 3 次在交互式 macOS 桌面通过，三次均从 `gen1/restart1/reaps1` 推进到 `gen2/restart1`，最终 `spawns=2`、`reaps=2` 且无残留进程，详细数值见“性能检查”。`macos_image_pipeline` 进一步把真实 2048×2048 PNG 从系统剪切板经 helper、`ClipboardIoWorker`、`CaptureStorageActor`、临时 SQLite、`AsyncThumbnailStore`、`AsyncResidentHost` 与 `ShellProjection` 驱动到 256×256 缩略图和 Library 完整图片详情，连续 6 次通过，宿主单次 `dispatch_pending` 最大停顿为 0.022 至 0.745 ms，并在结束时恢复原剪贴板。这些证据仍不替代真实 `lumaclip-native` 完整桌面 150 ms 门槛、GPUI 实际像素绘制、TCC/Accessibility/AX/Automation/VoiceOver/IME、跨应用实际插入或 Windows 与 Linux runner 验收。

这些真实桌面测试不覆盖 `osascript` 调用 System Events 后的跨应用正文插入。`osascript` 退出成功只表示 System Events 已接受 Command+V 按键脚本，不证明目标应用实际插入。Secure Input、目标焦点变化或应用拒绝粘贴时，仍需用户观察实际结果并手动粘贴重试。

## 发布产物

仓库提供可重复执行的打包入口。macOS 目标生成配对的原生安装载体 `dist/lumaclip-<version>-darwin-<arch>.dmg`（含 `LumaClip.app`、`Applications` 快捷方式、`LICENSE` 与 `README.md`）以及在线更新载荷 `dist/lumaclip-<version>-darwin-<arch>-app.tar.gz`（仅含签名后的 `LumaClip.app`），不再生成旧式 macOS 便携 CLI `.tar.gz`。Linux 目标生成 `dist/lumaclip-<version>-linux-<arch>.tar.gz`，Windows 目标生成同名 ZIP，包内包含 `bin/`、安装/启动/卸载脚本、单 `LICENSE`，以及 `docs/` 下的发布、平台能力与性能基准说明。

```bash
# macOS（产出 .dmg + -app.tar.gz 及对应 .sha256）与 Linux（产出 .tar.gz 及 .sha256）
LUMACLIP_VERSION=0.1.0 bash scripts/release/package.sh

# Windows PowerShell
$env:LUMACLIP_VERSION = "0.1.0"
./scripts/release/package.ps1
```

`package.sh` 会先执行 `cargo build --release --workspace --all-features --locked`。脚本要求 release 构建产物中存在 `lumaclip-native`（Linux/macOS）或 `lumaclip-native.exe`（Windows），找不到可执行文件会失败，不会生成伪安装包。macOS 打包同时要求存在 `lumaclip-macos-pasteboard-helper`，将其与 `lumaclip-native` 并列放入 `LumaClip.app/Contents/MacOS/`，由 `packaging/macos/generate-icon.sh` 确定性生成 `Contents/Resources/AppIcon.icns`，从 `packaging/macos/Info.plist.in` 渲染并校验 `Contents/Info.plist`，再执行 ad-hoc 代码签名（`codesign --force --deep --sign -`）。CI seam 的 `lumaclip` 不会进入发布包。每个产物旁边都会生成同名 `.sha256` 校验文件，文件内记录产物文件名而不是构建机绝对路径，因此移动目录后仍可校验传输完整性。Linux 归档还包含 `share/applications/org.lumaclip.LumaClip.desktop` 作为随包提供的桌面入口模板，安装器只把它放进安装目录，不会自动写入 XDG 用户应用目录或执行 `update-desktop-database`。

GitHub Actions 的 `Release artifacts` workflow 支持两种触发方式：

- **`workflow_dispatch`（试跑校验）**：为三种 CI 系统构建、校验并冒烟测试全部产物，仅上传 workflow artifact，不创建或修改 GitHub Release。
- **推送 `v*` tag（自动发布）**：在三平台打包、校验与冒烟全部通过后，由 `publish` job（`permissions: contents: write`）汇总下载 macOS `.dmg`、macOS `-app.tar.gz`、Linux `.tar.gz`、Windows `.zip` 以及全部 `.sha256` 校验文件，使用 `gh release create` / `gh release upload --clobber` 自动创建或更新对应的 GitHub Release（含 `-` 后缀的预发布 tag 自动标记为 prerelease）。

Windows 打包前会清理暂存文件上的只读属性，归档根目录直接包含 `bin/`、`docs/`、许可证和安装脚本，不会额外套一层暂存目录。

## macOS 发布形态与边界

macOS 主分发载体升级为原生压缩只读 `UDZO` 磁盘镜像 `dist/lumaclip-<version>-darwin-<arch>.dmg`，同时产出配对的在线更新载荷 `dist/lumaclip-<version>-darwin-<arch>-app.tar.gz`（决策见 [ADR-0006](adr/0006-github-releases-distribution-and-online-update.md)）：

- **`LumaClip.app` 应用包结构**：
  - Bundle ID：`org.lumaclip.LumaClip`
  - 运行形态：`LSUIElement = true`（菜单栏常驻，不占 Dock 图标）
  - 可执行入口：`CFBundleExecutable = lumaclip-native`，`Contents/MacOS/` 内同目录放置 `lumaclip-native` 与 `lumaclip-macos-pasteboard-helper`
  - 应用图标：由 `packaging/macos/generate-icon.sh` 使用纯 Python 标准库确定性生成的 `Contents/Resources/AppIcon.icns`，在 `Info.plist` 中声明为 `CFBundleIconFile`
  - 签名方式：默认 **ad-hoc 签名**（`codesign --force --deep --sign -`）
- **`.dmg` 首次安装**：包含 `LumaClip.app`、指向 `/Applications` 的 `Applications` 快捷方式、`LICENSE` 与 `README.md`。用户打开 `.dmg` 后将 `LumaClip.app` 拖入 `Applications` 即可安装。
- **`-app.tar.gz` 在线更新载荷**：仅包含签名后的 `LumaClip.app` 目录，供客户端完成 `.sha256` 校验后直接解压原地替换并重启，避免静默挂载/卸载磁盘镜像。
- **校验门禁**：`verify.sh` 同时支持校验 `.dmg` 与 `-app.tar.gz`（均要求同名 `.sha256`），拒绝旧式便携 CLI `.tar.gz` 与残余 `LICENSE-APACHE`/`LICENSE-MIT` 文件。对 `.app` 强制校验 `Info.plist` 格式与关键字段、`AppIcon.icns`、`Contents/MacOS/` 双二进制可执行性、`codesign --verify --deep --strict` 以及 `lumaclip-native --version`。

### 无 Apple Developer ID 签名与公证说明（首次打开 / quarantine 指引）

按照 ADR-0006，LumaClip **不使用 Apple Developer ID 证书签名，也不经过 Apple 公证（notarization）**，仅提供 ad-hoc 签名构建。通过浏览器从 GitHub Releases 下载的 `.dmg` 或 `LumaClip.app` 会被 macOS 附加 `com.apple.quarantine` 隔离属性，首次打开时可能出现 Gatekeeper 拦截提示（例如“无法验证开发者”或“已损坏，无法打开”）。用户可按以下方式完成首次放行：

1. **推荐：系统设置放行**
   - 将 `LumaClip.app` 拖入 `/Applications` 并尝试打开一次。
   - 打开 **系统设置 → 隐私与安全性**，在安全性区域找到关于 `LumaClip` 的提示，点击 **“仍要打开”** 并确认。
2. **命令行移除隔离属性**
   - 若系统提示应用已损坏或未出现“仍要打开”按钮，可在终端执行：

```bash
xattr -dr com.apple.quarantine /Applications/LumaClip.app
```

3. **后续权限**：自动粘贴仍需在 **系统设置 → 隐私与安全性 → 辅助功能** 中授权 `LumaClip`。

以下边界在无 Apple Developer ID 签名条件下仍须在真实 macOS 桌面环境人工确认：

- macOS TCC 权限归属主体与 Accessibility/Automation 授权弹窗的实际表现
- 真实 `lumaclip-native` 完整桌面链路中的 UI 心跳上限与 150 ms 端到端链路。真实图片经 helper、后台队列到宿主投影与缩略图缓存，以及 macOS 原生窗口首帧、60 步滚动帧、隐藏后空闲 RSS/线程数均已有本机验收，但仍不等同于 GPUI 绘制像素、完整桌面 150 ms 链路或 Windows 与 Linux 对应指标
- Accessibility/AX 窗口捕获与恢复、VoiceOver、输入法组合输入以及跨应用自动粘贴实际插入
- Windows 与 Linux 上真实 `lumaclip-native` 的 GPU 首帧、原生窗口滚动、进程内存与线程资源；native benchmark run `52060254097` 已取得 Windows 与 `macos-15` 的成功样本，Linux release 构建虽成功但因没有 `DISPLAY` 未取得真实 X11/GPU 窗口证据
- Finder 或 Dock 启动、前台激活、应用切换与桌面集成体验
- 带 `com.apple.quarantine` 属性的下载包在首次运行、升级和 Gatekeeper 响应中的行为
- 干净 macOS 用户账号上的安装、首次运行、卸载与重装验收
- CI run `52055450251` 已验证 Ubuntu、Windows、macOS 与 KWin Wayland job，release run `52055487836` 已验证三平台归档、安装生命周期 smoke 与安装态剪贴板 roundtrip；真实交互桌面中的 TCC/Accessibility、物理用户操作和完整跨应用插入仍不由这些自动化结果替代

当前自动化已由 release run `52055487836` 证明三平台归档的 SHA256、成员安全、安装、重装、版本启动、helper 纳入托管清单、卸载、数据保留、幂等 smoke 以及安装态剪贴板 roundtrip 均成功，但不代表上述真机权限、provider、签名、公证或隔离属性链路已经完成。实际归档大小与 SHA256 以工作区 `dist/` 同名 `.sha256` 及归档文件为权威，本文不嵌入自身摘要；此前各轮打包、校验与 smoke 记录均为历史快照，不再代表当前归档内容。早于 helper 打包改动、缺少 helper 的历史归档会被当前 `verify.sh` 拒绝。目前 `.app` / `.dmg` 应用包分发已实现（ad-hoc 签名）；按 ADR-0006，Developer ID 签名、公证以及带 quarantine 属性的干净账号生命周期验证仍不在本轮范围内。

### 当前生产路径与本机验证记录（本轮收口）

当前 `lumaclip-native` 使用 `AsyncResidentHost` 组织常驻运行：

- `CaptureStorageActor` 在独立线程中打开 `PersistentHistory`，并独占历史、搜索、去重、预览、保留治理与 SQLite 权威提交。精确表示比较、缩略图调度和 SQLite 写入不再由 GPUI 主线程同步执行。捕获队列默认按观察载荷计费并限制为 32 MiB，仅对 `PollCompleted`/`Observed` 的观察载荷计费；队列满返回稳定错误 `capture_actor_capture_queue_full`，控制命令、效果完成、丢弃轮询与关闭输入不占该预算且不受该限制影响，actor 接收输入时立即释放对应预算。
- `AsyncResidentHost` 用单槽暂存瞬时满额捕获事件，并在后续 tick 按序重试，不向界面报告瞬时队列满；关闭时清空暂存并保持有界退出。
- 生产非空搜索在 `CaptureStorageActor` 线程使用 schema version 5 的 `clips_fts` FTS5 `char_signature` 候选过滤；旧两列 FTS 表与旧 schema 在打开/迁移时重建，当前版本缺失或重复 FTS 行会在打开时自愈，索引不可用返回稳定错误 `history_search_failed`。候选随后仍执行原有模糊打分、相关性加最近时间排序与分页，原精确/前缀/单词/子串/子序列、多 token、CJK、URL/文件名/来源、固定项与敏感过滤语义保持不变。搜索会话复用只读 SQLite 连接，以 `PRAGMA data_version` 检测外部提交并在数据库文件被替换时重新打开，同一快照内复用一致性校验结果，内部写盘前释放会话，写后首次搜索重新校验。
- `ClipboardIoWorker` 在后台线程串行拥有平台观察端口和写回端口，通过写回栅栏保证轮询与写回顺序，完成暂停代次对齐、敏感内容预检、来源规范化和表示摘要。
- `PasteEffectWorker` 在独立线程中独占自动粘贴端口，并按选择代次处理取消、成功、失败与关闭。原前台窗口捕获和恢复仍按平台约束留在宿主主线程。
- macOS 生产路径通过同目录的 `lumaclip-macos-pasteboard-helper` 子进程访问 `NSPasteboard`。helper 使用标准输入输出固定帧协议，全部 AppKit 调用与 provider promise fulfillment 都在 helper 主线程执行。监督层配置超时、kill/wait、退避重启、generation、同失败 `changeCount` 隔离和写回结果未知语义。
- 缩略图由后台有界队列生成，界面只读取已完成产物。SQLite 成功后的 JSON、内容表示与忽略规则镜像由后台镜像写入器以 64 KiB 有界缓冲流式编码并分别原子替换。同一路径使用单调递增发布代次，旧代次在 rename 前跳过并清理临时文件；`MirrorFileWriter` 成功时显式 `flush`，取消、失败或提前析构通过 `into_parts` 丢弃缓冲，不会由 `BufWriter` 的 `Drop` 自动刷盘，已有目标在取消、写失败或 rename 失败时保持原字节。三类镜像不保证跨文件崩溃原子性，也未实现 `fsync` 或掉电持久性；上述均为已修实现，不改变 00 工单勾选。
- 发布脚本已更新为双二进制布局。macOS 打包要求并复制 `lumaclip-macos-pasteboard-helper`，`verify.sh` 强制校验 helper，`install.sh` 将其纳入托管清单和原子升级流程，`uninstall.sh` 将其纳入卸载清理，`smoke.sh` 验证安装、重装与卸载后的 helper 状态。Linux 归档明确拒绝携带 helper，Windows 继续只打包 `lumaclip-native.exe`。
- 本轮独立代码审查修复：`history.rs` 新建历史目录使用 `0700`，历史、SQLite、镜像与独占临时文件使用 `0600`，避免跟随符号链接且不修改已有共享父目录权限；未知表示类型和高于当前支持的 SQLite schema 版本进入只读降级并阻止迁移或镜像覆盖。`native_command.rs` 对普通命令的 stdout 默认有界读取到 16 MiB+1，超限时终止并回收子进程后返回 `clipboard_size_limit_exceeded`，采集路径 stderr 改为丢弃、不再无界缓存。
- 异步宿主与平台边界修复：`thumbnail_errors` 在异步宿主可见且不重复上报；Escape、关闭与切换页面会取消并清空全部确认；未注入热键端口返回 `hotkey_unavailable` 且不伪造成功；Quick Picker 删除撤销按钮进入 Tab 顺序并支持真实焦点与 Enter/Space；macOS helper 请求编号采用严格递增高水位且常驻内存 O(1)；`CaptureStorageActor` 先匹配在途写回再建立抑制，忽略未知或重复完成。Wayland 超限作为非致命错误上报并推进序号而不锁死后续监听，普通无支持表示继续安全降级；Windows 与 X11 在前台窗口 PID 为自身时保留既有外部目标，首次即自身或无法确认 PID 时失败关闭。
- 本轮门禁前修复摘要：异步超限路径稳定上报 `clipboard_size_limit_exceeded` 且不再二次扫描；Windows Base64 有界线协议设置共享字节预算与 stdout 硬上限，并在超限、无效编码或未知敏感值时失败关闭；X11 透传大小限制错误并保持失败关闭；共享命令执行设置 5 秒超时、进程组清理与 stdout 硬上限；macOS helper 使用共享关闭信号并保持有界退出；热键回滚失败时同步清空界面状态；历史撤销入口在接纳端口返回的删除快照前执行敏感状态、敏感标记与表示扫描。上述 Windows 与 X11 路径目前仅由本机 macOS 上的 Rust 纯函数与状态机测试覆盖，不代表对应 runner 或真实桌面验收通过。

当前本机验证口径与限制如下：

- 工具链固定为 Rust `1.100.1` 与 GPUI `=0.3.0`，未降级依赖。本机只验证 macOS arm64，不在本机编译或运行 Windows、Linux 目标。
- 此前 726/664、798/732、813/747、821/748、858/784 等测试记录均保留为历史快照，不再作为当前门禁结果。最近一次完整 macOS-only 门禁已通过 `cargo fmt --all -- --check`、`git diff --check`、`cargo metadata --offline --locked --format-version 1`（573989 bytes）、全工作区全目标全特性 Clippy `-D warnings` 零警告、所有 shell `bash -n`、两个 workflow YAML 解析、`cargo test --workspace --all-features --locked`（921 passed、0 failed、25 ignored，30 suites）与 `cargo test --workspace --locked`（843 passed、0 failed、24 ignored，29 suites）；`lumaclip-native` 与 `lumaclip-macos-pasteboard-helper` 两个 macOS 二进制已有本机构建通过记录。全特性 ignored 与默认特性 ignored 以本次命令的完整汇总为准；未执行断言不计作通过。
- 上一轮完整统一 `scripts/benchmark/run.sh` release 5 样本（10,000 条背景叠加持续背压接入前，含 `ps` 空闲采样、清理校验、真实图片缩略图基准与 5 次 macOS 原生窗口采样，日志 `/private/tmp/lumaclip-benchmark-final-unified.log`）中，release 搜索冷会话 `search_10k_ms` P50 13.115541 ms、P95 13.738625 ms，热缓存 `search_10k_warm_ms` P50 9.492041 ms、P95 9.595041 ms；`cold_start_ms` P50 0.010375 ms、P95 0.063625 ms，`hotkey_to_first_frame_state_ms` P50 0.032916 ms、P95 0.038125 ms，`scroll_state_updates_ms` P50 0.001167 ms、P95 0.001291 ms，`idle_rss_kib` P50 13216 KiB、P95 13296 KiB，`idle_threads` P50/P95 均为 6。此前 13.050333/15.333958 ms、13296/13344 KiB 等上一轮数值与 debug 样本保留为历史快照。新会话通过 `clips_fts_content` 快速校验条目标识，索引布局不符时回退虚拟表全量校验，热缓存跳过同一 `data_version` 下的重复校验，但每次搜索仍执行 FTS5 `MATCH`、候选模糊打分、排序与分页；上述搜索与状态层数值不含真实 GPU、窗口绘制或完整桌面端到端时延。
- 同轮真实图片缩略图基准在 release 5 样本下测得调度调用 P50 0.139208 ms / 最大 0.146750 ms，4096×4096 PNG 后台生成到 256×256 缩略图的 P50 77.235250 ms、P95/最大值 80.217875 ms、最小值 60.244166 ms，调用线程心跳最大间隔 20.184583 ms，每样本 100 次缓存命中 P50 0.000333 ms / 最大 0.046167 ms，`cleanup=ok`、`status=completed`。生成耗时包含最多一个约 16 ms 心跳周期的观测粒度，不代表纯解码成本。
- 同轮 macOS 原生窗口采样（release `lumaclip-native --native-benchmark`，每样本 200 条确定性历史、60 步滚动、1500 ms 空闲等待，经 LaunchServices 激活临时应用包）5 样本全部 `completed`、`window_active=true`、窗口 640×512 px、`idle_window_hidden=true`：首帧 render 进入 P50 45.507 ms / P95 与最大值 53.136 ms，呈现确认上界 P50 104.710 ms / P95 与最大值 125.616 ms，滚动帧 P50 中位数 16.664 ms、P95 中位数 16.746 ms、最大值最大值 22.904 ms，窗口隐藏后空闲 RSS 中位数 104752 KiB、线程数中位数 12。在此之前的单次 20 步手动探针曾观察到呈现确认上界 176.035 ms，说明该上界受桌面会话与下一帧调度影响。呈现与滚动耗时包含等待下一帧信号的间隔，是保守上界，不是纯 GPU 绘制耗时；原生采样仍不代表 TCC、Accessibility/AX、Automation、VoiceOver、IME、跨应用实际插入或 10,000 条背景叠加持续写入的 150 ms 完整桌面链路已经验收。
- 2026-12-25 交互式 macOS 桌面复测中，`macos_clipboard_roundtrip` 的 18 项真实 `NSPasteboard` 用例全部通过，覆盖多 item、独立 PNG/TIFF/RTF、文件与 URI、敏感标记、provider 主线程回调与 provider 延迟基准。该套件直接驱动 AppKit 适配器，helper 内部复用同一后端，但不经过 helper 的 stdio 协议、监督超时或重启路径。
- 同次 provider 延迟基准中，150 ms 慢 provider 合计 163.376 ms，50 MiB provider 合计 36.905 ms。这两个值量化 AppKit 在适配器调用中的同步物化成本，不代表 helper 生产路径的端到端延迟或 UI 心跳。
- 真实 helper 生产路径的 `real_helper_slow_and_hung_provider_reads_do_not_block_main_thread` 基线允许一次可恢复初始启动，仍严格断言慢 provider、挂死 provider、`ReadSnapshot` 超时、kill/wait、退避、恢复与最终 `spawns==reaps`。连续 3 次交互式 macOS 桌面通过：run1 慢 provider 180.038 ms / 最大心跳 1.544 ms、挂死 provider 1019.538 ms / 最大心跳 1.882 ms；run2 为 179.446/1.528 ms 与 1014.821/1.725 ms；run3 为 173.789/1.532 ms 与 1033.635/4.680 ms。三次均从 `gen1/restart1/reaps1` 推进到 `gen2/restart1`，最终 `spawns=2`、`reaps=2`，无残留进程。调整前一次成功日志的慢 provider 195.101 ms 与挂死 provider 1041.629 ms，以及更早的 179.420/1040.982 等记录，保留为历史快照。
- 新增真实 macOS 图片端到端用例 `macos_image_pipeline`，由 Swift 写入 2048×2048 RGBA PNG（89,316 bytes），经生产 helper、`ClipboardIoWorker`、`CaptureStorageActor`、SQLite、`AsyncThumbnailStore`、`AsyncResidentHost` 与 `ShellProjection` 生成 256×256 PNG 缩略图（5,325 bytes）并加载 Library 原始图片表示，断言原始字节与抽样像素一致。完整后台流程在 598.816 至 639.103 ms 内完成，宿主单次 `dispatch_pending` 最大停顿为 0.022 至 0.745 ms，连续 6 次通过并在结束时恢复原剪贴板。该用例允许一次可恢复的 helper 冷启动握手超时，基线建立后不允许额外重启，它证明真实图片链路没有同步阻塞宿主线程，不等同于 GPUI 实际绘制帧或 150 ms 完整桌面链路验收。
- 修复后在 macOS arm64、Rust `1.100.1`、GPUI `=0.3.0`、release 构建下直接运行 `async_host_sustained_backpressure_benchmark` 连续 5 个样本（日志 `/private/tmp/lumaclip-backpressure-review-fixes.log`），每样本预置 `background_records=10000` 条真实 SQLite `PersistentHistory` 背景历史，带真实 `ClipboardIoWorker`、`CaptureStorageActor`、`AsyncResidentHost` 与 `ShellProjection`，平台观察端口为 fake，不含真实 GUI、GPU 或真实平台端口。`scripts/benchmark/run.sh` 已消费并汇总 `background_records`、`peak_rss_initial_bytes` 与 `peak_rss_at_background_ready_bytes` 并严格校验 `background_records==10000`；下列数据来自修复后代码直接运行持续背压基准的 5 个样本，不是完整统一脚本通过结果，完整 `scripts/benchmark/run.sh` 仍待后续执行。5 样本 `elapsed_ms` median 21952.783 ms、P95/最大值 22528.081 ms；`peak_rss_initial_bytes` median 9273344 bytes（8.844 MiB）、P95/最大值 9273344 bytes（8.844 MiB）；`peak_rss_at_background_ready_bytes` median 33046528 bytes（31.516 MiB）、P95/最大值 33112064 bytes（31.578 MiB）；最终峰值 RSS median 519.094 MiB、P95/最大值 519.141 MiB（median 544309248 bytes、P95/最大值 544358400 bytes），`peak_rss_at_worker_backpressure_bytes` median 134414336、P95/最大值 134414336，`peak_rss_at_queue_saturation_bytes` median 291586048、P95/最大值 291651584；`ui_tick_p95_ms` 分别为 0.002、0.001、0.001、0.002、0.002 ms（median 0.002 ms、max 0.002 ms），`ui_tick_max_ms` median 3.751 ms、P95/最大值 4.019 ms；`heartbeat_p95_ms` median 1.508 ms、P95/最大值 1.512 ms，`heartbeat_max_ms` median 3.118 ms、P95/最大值 6.624 ms，`heartbeat_unaccounted` 全为 0；每样本 `background_records=10000`、`backpressure_cap=8`、`worker_stall_before_ticks=5`、`batches=10`、`delivered_records=10`、`verified_search_queries=10`、`final_history_revision=10`、`cleanup=ok`、`status=completed`。`getrusage` 各阶段值为进程生命周期累计峰值 RSS，不是瞬时 RSS；`elapsed_ms` 覆盖背景就绪后的 worker/actor/宿主启动、初始无命中搜索、持续捕获与逐批搜索校验全过程；`backpressure_cap` 仍是暂停 tick 饱和窗口累计轮询计数，不是实时队列占用。该结果把“当前未覆盖 10,000 条背景叠加持续写入”更新为已由 fake 平台端口、真实 SQLite/异步宿主无图形基准覆盖；仍未覆盖真实平台端口、真实 GPU/完整 GUI 桌面链路及 10,000 条规模真实 native 窗口采样，macOS 原生窗口既有 5 样本仍为 200 条规模，10,000 条规模真实窗口没有数据，不能写成通过。此前修复前直接 5 样本的 21957.586 ms / 9224192 bytes / 33079296 bytes / 518.797 MiB / `ui_tick_max_ms` 4.504 ms / `heartbeat_max_ms` 3.318 ms 等值保留为历史快照，不再作为当前结果。
- 归档状态：release run `52055487836` 已对 Windows、macOS 与 Linux 三平台归档完成 SHA256 校验、安装生命周期 smoke 与安装态剪贴板 roundtrip，三平台均成功。实际归档大小与 SHA256 以工作区 `dist/` 同名 `.sha256` 及归档文件为权威，本文不嵌入自身摘要；此前各轮打包、校验与 smoke 记录均为历史快照，不得作为当前归档大小或摘要。

仍未完成或未验收的边界：

- 真实 macOS 桌面中的 TCC 权限归属、Accessibility/AX 窗口捕获与恢复、Automation 授权、VoiceOver、输入法组合输入和跨应用自动粘贴实际插入。`PasteCompleted` 只表示命令已发送，不证明目标应用完成插入。
- 真实 `lumaclip-native` 完整桌面链路下的 UI 心跳上限与 150 ms 完整链路。真实图片从系统剪切板到宿主投影与缩略图缓存已有本机端到端验收，macOS 原生窗口首帧、60 步滚动帧、隐藏后空闲 RSS/线程数也已由统一脚本补齐，但呈现与滚动耗时包含等待下一帧信号的间隔，是保守上界，仍未覆盖 GPUI 实际绘制像素或完整桌面 150 ms 链路。
- Windows 与 Linux 上真实 `lumaclip-native` 的 GPU 首帧、原生窗口滚动、空闲 RSS 与线程数：native benchmark run `52060254097` 的 Windows 与 `macos-15` job 成功并产出逐样本 artifact；Linux release 构建成功，但真实窗口步骤因没有 `DISPLAY` 输出 `requires-interactive-Linux-desktop` 并失败，因此没有 Linux GPU、滚动或空闲资源证据。真实平台端口下的端到端捕获延迟、真实 GPU/完整 GUI 桌面链路、10,000 条规模真实 native 窗口采样和 150 ms 完整桌面链路也仍未验收。10,000 条背景叠加持续 10×16 MiB 写入已由 fake 平台端口、真实 SQLite/异步宿主无图形基准覆盖，但仍不等同于上述真实平台与真实桌面链路；macOS 原生窗口既有 5 样本仍是 200 条规模，10,000 条规模的真实窗口没有数据。
- CI run `52055450251` 已完成三平台 CI/Wayland 门禁，release run `52055487836` 已完成三平台归档校验、安装生命周期 smoke 与安装态剪贴板 roundtrip；这些自动化结果不替代真实交互桌面中的 TCC/Accessibility、物理用户操作、完整自动粘贴和跨应用实际插入。Linux 原生窗口仍缺真实 X11/GPU `DISPLAY` 桌面证据，MVP 未整体完成。
- Developer ID 签名与公证（按 ADR-0006 不在本轮范围）、Gatekeeper 放行、`com.apple.quarantine` 下载隔离与干净 macOS 用户账号上的首次运行和升级验收（`.app` / `.dmg` 应用包打包本身已实现）。

## 安装、升级与卸载

Unix 发布归档包含可执行安装器。安装器先校验 SHA256，再在解压前检查归档成员路径和成员类型，拒绝路径穿越、符号链接、硬链接和设备节点，并检查安装目标及托管目录不是符号链接。验证通过后才把托管文件放入用户目录。默认目录是 `~/.local/opt/LumaClip`，可用 `LUMACLIP_INSTALL_DIR` 或 `--install-dir` 指定。重复安装同一托管目录只更新清单中列出的应用文件，不覆盖用户自行放入该目录的文件，也不修改或删除已有的历史与设置数据。

macOS 安装器要求 `bin/lumaclip-macos-pasteboard-helper` 存在且可执行，把它纳入 `.lumaclip-managed` 清单、暂存校验、备份回滚、升级替换与卸载清理。Linux 安装源不包含 helper，归档校验和安装边界都会拒绝意外携带该文件的 Linux 归档。

安装和升级会先在安装目录同级的 `.lumaclip-stage.*` 临时目录中完整复制并逐文件校验新发布文件与待提交标记，再把旧托管文件移入或复制到同级的 `.lumaclip-backup.*` 备份目录。只有全部托管文件切换成功后才原子替换 `.lumaclip-managed` 标记；复制或替换失败时会移除本次已经放入的新文件、恢复旧托管文件并保留原标记，随后清理 staging 与备份目录，因此可以直接重试。若回滚本身未完成，脚本会保留备份目录并输出其路径。staging 与备份目录位于安装目录之外，不进入发布归档或包清单，也不会在成功或可回滚的失败路径上残留。

Unix 安装器和卸载器会在目标校验前，于规范化后的安装目录父目录取得同一把 `.lumaclip-<安装目录名 SHA-256 前 32 位>.lock` advisory lock，并持有到暂存、备份、替换、标记提交、退出回滚与临时目录清理全部结束。锁文件名由安装目录名经 NFC 规范化并转为小写后的有界摘要生成，父目录和已有安装目录会先解析符号链接，因此等价 NFC/NFD 拼写和符号链接父路径共享同一把锁，超长目录名也不会触发文件名长度限制。锁由系统 `perl` 启动的独立监督进程持有；监督进程在 `flock` 前后显式核对父脚本 PID，父脚本在启动窗口退出时不会留下持锁孤儿，父进程退出或被强杀后锁随后随监督进程退出而释放，崩溃残留的锁文件不会阻塞重试。并发安装或卸载无法取得锁时会快速失败并输出固定提示“另一个安装或卸载正在进行，请稍后重试”。需要取锁时若系统缺少 `perl`，安装器与卸载器会以明确的初始化错误退出。锁文件本身持久保留以避免删除后重建的 inode 竞态，不属于 staging 或备份残留。

```bash
tar -xzf lumaclip-0.1.0-linux-x86_64.tar.gz -C /tmp/lumaclip-release
/tmp/lumaclip-release/install.sh /tmp/lumaclip-0.1.0-linux-x86_64.tar.gz
~/.local/opt/LumaClip/start.sh
~/.local/opt/LumaClip/uninstall.sh
```

Windows 发布 ZIP 提供相同生命周期的 PowerShell 入口，默认安装目录是 `%LOCALAPPDATA%\LumaClip\app`。安装前同样校验 SHA256 和 ZIP 成员路径，拒绝路径穿越、Windows 盘符或 ADS 冒号路径以及符号链接属性。从 ZIP 安装或升级时，安装器会先解压到系统临时目录下的 `lumaclip-install-*` 隔离目录，并在退出前（无论成功或失败）递归删除。托管文件切换同样使用安装目录同级的 `.lumaclip-stage.*` 与 `.lumaclip-backup.*` 目录：完整暂存并校验后才移动旧文件，失败时恢复旧托管文件与原标记，成功后才提交新标记。PowerShell 安装器会在取锁前创建缺失的嵌套父目录，并与卸载器使用同一同级 `.lumaclip-<安装目录名 SHA-256 前 32 位>.lock` 锁文件；锁文件在完整生命周期内保持 `FileShare.None` 独占 `FileStream`，进程退出或崩溃时由系统关闭句柄并释放锁，锁文件持久保留且不属于 staging 或备份残留。只有共享冲突或锁冲突才映射为固定并发提示，其他 I/O 错误按锁初始化失败报告。`smoke.ps1` 会在首次安装、重装、升级失败重试、全新嵌套父目录回滚、较长安装目录名和并发安装后断言系统临时目录、安装目录及其父目录没有临时目录残留。

```powershell
./install.ps1 -Source .\lumaclip-0.1.0-windows-X64.zip
& "$env:LOCALAPPDATA\LumaClip\app\start.ps1"
& "$env:LOCALAPPDATA\LumaClip\app\uninstall.ps1"
```

卸载默认保留历史与设置数据，包括 `settings` 中保存的自动粘贴开关、主题、语言、减少动效和自定义快捷键。只有显式传入 `--purge-data`（PowerShell 使用 `-PurgeData`）才会清理应用默认数据目录中清单内的已知文件，包括兼容历史 `history`、`history.sqlite`、`history.sqlite-journal`、`history.sqlite-wal`、`history.sqlite-shm`、`history.representations`、`history.ignored-sources`、`history.recovery` 系列文件、`settings`，以及原子写崩溃后可能残留的 `history.tmp.<pid>.<nanos>.<seq>`、`history.recovery.tmp.<pid>.<nanos>.<seq>` 和 `settings.tmp.<pid>.<nanos>.<seq>`。崩溃临时文件必须严格匹配上述三个完整前缀，后缀三段都只能是十进制数字。清理只枚举数据目录的直接子项，不拼接外部路径或递归进入子目录；任一匹配项是符号链接、Windows 重解析点、目录或其他非普通文件时，会在删除任何文件前整批失败。名称仅形似但不符合完整前缀和纯数字后缀的用户文件会保留。清理不会删除其他用户自建文件，不跟随符号链接，重复执行保持幂等。数据目录在清理后为空时会一并移除空目录，仍有用户文件时保留目录。即使应用安装目录已经被删除，显式清理选项仍会处理默认数据目录。升级或重装前仍应退出常驻进程。

Release workflow 会在上传前执行归档 smoke test，校验 SHA256、许可证与 `docs/` 文档、`lumaclip-native --version`、Linux `.desktop` 条件，以及安装、重复安装、已安装入口启动、默认卸载保留历史与 `settings`、显式清理删除已知历史、`settings` 与原子写崩溃临时文件、保留非托管用户文件和重复清理幂等契约。升级 smoke 会注入暂存复制失败与文件替换失败，确认旧版本和旧标记仍可回滚使用、没有 staging/备份残留，并确认随后重试与重复升级成功。并发 smoke 会同时启动两个不同版本升级并覆盖安装持锁期间的并发卸载，断言只有一个版本完整落地、托管标记与入口一致、用户文件保留、失败者给出固定取锁提示、不破坏成功者且没有 staging/备份残留；强杀持锁安装后还会确认旧锁不会阻塞重试，并验证监督进程在启动窗口失去父脚本时自行退出。Windows smoke test 同时验证首次安装、重装、失败重试与并发安装后不遗留 `lumaclip-install-*`、`.lumaclip-stage.*` 与 `.lumaclip-backup.*` 临时目录。Unix smoke test 同时验证安装器和校验器拒绝符号链接与路径穿越归档，验证显式清理拒绝通过符号链接、目录或 FIFO 访问原子写临时路径，并在预检失败前保持全部已知数据不变，验证 NFC/NFD 与符号链接父目录别名共享锁路径，验证纯 Wayland 会话允许启动并输出能力降级提示，验证既无 `DISPLAY` 又无 `WAYLAND_DISPLAY` 时拒绝启动，并验证安装目录消失后显式数据清理仍然有效。Unix 目标可以在本地复现：

```bash
# Linux 校验与冒烟
archive=""
for candidate in dist/*-linux-*.tar.gz; do
  if [[ -f "$candidate" ]]; then
    archive="$candidate"
    break
  fi
done
[[ -n "$archive" ]] || { echo "未找到 Linux 发布归档" >&2; exit 1; }
bash scripts/release/verify.sh "$archive" linux
bash scripts/release/smoke.sh "$archive" linux

# macOS 校验与冒烟（配对 .dmg 与 -app.tar.gz）
dmg="$(ls dist/*-darwin-*.dmg | head -n 1)"
app_archive="$(ls dist/*-darwin-*-app.tar.gz | head -n 1)"
bash scripts/release/verify.sh "$dmg" darwin
bash scripts/release/verify.sh "$app_archive" darwin
bash scripts/release/smoke.sh "$dmg" darwin "$app_archive"
```

Windows 目标可以在 PowerShell 中复现：

```powershell
$archive = (Get-ChildItem dist/*.zip | Select-Object -First 1).FullName
./scripts/release/verify.ps1 -Archive $archive
./scripts/release/smoke.ps1 -Archive $archive
```

无归档参数时，`smoke.sh` 在 Linux 上使用最小版本入口夹具验证脚本生命周期，在 macOS 上构建最小 `LumaClip.app`、`.dmg` 与 `-app.tar.gz` 夹具验证应用包结构、签名校验、负例拒绝、挂载复制与启动。该 smoke test 证明归档内容、安装入口、恶意归档拒绝规则和卸载边界，不替代 Windows、macOS、Linux X11 或真实 Wayland compositor 上的剪切板、权限和自动粘贴验收。

若要在对应 runner 的真实桌面会话中验证已安装发布产物的写入、观察、读回和清理闭环，可在 `Release artifacts` 的 `workflow_dispatch` 中开启 `real_clipboard_smoke`。Linux 使用 `scripts/release/installed-clipboard-smoke.sh <tar.gz> linux`，macOS 使用 `scripts/release/installed-clipboard-smoke.sh <dmg> darwin`（挂载 `.dmg`、将 `LumaClip.app` 复制到隔离目录后启动真实闭环并清理），Windows 使用 `scripts/release/installed-clipboard-smoke.ps1`。这两个入口会在存在可保存文本时先保存剪切板、在超时或失败时终止被测进程并恢复原内容；Linux X11 在干净会话没有 selection owner 时将其视为空剪切板并跳过恢复（不会伪造已有内容），真实保存失败、显示连接失败、缺少 xclip/xsel 或恢复失败仍会使步骤失败；未开启该输入时发布 tag 不会伪造真实剪切板通过结果。

## 性能检查

质量检查使用 `clipboard_domain::fixtures::generate_records(10_000)`、fake 外部端口与真实 `PersistentHistory` 临时 SQLite 运行 `scripts/benchmark/run.sh`。搜索、完整捕获、异步宿主与持续背压基准使用独立临时 SQLite，不连接生产数据库或网络，平台剪切板等外部端口仍为 fake，壳层状态与 `lumaclip` 常驻入口也不执行真实 GPU 绘制；真实图片缩略图基准直接驱动生产 `AsyncThumbnailStore` 完成真实解码、缩放与 PNG 编码，macOS 原生窗口采样通过 LaunchServices 启动真实 release `lumaclip-native` 与 GPUI 窗口。脚本记录并汇总以下指标：

- 基于 10,000 条 fixture 首屏结果创建应用服务与 GPUI 壳到状态可用的冷启动耗时
- 全局快捷键事件到 Quick Picker 状态可见并聚焦搜索框的耗时
- 10,000 条记录的新会话首次搜索耗时、热缓存搜索耗时和分页耗时
- 100 条首屏结果上的列表焦点滚动状态更新耗时
- `lumaclip` 常驻命令行入口的空闲 RSS 和线程数
- 10,000 条历史与 16 MiB 文本对象下，摘要命中更新与摘要未命中新增的完整捕获耗时、P50、P95、最大值和调用线程心跳等待
- 10,000 条背景历史与 16 MiB 文本插入下，真实 `ClipboardIoWorker`、`CaptureStorageActor`、`AsyncResidentHost` 与 `ShellProjection` 的异步宿主端到端 P50、P95、最大值和宿主 tick 分布
- 10,000 条背景历史叠加默认 10×16 MiB 连续捕获下的捕获队列背压、初始/背景就绪/各阶段累计峰值 RSS、宿主 tick、心跳与逐样本原始值
- 真实 4096×4096 PNG 经 `AsyncThumbnailStore` 后台解码、缩放与 256×256 PNG 编码的调度调用、生成耗时、调用线程心跳与 100 次缓存命中
- macOS 交互式桌面中真实 `lumaclip-native` 的热键到首帧 render 进入与呈现确认上界、真实窗口激活状态与尺寸、连续 `ArrowDown` 滚动帧分布，以及窗口隐藏后的空闲 RSS 与线程数（其他平台输出 `benchmark.native.status=skipped` 与 `skipped_reason=requires-macos-interactive-desktop`）

脚本输出每项指标的 `median`、`p95` 和 `max`，并记录、汇总 `background_records`、`peak_rss_initial_bytes`、`peak_rss_at_background_ready_bytes`、`worker_stall_before_ticks` 与 `heartbeat_unaccounted`，并严格校验持续背压基准的 `background_records==10000`；无 RSS 采样能力的平台输出 `unavailable` 而非 `0`，子进程均有界等待。`LUMACLIP_BENCHMARK_PROFILE=release` 可把状态层与常驻入口切换到发布构建，完整捕获、异步宿主、真实图片缩略图、持续背压与 macOS 原生窗口采样固定以 release 构建运行。`LUMACLIP_BENCHMARK_SAMPLES` 和 `LUMACLIP_BENCHMARK_IDLE_SECONDS` 控制样本数与空闲等待，持续背压基准与原生窗口采样按 `LUMACLIP_BENCHMARK_SAMPLES` 逐样本重复执行，`LUMACLIP_NATIVE_BENCHMARK_RECORDS`、`LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS` 与 `LUMACLIP_NATIVE_BENCHMARK_IDLE_MS` 控制原生采样的记录数、滚动步数与空闲等待。脚本严格拒绝 debug skipped、失败、缺失 `benchmark.backpressure.status=completed`、`benchmark.backpressure.cleanup!=ok`、`background_records` 不等于 10000、缩略图非 release/未完成/清理失败，以及 macOS 原生窗口采样未完成、窗口未激活、空闲前未隐藏或滚动帧数量不符。上一轮完整统一 release 5 样本（10,000 条背景叠加接入持续背压基准之前，含 `ps` 空闲采样、清理校验、真实图片缩略图与 5 次 macOS 原生窗口采样，日志 `/private/tmp/lumaclip-benchmark-final-unified.log`）中，同步 `ApplicationService::capture` 摘要命中更新 P50 1733.850 ms、P95/最大值 1800.065 ms、最小值 1695.802 ms，摘要未命中新增 P50 1599.436 ms、P95/最大值 1636.612 ms、最小值 1531.723 ms；fake 平台端口下 `async_host_16mib_insert` 端到端 P50 2781.919 ms、P95/最大值 2839.084 ms、最小值 2705.055 ms，共采集 11094 个宿主 tick，`ui_tick` P50 0.000 ms、P95 0.001 ms、最大值 5.003 ms。该轮持续 10×16 MiB 背压 `elapsed_ms` median 22686.819 ms、P95/最大值 24366.377 ms，峰值 RSS median 498.391 MiB、P95/最大值 514.297 MiB，`ui_tick_max_ms` median 5.624 ms、P95/最大值 6.665 ms，`heartbeat_max_ms` median 3.694 ms、P95/最大值 91.287 ms（样本 3 一次离群值）；每样本 `batches`、`delivered_records`、`verified_search_queries`、`final_history_revision` 均为 10，`backpressure_cap=8`、`worker_stall_before_ticks=5` 且 `cleanup=ok`。真实图片缩略图同轮调度调用 P50 0.139208 ms、后台生成 P50 77.235250 ms / P95 80.217875 ms、调用线程心跳最大 20.184583 ms、缓存命中 P50 0.000333 ms。macOS 原生窗口采样同轮首帧 render 进入 P50 45.507 ms / P95 53.136 ms，呈现确认上界 P50 104.710 ms / P95 125.616 ms，60 步滚动帧 P50 中位数 16.664 ms、最大值的最大值 22.904 ms，隐藏后空闲 RSS 中位数 104752 KiB、线程数中位数 12；呈现与滚动耗时包含等待下一帧信号的间隔，是保守上界，不是纯 GPU 绘制耗时。

修复后在 macOS arm64、Rust `1.100.1`、GPUI `=0.3.0`、release 下直接运行 `async_host_sustained_backpressure_benchmark` 连续 5 样本（日志 `/private/tmp/lumaclip-backpressure-review-fixes.log`），每样本 `background_records=10000` 并在背景就绪后计时：`elapsed_ms` median 21952.783 ms、P95/最大值 22528.081 ms；`peak_rss_initial_bytes` median 9273344 bytes（8.844 MiB）、P95/最大值 9273344 bytes（8.844 MiB）；`peak_rss_at_background_ready_bytes` median 33046528 bytes（31.516 MiB）、P95/最大值 33112064 bytes（31.578 MiB）；最终峰值 RSS median 519.094 MiB、P95/最大值 519.141 MiB（median 544309248 bytes、P95/最大值 544358400 bytes），`peak_rss_at_worker_backpressure_bytes` median 134414336、P95/最大值 134414336，`peak_rss_at_queue_saturation_bytes` median 291586048、P95/最大值 291651584；`ui_tick_p95_ms` 分别为 0.002、0.001、0.001、0.002、0.002 ms（median 0.002 ms、max 0.002 ms），`ui_tick_max_ms` median 3.751 ms、P95/最大值 4.019 ms；`heartbeat_p95_ms` median 1.508 ms、P95/最大值 1.512 ms，`heartbeat_max_ms` median 3.118 ms、P95/最大值 6.624 ms，`heartbeat_unaccounted` 全为 0；每样本 `background_records=10000`、`backpressure_cap=8`、`worker_stall_before_ticks=5`、`batches=10`、`delivered_records=10`、`verified_search_queries=10`、`final_history_revision=10`、`cleanup=ok`、`status=completed`。`getrusage` 各阶段值为进程生命周期累计峰值 RSS，不是瞬时 RSS；`backpressure_cap` 是宿主暂停 tick 饱和窗口内的累计轮询计数，不是实时队列占用；该端到端窗口验证 worker 容量 4 与稳定窗口，actor 32 MiB 输入预算与宿主单槽由独立确定性测试覆盖。该数据来自修复后代码直接运行持续背压基准的 5 个样本，不是完整 `scripts/benchmark/run.sh` 通过结果（此前统一脚本在无空闲资源采样阶段因受限会话禁止 `/bin/ps` 退出 1，完整统一脚本仍待后续执行）。后台提交仍处于秒级，宿主单次 tick 保持毫秒级，持续大对象仍可能形成队列积压，也未达到 150 ms 完整桌面链路目标。此前修复前直接 5 样本的 21957.586 ms / 9224192 bytes / 33079296 bytes / 518.797 MiB / `ui_tick_max_ms` 4.504 ms / `heartbeat_max_ms` 3.318 ms，以及 1723.463/2240.211 ms、1482.394/1572.772 ms、2684.571/2930.514 ms、9026 tick 与 22156.530 ms / 514.359 MiB 等更早记录均保留为历史快照。

历史镜像写入已改为 64 KiB 有界缓冲流式编码与同目录临时文件原子替换，流式编码增加冻结字面量。`MirrorFileWriter` 成功时显式 `flush`；取消、失败或提前析构通过 `into_parts` 丢弃缓冲，不会由 `BufWriter` 的 `Drop` 自动刷盘。同一路径使用单调递增发布代次，旧代次在 rename 前跳过并清理临时文件，已有目标在取消、写失败或 rename 失败时保持原字节；三类镜像仍分别原子替换，不保证跨文件崩溃原子性，也未实现 `fsync` 或掉电持久性。小预算确定性测试覆盖空队列单条超预算旁路、不生成 snapshot、后续超预算返回 `Full` 并合并完整快照且不丢更新，正常刷盘析构测试改用 `MirrorTestGate` 确定性门控。本轮 10,000 条背景叠加背压结果见上文“当前生产路径与本机验证记录”与上段。此前独立干净复跑的 497.828 MiB / 22269.300 ms / `ui_tick_max_ms` 4.240 ms / `heartbeat_max_ms` 3.631 ms，以及存在并发噪声的 496.734 MiB / `heartbeat_max_ms` 99.134 ms，均保留为更早独立观察，不能替代本轮直接 5 样本结果。

CI 的 Linux job 执行 `bash scripts/benchmark/run.sh`。上述数值覆盖同步状态层、`lumaclip` 常驻命令行入口、同步捕获服务链路、fake 平台端口下从 worker 到 actor 提交、`ShellProjection` 与 Quick Picker/搜索页刷新的异步宿主链路、真实 `AsyncThumbnailStore` 图片解码/缩放/PNG 编码与缓存命中，以及 10,000 条背景历史叠加默认 10×16 MiB 持续背压、初始/背景就绪/各阶段累计峰值 RSS、宿主 tick 与心跳。三平台原生窗口证据由手动 `Native desktop benchmark` workflow 运行 `scripts/benchmark/native-window.sh` 或 `scripts/benchmark/native-window.ps1`，只接受真实 `lumaclip-native` 进程的首帧、滚动和隐藏后 RSS/线程输出，缺少桌面时不写成通过。持续背压基准覆盖了 10,000 条背景叠加持续写入，但仍只覆盖 fake 平台端口、真实 SQLite/异步宿主无图形基准和异步宿主，不包含真实平台端口、真实 GPU 与完整 GUI 桌面链路、10,000 条规模真实 native 窗口采样或 150 ms 完整桌面链路。macOS 原生窗口既有 5 样本仍是 200 条规模，10,000 条规模的真实窗口没有数据。helper 慢/挂死 provider 已有交互式 macOS 独立用例证据；native benchmark run `52060254097` 已取得 Windows 与 `macos-15` 的真实首帧、原生窗口滚动和空闲资源样本，Linux release 构建成功但真实窗口步骤因没有 `DISPLAY` 未取得真实 X11/GPU 窗口证据。CI run `52055450251` 已完成三平台 CI/Wayland 门禁，release run `52055487836` 已完成三平台归档、安装生命周期 smoke 与安装态剪贴板 roundtrip；这些自动化结果不替代 TCC/Accessibility、真实桌面权限、物理用户操作和跨应用实际插入验收。详细边界见 [性能基准方法](performance-benchmark.md)。

## 历史恢复

正常退出或进程被终止后，下一次启动会重新打开已提交的本地历史、SQLite WAL 和伴随文件。SQLite 事务是权威提交点；JSON、内容表示和忽略规则三类兼容镜像由有序、有界且会合并旧待办的后台写入器以 64 KiB 有界缓冲流式发布。同一路径使用单调递增发布代次，旧代次在 rename 前跳过并清理临时文件；`MirrorFileWriter` 成功时显式 `flush`，取消、失败或提前析构通过 `into_parts` 丢弃缓冲，不由 `BufWriter` 的 `Drop` 自动刷盘，已有目标在取消、写失败或 rename 失败时保持原字节。三类镜像分别原子替换，不保证跨文件崩溃原子性，也未实现 `fsync` 或掉电持久性。镜像写入失败不会把已经提交的操作误报为失败，并会在后续提交或正常重开时尽量修复。强制终止时最后一个尚未发布的镜像更新可能落后一次提交，SQLite 仍负责恢复；若 SQLite 又恰好损坏，降级镜像可能缺少最近一次尚未发布的更新。正常关闭最多等待镜像刷盘 1.5 秒，超时后 SQLite 保留权威提交并在下次启动修复。文件无法读取或编码损坏时，服务返回稳定的 `history_read_failed` 或 `history_decode_failed` 错误代码，启动入口输出不包含文件路径的提示，并改用同一数据目录下独立的 `history.recovery` 历史继续运行。原始损坏文件保持不变，供用户备份后排查。若恢复历史也无法创建，启动入口输出脱敏错误并退出，不会把文件路径或历史正文写进日志。

默认数据目录由平台 adapter 提供。

| 平台 | 默认数据目录 |
| --- | --- |
| Windows | `%LOCALAPPDATA%\\LumaClip`，未设置 `LOCALAPPDATA` 时为 `$HOME/.lumaclip/data` |
| macOS | `~/Library/Application Support/LumaClip` |
| Linux | `${XDG_DATA_HOME:-$HOME/.local/share}/LumaClip` |

数据目录内以 `history` 为基名保存兼容历史文件、`history.sqlite`、`history.representations`、`history.ignored-sources` 及 SQLite 日志伴生文件。恢复历史使用 `history.recovery` 及对应的 `.sqlite`、`.representations`、`.ignored-sources` 和日志伴生文件。同一目录还保存应用设置文件 `settings`，其中包含自动粘贴开关、主题、语言、减少动效和自定义快捷键。原子写被强制中断时可能留下严格符合 `history.tmp.<pid>.<nanos>.<seq>`、`history.recovery.tmp.<pid>.<nanos>.<seq>` 或 `settings.tmp.<pid>.<nanos>.<seq>` 的普通文件。安装器不迁移或修改该目录，卸载器默认保留历史与设置。需要彻底清理应用管理的本地数据时，先退出常驻进程，再使用卸载器的 `--purge-data` 或 `-PurgeData` 删除清单内的已知历史、`settings` 与上述原子写崩溃临时文件。清理不会删除数据目录中的用户自建文件或跟随符号链接，只有目录完全没有剩余文件时才会移除空目录。手动删除整个数据目录会连同用户自建文件一起删除。

## 平台能力与权限

完整能力矩阵和权限原因写在打包内的 [平台能力与降级说明](platform-capabilities.md)。用户可见的要点如下。

- Windows 使用系统剪切板会话和 PowerShell 边界。自动粘贴取决于输入权限，全局快捷键取决于注册结果，缺失能力只关闭受影响功能。当前本机未编译或运行 Windows，真实剪切板闭环留给 Windows runner 验收。
- macOS 的生产入口通过同目录 `lumaclip-macos-pasteboard-helper` 子进程访问 `NSPasteboard`。helper 在独立进程主线程执行全部 AppKit 调用和 provider promise fulfillment，监督层提供超时、kill/wait、退避重启和写回结果未知语义，主进程的 `ClipboardIoWorker` 在后台串行采集与写回。helper 不可用时能力状态降级，主进程不会直接访问 AppKit。自动粘贴需要 Accessibility 权限，由 `PasteEffectWorker` 在独立线程执行。同一权限可用时，原前台目标会以内存中的 AX 窗口令牌精确抬升 focused/key window，令牌不持久化标题或路径。权限不可用时前台恢复降级到同一 `NSRunningApplication` 进程实例，已捕获窗口恢复失败则报告 `foreground_restore_failed` 并跳过自动粘贴。自动粘贴通过 `osascript` 调用 System Events 发送 Command+V，命令被接受不等同于目标应用实际插入。Secure Input、目标焦点变化或应用拒绝粘贴时，实际结果需要用户观察并在必要时手动粘贴重试，跨应用实际插入尚未由自动化验证。全局快捷键取决于注册结果并保留冲突提示。macOS 能力探测由后台缓存线程执行，打开界面、切换选择和读取快捷键状态不阻塞 UI 线程，也不在 UI 线程同步执行 `osascript`，探测失败时保留最近成功快照。
- Linux X11 需要 `DISPLAY`。`xclip` 或 `xsel` 提供剪切板能力，`xdotool` 提供前台窗口与自动粘贴能力，缺失时显示明确的不可用原因。当前本机未编译或运行 Linux，真实 X11 会话留给 Linux runner 验收。
- Wayland 允许启动，但剪切板后台能力依赖 compositor 的 data-control，全局快捷键依赖 GlobalShortcuts portal。当前自动粘贴和前台窗口恢复在该适配器上明确降级为不可用，手动打开、搜索和复制回剪切板仍可使用。
- 缺少权限或能力时，应用保留历史浏览和手动复制路径，并在能力状态中说明受阻功能。快捷键冲突不会由应用静默替换。

## 隐私回归

敏感内容默认在持久化前被排除，不进入历史文件、SQLite、`.representations` 文件、缩略图缓存、通知正文或诊断日志。捕获暂停期间的内容在恢复后不得补录，来源应用忽略规则在重启后继续生效。诊断日志只记录脱敏错误代码、耗时和能力状态，不记录剪切板正文、图片字节或文件路径。

敏感扫描同时覆盖带标签的密码、令牌和密钥，常见独立高置信令牌（`sk-`、`ghp_`、AWS 访问密钥与 JWT），RTF 隐藏目标组与编码字节，以及 HTML 脚本、属性、注释、实体编码与不可见文本。对象总大小上限为 16 MiB，RTF 分组嵌套深度上限为 256 层，预览输出上限为 1 MiB；达到 RTF 深度上限时按敏感内容保守拒绝，HTML 数字实体最多有界解析 32 位，超长引用失败关闭。RTF-only 预览先从控制字、隐藏组和转义中提取安全可见纯文本，再应用统一长度与敏感规则，不直接展示原始 RTF 语法。上述确定性扫描与持久化边界不替代真实 macOS 桌面授权和交互式敏感标记验收。

发布前运行隐私回归测试。该测试先写入普通对照内容，再注入同时包含敏感文本、HTML 和图片字节的观察结果，扫描整个临时数据目录并检查缩略图、通知和诊断端口没有收到敏感内容。

```bash
cargo test -p lumaclip-application --test privacy_regression --locked
```

## Wayland 发布说明

Windows、macOS 和 Linux X11 是完整基线目标。Linux Wayland 按 compositor 能力分级，不承诺所有 compositor 行为一致。

- Tier B 需要 compositor 提供 data-control，并且 GlobalShortcuts portal 可用。
- 缺少 data-control 时保留手动复制和手动打开路径，并显示后台剪切板采集不可用。
- 缺少 GlobalShortcuts portal 时保留手动打开路径，并显示快捷键不可用。
- 自动粘贴和前台窗口恢复按 compositor 与权限单独报告，当前适配器默认降级为不可用。
- 多表示写回优先尝试 `wl-clipboard-rs` 的 data-control 多 MIME 发布；协议不可用时回退单 target 的 `wl-copy`，并在失败时降级为纯文本。

发布说明必须列出实际测试过的 compositor 与版本、data-control 探测结果、GlobalShortcuts portal 注册结果、自动粘贴权限结果，以及仍可使用的降级路径。未探测到能力时使用“能力不可用”或“手动复制降级”描述。

当前自动化只覆盖 GNOME、KDE 和 Hyprland 风格的注入式能力矩阵，以及 portal 快捷键格式和失败降级契约；没有把 macOS 或无 compositor 的 CI 运行误报为 Wayland 实机验证。
