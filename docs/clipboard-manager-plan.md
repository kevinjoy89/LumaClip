# LumaClip（流光剪）落地方案

> 调研时间为 2026-12-22。本文把开源社区的共性能力收敛成 LumaClip（流光剪）这款开源、免费、离线优先、Rust 实现的桌面剪切板管理器方案。当前目录包含产品方案、架构决策、核心接口和 Spike 基础代码。领域词汇见 [术语表](../GLOSSARY.md)，关键取舍见 [ADR-0001](adr/0001-rust-gpui-local-first.md)、[ADR-0002](adr/0002-clipboard-item-identity.md)、[ADR-0003](adr/0003-resident-lifecycle-and-capability-degradation.md) 和 [ADR-0004](adr/0004-privacy-and-diagnostics-boundary.md)。本文保留为早期调研与落地方案参考，不是当前实现行为的权威说明。当前需求以 `.scratch/lumaclip-mvp/spec.md` 为准，交互与快捷键以 [跨平台 UI/UX 规范](ui-ux-spec.md) 和当前实现为准，旧方案与当前规格冲突时以后两者为准。

## 1. 结论摘要

建议做一款跨 Windows、macOS、Linux 的本地剪切板历史工具，首版只解决“复制一次，稍后快速找到并粘贴”这件事。

产品边界如下。

- 本地优先，默认不联网，不埋点，不提供云同步
- 常驻后台，仅在用户唤起时显示紧凑选择器
- 键盘优先，鼠标操作完整可用
- 首版支持文本、富文本/HTML、图片、文件与 URI
- 通过平台能力识别敏感剪切板，默认不落盘
- 使用 Rust 负责采集、策略、存储和粘贴，GUI 架构已经确定采用 GPUI。Tauri + TypeScript 仅作为对照研究，不进入实现主线
- Linux 明确区分 X11 与 Wayland 能力，不宣称“所有 Wayland 环境完整可用”

架构先固定为 Rust 核心 + 一个 UI shell。当前只比较 `Tauri 2 + TypeScript/Svelte` 与 `GPUI` 两条路线。具体优劣见 [两条主架构](architecture-shortlist.md) 和 [专项架构对比](architecture-comparison-gpui-tauri.md)。`Slint`、`Makepad`、`egui/eframe`、`iced` 和 `Rune` 保留为背景资料。核心技术选择是 `rusqlite`、平台原生剪切板适配层、`tray-icon`、`muda` 与 `global-hotkey`。GUI 在架构决策后锁定，不在实现中途切换。选定架构需要通过同一套视觉、IME、焦点、无障碍、冷启动和资源占用指标。`Rune`、`Xilem/Masonry`、`Floem` 和 `Jian` 作为观察项，不因 Star 增长直接进入生产依赖。候选比较见 [GUI 框架选型评估](gui-framework-evaluation.md)，社区证据见 [近两年 Rust 跨平台 GUI 社区调查](../research/rust-gui-community-2024-2026.md)，基础资料见 [GPUI Kit 官方仓库](https://github.com/longbridge/gpui-kit)、[Slint](https://slint.dev/)、[Makepad](https://github.com/makepad/makepad)、[egui 官方仓库](https://github.com/emilk/egui) 和 [Tauri 架构](https://v2.tauri.app/concept/architecture/)。

建议项目使用 `MIT OR Apache-2.0` 双许可证。MIT 提供最简复用路径，Apache-2.0 提供明确的专利授权和专利终止条款，两者都是 Rust 生态常见选择。若希望仓库只保留一个许可证，MIT 更符合“小而美”的定位，Apache-2.0 则更强调贡献者和专利风险边界。

## 2. 调研范围与证据

本次优先查看项目官方仓库、官方 README、官方文档和平台规范。用户已使用过的产品作为体验输入保留，其中“EcoPaste 卡顿”“Maccy 仅 macOS”“Paste 与 PastePal 闭源”属于用户提供的实际反馈，不把它们包装成未经验证的客观测量。

### 2.1 代表项目对比

| 项目 | 平台与许可 | 社区已验证的能力 | 对本项目的启示 | 需要避免的代价 |
| --- | --- | --- | --- | --- |
| [CopyQ](https://github.com/hluk/CopyQ) | Linux、Windows、macOS 13+；GPL-3.0 | 文本、HTML、图片和自定义格式，搜索过滤，编辑、标签、分组、快捷键、托盘、脚本，支持忽略指定窗口或文本 | 跨平台能力最完整，搜索、标签、忽略策略值得吸收 | 功能面很大，脚本系统和高度可配置界面会增加学习与维护成本 |
| [GPaste](https://github.com/Keruspe/GPaste) | GNOME；BSD-2-Clause | 守护进程、GTK 4、GNOME Shell 扩展、CLI，多历史，文本/富文本/HTML/图片/URI/颜色，可选加密 | 守护进程与 UI 分离、多历史、加密存储是成熟做法 | 强依赖 GNOME 生态，不能直接作为全平台方案 |
| [Clipy](https://github.com/Clipy/Clipy) | macOS 14+；MIT | 键盘唤起、历史、snippets、文本和图片等格式、设置快捷键 | 菜单栏和键盘优先交互简单有效 | macOS 专用，无法复用为跨平台产品 |
| [Maccy](https://github.com/p0deje/Maccy) | macOS Sonoma 14+；开源免费 | 轻量、键盘优先、搜索、直接复制或粘贴、固定项目、忽略类型、可调轮询间隔 | “小而快”的体验方向明确，固定项目应进入核心范围 | 依赖 macOS 权限与平台能力，不能覆盖其他系统 |
| [EcoPaste](https://github.com/ayangweb/EcoPaste) | 当前 v2.1.0 支持 Windows 10/11、macOS 13+；Apache-2.0 | v2.0 起采用 Go、NSGo、AppKit 的原生 macOS 架构，v2.1.0 增加 Windows 原生支持，包含文本/富文本/图片/文件、分组、搜索、预览、备注、来源应用规则、备份恢复 | Rust-first、跨平台和格式覆盖值得保留 | 用户反馈存在明显卡顿。方案不复用 WebView UI，采集与渲染也不在同一条阻塞链路 |
| [greenclip](https://github.com/erebe/greenclip) | Linux，面向 rofi；BSD-3-Clause | 静态二进制、rofi 集成、固定历史、黑名单、小图片、X Primary selection | CLI 与选择器解耦，黑名单和固定历史很实用 | 依赖 rofi，图片大小受限，无法直接粘贴回原窗口 |
| [Diodon](https://github.com/diodon-dev/diodon) | Linux Unity/GTK；GPL 系列 | 托盘、历史、持久化、一次粘贴全部等传统能力 | 说明系统托盘和历史持久化仍是基础能力 | 官方标注低维护状态，不作为新项目的架构模板 |
| [Pano](https://extensions.gnome.org/extension/5278/pano/) | GNOME Shell 扩展 | 可视化历史、图片和文本预览 | 视觉预览可以作为后续增强 | GNOME 扩展和依赖较重，不能直接代表全平台体验 |
| [Ditto](https://github.com/sabrogden/Ditto) | Windows；开源 | 文本、图片、HTML、自定义格式，托盘、快捷键、历史粘贴 | Windows 的格式保真和快速粘贴值得纳入测试 | 平台单一，不能作为跨平台实现基础 |

### 2.2 技术事实

- CopyQ 官方功能清单明确覆盖 Linux、Windows、macOS，支持自定义格式、搜索、标签、快捷键、忽略窗口和脚本。详见 [CopyQ README](https://github.com/hluk/CopyQ#readme)。
- CopyQ 的安全文档说明了敏感剪切板标记的实际差异。Windows 可见 `ExcludeClipboardContentFromMonitorProcessing`、`CanIncludeInClipboardHistory`、`CanUploadToCloudClipboard` 等标记，macOS 可见 `application/x-nspasteboard-concealed-type`，Linux 常见 `x-kde-passwordManagerHint=secret`。详见 [CopyQ 安全文档](https://github.com/hluk/CopyQ/blob/master/docs/security.rst)。
- Windows 官方 API 提供 `AddClipboardFormatListener`，Rust 可通过 `windows`/`windows-sys` 使用。参考 [AddClipboardFormatListener Rust 文档](https://docs.rs/windows-sys/latest/windows_sys/Win32/System/DataExchange/fn.AddClipboardFormatListener.html)。
- macOS 的 `NSPasteboard.changeCount` 会在所有权变化时递增，适合作为稳定的变化令牌。参考 [Apple NSPasteboard changeCount](https://developer.apple.com/documentation/appkit/nspasteboard/changecount)。
- `arboard` 能跨 Linux、macOS、Windows 读写文本和图片，但 Linux Wayland 依赖 compositor 对 data-control 协议的支持，而且剪切板内容可能由上一个应用托管。参考 [arboard README](https://github.com/1Password/arboard) 与 [arboard Clipboard 文档](https://docs.rs/arboard/latest/arboard/struct.Clipboard.html)。
- Wayland 的 `ext-data-control-v1` 设计目标就是让客户端承担剪切板管理器角色，但并非每个 compositor 都提供它。参考 [Wayland ext-data-control-v1](https://isaacfreund.com/docs/wayland/ext-data-control-v1/)。
- Wayland 无窗口程序可以使用 `wl-clipboard-rs`，该库支持 `ext-data-control` 或 `wlr-data-control`，并提供敏感内容标记。参考 [wl-clipboard-rs 文档](https://docs.rs/wl-clipboard-rs/latest/wl_clipboard_rs/)。
- `global-hotkey` 官方文档当前将 Linux 支持标为 X11 only。Wayland 应通过 XDG Desktop Portal 的 GlobalShortcuts，Rust 可使用 `ashpd`。参考 [global-hotkey 文档](https://docs.rs/global-hotkey/latest/global_hotkey/)、[XDG Global Shortcuts 规范](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html) 与 [ashpd GlobalShortcuts](https://docs.rs/ashpd/latest/ashpd/desktop/global_shortcuts/)。
- `rusqlite` 的 `bundled` 特性会编译并链接自带 SQLite，适合控制桌面应用的部署一致性。SQLite FTS5 适合做历史搜索。参考 [rusqlite 文档](https://docs.rs/crate/rusqlite/latest) 与 [SQLite FTS5 文档](https://www.sqlite.org/fts5.html)。

## 3. 产品定义

### 3.1 目标用户

- 经常在编辑器、浏览器、终端、设计工具之间复制内容的开发者和知识工作者
- 需要跨 Windows、macOS、Linux 使用相同操作习惯的人
- 关注本地隐私，不愿把剪切板上传云端的人

### 3.2 一句话价值

用一个全局快捷键打开历史，输入几个字符，回车即可把过去复制过的内容放回当前工作流。

### 3.3 非目标

- 首版不做云同步、账号体系和远程中继
- 首版不做 OCR、AI 改写、翻译、自动化脚本市场
- 不试图替代系统自带的密码管理器或安全剪切板
- 不承诺所有 Linux compositor 都提供同等能力

## 4. 功能分层

### 4.1 MVP 必须完成

| 能力 | 具体要求 | 验收重点 |
| --- | --- | --- |
| 常驻采集 | 监听系统剪切板变化，进程重启后仍可恢复历史 | 复制后 300 ms 内进入本地队列，写入不阻塞 UI |
| 格式 | 文本、HTML/富文本、图片、文件/URI | 同一条剪切板可保留多个 MIME 表示，粘贴时优先最丰富且兼容的表示 |
| 历史列表 | 按最近使用排序，显示类型、时间、来源应用（能获取时） | 10000 条历史滚动和打开保持流畅 |
| 全局唤起 | 默认快捷键可配置，打开紧凑选择器 | Windows、macOS、Linux X11 可用，Wayland 走 portal 或展示明确降级状态 |
| 搜索 | 输入即搜，文本和 URL 使用 FTS5，图片和文件使用类型/名称/时间过滤 | 10000 条文本历史的首个结果在 50 ms 级别返回 |
| 恢复 | 选择后复制回系统剪切板，可选自动粘贴到原前台窗口 | 自动粘贴失败时至少保证复制成功并提示 |
| 固定项目 | 固定文本、图片、文件，固定项不因容量清理被删除 | 固定项与普通历史有清晰分区 |
| 去重 | 相同内容和相同格式不重复堆积，重复内容更新时间上移 | 不误删不同格式或不同文件内容 |
| 管理 | 删除单条、批量删除、清空普通历史、暂停采集 | 清理操作有撤销窗口或二次确认 |
| 隐私策略 | 识别平台敏感标记，默认不保存。支持黑名单应用、暂停采集和自动过期 | 密码管理器复制的内容不进入数据库和缩略图缓存 |
| 托盘/菜单栏 | 显示运行状态、打开历史、暂停、设置、退出 | 无主窗口时仍可操作 |
| 本地化 | 简体中文、英文 | 所有用户可见文本可翻译 |
| 跨平台视觉质量 | Quick Picker 快速粘贴 + Library 完整整理，卡片预览、集合、锁定、浅色/深色主题 | 热键到选择器首帧、焦点恢复、IME、无障碍和 10000 条历史滚动满足 UI 验收标准 |

### 4.2 1.0 建议加入

- 标签和收藏夹
- 纯文本粘贴、去除格式粘贴
- 可配置保留条数、单项大小、总容量和按时间自动过期
- 导出/导入加密备份
- 图片缩略图和文件图标
- Hot Edge、网格视图和可调卡片密度
- 临时多项粘贴队列
- 来源应用黑名单和按来源应用过滤
- 多选批量操作
- CLI，例如 `clipboard list`、`clipboard copy <id>`、`clipboard pause`
- 崩溃恢复、数据库迁移和诊断日志导出

### 4.3 后续增强

- Linux Primary selection
- 命名历史或工作区
- 通过系统密钥环保存数据库密钥，启用可选的加密存储
- 插件化动作，但必须有权限边界和明确的本地执行提示
- 端到端加密的局域网同步。只有在单机体验稳定后再评估
- 预览 Markdown、代码高亮、颜色和二维码

## 5. UI/UX 目标

界面和交互以 [跨平台 UI/UX 规范](ui-ux-spec.md) 为准。产品采用 Quick Picker 和 Library 两个层级。Quick Picker 负责快速搜索和粘贴，Library 负责长期历史、集合、预览和批量整理。目标是形成独立、漂亮、清晰且可维护的视觉系统，不绑定任何单一商业产品的外观。

## 6. 交互方案

### 6.1 默认路径

1. 用户在任意应用复制内容
2. 后台监听器读取所有可用表示，先做敏感判断，再做大小限制、摘要和去重
3. 历史写入内存队列和 SQLite，图片及大对象写入内容寻址文件
4. 用户按全局快捷键
5. 紧凑选择器获得焦点，搜索框自动聚焦，列表显示最近项目
6. 输入关键词过滤，方向键选择，回车执行复制或粘贴
7. 选择器关闭，原应用继续工作

### 6.2 关键交互约定

- `Enter` 默认执行“写回全部可用表示到剪切板并尝试自动粘贴”
- `Shift+Enter` 只写回纯文本表示，随后按自动粘贴设置决定是否模拟粘贴，关闭自动粘贴时只保留纯文本写回
- 早期草案中的 `Alt+Enter` 纯文本粘贴未进入当前 MVP，纯文本写回使用 `Shift+Enter`
- `P` 固定/取消固定
- `Delete` 删除，`Ctrl/Cmd+Delete` 批量清理
- 选择器失去焦点时默认关闭，设置中可改为保持打开
- 自动粘贴失败时不重试循环，提示用户使用系统粘贴快捷键

## 7. Rust 技术架构

### 7.1 进程模型

MVP 采用单进程多线程，避免本地 socket 和多进程生命周期复杂度。GPUI 主线程负责 GUI、托盘和平台要求必须在主线程运行的 API。采集、缩略图、索引和数据库写入在后台 worker 中运行，线程之间只传递有界消息。

后续若要支持多个前端，再把 `clipboard-daemon` 拆成独立进程，通过本地 socket 或命名管道通信。

```text
┌──────────────────────────────────────────────────────┐
│ app 主线程                                            │
│ GUI candidate + tray-icon + muda + hotkey event loop │
└───────────────┬───────────────────────┬──────────────┘
                │ bounded channel       │ command channel
┌───────────────▼──────────────┐  ┌─────▼──────────────────────┐
│ capture worker                │  │ storage worker             │
│ native watcher                │  │ SQLite + FTS5 + blob store │
│ normalize / policy / dedupe   │  │ migration / retention      │
└───────────────┬──────────────┘  └────────────────────────────┘
                │
┌───────────────▼───────────────────────────────────────┐
│ platform adapters                                      │
│ Windows / macOS / Linux X11 / Linux Wayland           │
│ clipboard, active window, paste, hotkey, directories  │
└────────────────────────────────────────────────────────┘
```

### 7.2 Cargo workspace 建议

```text
crates/
  clipboard-domain/       # Clip、Representation、Policy、排序、去重
  clipboard-storage/      # SQLite、FTS5、blob、迁移、备份
  clipboard-platform/     # 平台 trait 和能力探测
  clipboard-platform-win/ # AddClipboardFormatListener、Win32 粘贴
  clipboard-platform-mac/ # NSPasteboard、Accessibility、Keychain 可选
  clipboard-platform-x11/ # x11rb/XFixes、X11 热键与选区
  clipboard-platform-wl/  # ext/wlr data-control、XDG GlobalShortcuts
  clipboard-app/          # 组装、事件总线、配置、日志
  clipboard-ui-gpui/      # GPUI 原生 UI shell
  clipboard-cli/          # 可选 CLI
```

Rust 核心不依赖 TypeScript，也不依赖具体 GUI 组件。当前实现只进入 `clipboard-ui-gpui`，核心 crate 与 UI shell 保持边界分离。

### 7.2.1 Tauri 对照路线

Tauri + TypeScript 只保留为架构比较资料。它不创建当前 workspace crate，不进入 LumaClip 的实现主线。相关优劣和迁移案例见 [GPUI 与 Tauri + TypeScript 架构对比](architecture-comparison-gpui-tauri.md)。

### 7.3 建议依赖

| 目的 | 选择 | 说明 |
| --- | --- | --- |
| GUI | `GPUI` | 架构已经冻结。按视觉令牌和交互契约实现 GPUI shell，再验证窗口、热键、托盘、IME、焦点、AccessKit、Wayland 和常驻内存 |
| 托盘 | `tray-icon` | Windows、macOS、Linux 系统托盘适配 |
| 菜单 | `muda` | 跨平台菜单和托盘菜单 |
| 热键 | `global-hotkey` | Windows、macOS、Linux X11。Wayland 使用 `ashpd` 的 GlobalShortcuts 适配 |
| 文本/图片读写 | `arboard` 作为通用路径 | 复杂格式和监听使用原生适配，不把 `arboard` 当成唯一真相 |
| Windows 监听 | `windows` 或 `windows-sys` | `AddClipboardFormatListener` 和 `WM_CLIPBOARDUPDATE` |
| macOS 监听 | `objc2`/`objc2-app-kit` | 读取 `NSPasteboard.changeCount`，主线程 API 按平台要求执行 |
| X11 | `x11rb` | XFixes 选择所有权变化和剪切板数据读取 |
| Wayland | `wl-clipboard-rs`、`wayland-client`、`ashpd` | 以 data-control 和 portal 能力探测为前提 |
| 数据库 | `rusqlite` + `bundled` | 固定 SQLite 版本，减少系统依赖差异 |
| 搜索 | SQLite FTS5 | 文本、标题、文件名建立索引 |
| 路径 | `directories` | 遵循 XDG、Known Folder 和 macOS 标准目录 |
| 序列化 | `serde`、`serde_json`、`toml` | 设置、导出格式和 IPC 契约 |
| 日志 | `tracing`、`tracing-subscriber` | 默认只写本地诊断日志，不记录剪切板正文 |
| 密钥环 | `keyring` | 仅在用户开启加密存储后使用 |

### 7.4 数据模型

`clips` 表保存可检索元数据，`representations` 表保存同一剪切板事件的多个格式，`blobs` 记录外部对象，`tags` 和 `clip_tags` 为 1.0 预留。正文和图片不直接塞进历史列表查询中。

```sql
clips(
  id TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  source_app TEXT,
  is_pinned INTEGER NOT NULL DEFAULT 0,
  is_sensitive INTEGER NOT NULL DEFAULT 0,
  dedupe_hash BLOB NOT NULL,
  byte_size INTEGER NOT NULL,
  preview TEXT
)

representations(
  id INTEGER PRIMARY KEY,
  clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
  mime TEXT NOT NULL,
  storage_kind TEXT NOT NULL,
  inline_bytes BLOB,
  blob_path TEXT,
  byte_size INTEGER NOT NULL,
  UNIQUE(clip_id, mime)
)

clip_search(
  clip_id TEXT PRIMARY KEY,
  content TEXT,
  source_app TEXT,
  file_names TEXT,
  tokenize = 'unicode61'
)
```

存储规则如下。

- 小文本和短 HTML 可内联到 SQLite，大图片、文件和超过阈值的二进制写入内容寻址文件
- 每条记录保存 SHA-256 或 BLAKE3 摘要，去重比较使用格式集合和内容摘要
- 数据库使用 WAL，写入通过单 worker 串行化
- 任何用户可见的预览都从受限长度的摘要生成，避免把完整密码写入日志或通知

### 7.5 平台能力矩阵

| 能力 | Windows 10/11 | macOS 13+ | Linux X11 | Linux Wayland |
| --- | --- | --- | --- | --- |
| 监听剪切板 | 原生事件 `AddClipboardFormatListener` | `changeCount` 低频轮询 | XFixes 事件 | data-control，取决于 compositor |
| 文本/图片读写 | 支持 | 支持 | 支持 | 支持，取决于 compositor |
| 文件/URI | 支持 | 通过 pasteboard UTI | URI/文件列表 | MIME 文件列表，需测试 |
| 全局热键 | 支持 | 支持 | `global-hotkey` | XDG GlobalShortcuts portal |
| 自动粘贴 | 前台窗口 + 输入模拟 | Accessibility 权限 | XTest 或桌面能力 | 受 compositor 安全策略限制 |
| 来源应用 | 应用名称或标识 | 需 Accessibility 或 NSWorkspace 辅助 | X11 应用属性 | 可能不可用 |
| 推荐首版状态 | Tier A | Tier A | Tier A | Tier B，能力探测后启用 |

Wayland 不能用轮询伪装成完整支持。若 compositor 没有 data-control，程序应显示“当前会话无法后台持久化剪切板”，并保留手动粘贴、CLI 或系统剪切板读取的降级路径。

## 8. 性能和稳定性目标

这些指标是产品验收目标，不是对现有项目的测量结论。

- 冷启动到托盘可用小于 500 ms，目标机器为近五年普通笔记本
- 全局快捷键到选择器首帧小于 100 ms，P95 小于 150 ms
- 监听到历史记录入队 P95 小于 300 ms
- 10000 条历史搜索 P95 小于 50 ms
- 空闲 CPU 小于 1%，空闲内存目标小于 60 MB，不含操作系统图形共享内存
- 选择器只加载可见行，图片缩略图异步解码，禁止在 UI 线程读取原图
- 数据库写入失败不能阻塞剪切板读取，使用重试队列并在托盘状态中提示
- 任意单条内容超过默认 8 MiB 时只保存摘要，用户可在设置中提高上限

## 9. 隐私与安全默认值

1. 所有历史只保存在用户本机，默认不开网络权限和遥测
2. 先判断敏感标记，再读取正文和图片
3. 默认黑名单包括密码管理器和系统安全输入来源，用户可手动覆盖
4. 日志中禁止写剪切板正文、完整 URL 查询参数、文件内容和图片字节
5. 提供一键暂停采集、退出即清空临时内存、清空普通历史和按时间自动过期
6. 可选的加密存储放在 1.0 之后，密钥保存在系统密钥环，无法获得密钥环时不静默降级为明文加密假象
7. 自动粘贴只在用户明确选择后执行，防止后台窗口获得意外输入
8. 导入文件先解析到临时目录，校验格式、大小和路径穿越，成功后再原子替换

## 10. 交付路线图

### 阶段 0：验证平台难点，1 周

- 建立最小 Cargo workspace
- 在 Windows、macOS、Linux X11 验证监听、读取、写回、自动粘贴
- 在 GNOME Wayland、KDE Wayland、Hyprland 至少各验证一次 data-control 和 GlobalShortcuts
- 记录每个平台所需权限、依赖和失败模式
- 产出能力探测 API 和 CI 构建矩阵

### 阶段 1：MVP 核心链路，2 至 3 周

- SQLite schema、迁移、去重、保留策略
- 文本、HTML、图片、URI 的历史存储
- 托盘、默认快捷键、键盘选择器
- 复制恢复、纯文本粘贴、删除、固定、暂停
- 敏感标记和应用黑名单

### 阶段 2：跨平台打磨，2 周

- 文件列表和图片缩略图
- Windows、macOS、Linux X11 安装包
- Wayland 能力探测、portal 热键和降级提示
- 崩溃恢复、数据库备份、导入导出
- 可访问性、深色模式、本地化

### 阶段 3：1.0 质量门槛，1 至 2 周

- 端到端测试和性能基准
- 安全审计重点检查敏感内容、日志、临时文件和导入路径
- 发布说明、隐私政策、贡献指南、问题模板
- 选择稳定版本号和升级迁移策略

## 11. 测试方案

### 11.1 单元测试

- MIME 规范化和最丰富格式选择
- 摘要、去重、固定项和保留策略
- 敏感标记识别
- FTS5 查询转义和排序
- 数据库迁移、损坏恢复和原子导入
- 配置默认值与版本升级

### 11.2 平台集成测试

- 文本、换行、Unicode、HTML、RTF、PNG、文件 URI
- 从浏览器、终端、编辑器、密码管理器、文件管理器复制
- 连续快速复制、重复复制、超大对象、应用退出后恢复
- 选择器搜索、复制、自动粘贴、纯文本粘贴
- 多显示器、深色模式、缩放、键盘布局和权限缺失

### 11.3 性能测试

- 1k、10k、100k 历史记录下的冷启动、搜索和滚动
- 频繁图片复制下的 CPU、内存、磁盘写入
- 数据库 WAL 长时间运行和异常退出恢复
- 热键唤起 P50/P95 延迟

### 11.4 CI 目标

- Linux X11：Ubuntu LTS，包含 Xvfb 和基础托盘测试
- Linux Wayland：容器或虚拟机中覆盖至少一个 compositor，并把不支持的能力标为允许失败项
- macOS：Intel 与 Apple Silicon 构建，至少一次 Accessibility 手工验收
- Windows：x64 构建，剪切板事件和安装包烟囱测试
- `cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --workspace`

## 12. 发布与运维

- Windows 发布 MSIX 或安装包，优先支持用户级安装
- macOS 发布签名和 notarization 的 DMG，说明 Accessibility 权限用途
- Linux 发布 AppImage 作为通用包，并提供 deb。后续再补 Flatpak
- 提供 SHA-256 校验和、可复现构建说明与 SBOM
- 自动更新属于可选能力，首版可只提供手动更新，避免引入联网常驻逻辑
- 诊断包只包含版本、平台能力、日志和统计摘要，不包含剪切板正文

## 13. 主要风险与应对

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| Wayland compositor 能力不一致 | 后台监听、自动粘贴或热键不可用 | 启动时能力探测，分层支持，UI 明示降级，不做虚假兼容 |
| macOS Accessibility 权限 | 自动粘贴和来源应用信息受限 | 首次使用解释权限用途，复制回剪切板永远可用 |
| 图片和文件导致磁盘膨胀 | 长时间运行占用高 | 默认上限、内容寻址、缩略图异步生成、定期清理 |
| 敏感内容泄漏 | 严重隐私风险 | 读取前检测标记，日志禁正文，黑名单和暂停开关，安全测试覆盖 |
| UI 卡顿 | 直接影响用户对产品的信任 | UI 线程只做状态更新，数据库和解码放 worker，禁止全量列表渲染 |
| 平台依赖升级 | 构建和发布失败 | 锁定兼容版本，Cargo workspace，CI 先于功能扩展 |
| 过早加入同步和插件 | 范围失控 | 1.0 前不做网络功能和任意代码执行扩展 |

## 14. 首个迭代的完成定义

以下条件全部满足才算 MVP 完成。

- 在 Windows 10/11、macOS 13+、Linux X11 复制文本后，能用全局快捷键搜索并恢复
- 文本、HTML、PNG、文件 URI 至少有一个跨应用端到端用例
- 普通历史重启后可恢复，固定项不会被容量清理
- 相同内容不会无限重复，清空和暂停均可从托盘完成
- 密码管理器或带敏感标记的内容不写入数据库，不生成缩略图，不进入日志
- 10000 条文本历史下搜索 P95 小于 50 ms，选择器首帧 P95 小于 150 ms
- Linux Wayland 不支持时，应用能解释原因并提供可用的复制回剪切板降级路径
- 所有默认行为、权限需求、数据目录和删除方式都写入用户文档

## 15. 已确认的产品决策

设计访谈已经完成，以下决策作为后续实现的稳定输入。

1. 产品名称为 `LumaClip`，工具名为 `Luma Clip`，中文名为“流光剪”
2. 架构固定为 Rust 核心 + GPUI，Tauri + TypeScript 只保留为对照资料
3. Windows、macOS 和 Linux 都是产品目标。Windows 与 macOS 为完整体验基线，Linux X11 为完整体验基线，Wayland 按 compositor 能力分级
4. 默认历史上限为 10,000 条或 30 天，固定条目不参与自动清理
5. 默认启用“写回剪切板并尝试自动粘贴”，设置中可关闭自动粘贴
6. 敏感内容默认不落盘，不生成缩略图，也不进入日志
7. 首版不提供账号、云同步、网络遥测、数据库加密、导入导出和加密备份
8. 首版支持简体中文和英文，包含键盘操作、可见焦点、屏幕阅读器语义和减少动效
9. 项目采用 `MIT OR Apache-2.0` 双许可证
