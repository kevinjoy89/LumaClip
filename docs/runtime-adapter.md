# 常驻运行时适配器

`lumaclip-gpui-shell` 暴露 `ResidentRuntime` 和 `ResidentRuntimeHandle` 作为单一事件边界：GPUI 窗口、系统托盘、全局快捷键和剪切板监听线程都向 `ResidentRuntimeHandle` 投递 `ResidentEvent`，由一个事件循环顺序驱动 `GpuiResidentShell` 和 `ApplicationService`。

仓库同时提供 `lumaclip` 可执行程序。它用 stdin 模拟平台事件源，便于在没有桌面会话或 GPUI 依赖的 CI 环境中验证常驻生命周期：

```text
printf 'library\nsearch hello\nquit\n' | cargo run -p lumaclip-gpui-shell --bin lumaclip
```

可用命令包括 `open`、`library`、`search <text>`、`pause`、`settings`、`clear`、`confirm`、`cancel`、`hotkey`、`escape` 和 `quit`。历史文件路径可通过 `LUMACLIP_HISTORY` 指定。

该适配器是可执行的事件循环和测试 seam，不伪装成操作系统原生 GPUI 集成。接入真实桌面版本时，平台代码替换 stdin 事件源，并保留相同的 `ResidentEvent` 合约；当前二进制会在后台线程通过 `ClipboardObservationPort` 轮询各平台适配器观测到的剪切板变化，并把完整的表示集合投递为 `ResidentEvent::Capture`。Windows、macOS 和 Linux X11 会注入对应的剪切板、前台窗口、自动粘贴和全局快捷键适配器；Wayland 对前台窗口恢复和自动粘贴明确降级，并通过能力探测报告 data-control 与 GlobalShortcuts portal 状态。

真实 GPUI 入口是 `lumaclip-native`（需要 `native-gpui` feature）。它在 GPUI 主线程创建托盘，非阻塞消费原生全局快捷键和托盘菜单事件，并由后台监听线程把剪切板变化投递到同一个 `ResidentRuntime`。`lumaclip` 仍保留为无桌面会话的 stdin/CI seam；两者共享 `GpuiResidentShell` 和 `ResidentEvent` 合约。

## 缩略图恢复契约

- `ApplicationService::resume_thumbnail_generation` 在启动阶段只扫描一页历史元数据并调度一个批次，恢复进度只保存条目标识、去重集合与分页游标，不保存图片观察或图片字节
- 恢复队列默认最多预留 `MAX_THUMBNAIL_RECOVERY_QUEUE_ENTRIES`（256）项与 `MAX_THUMBNAIL_RECOVERY_QUEUE_BYTES`（32 MiB）观察字节，单次推进默认最多调度 `MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES`（32）项与 `MAX_THUMBNAIL_RECOVERY_BATCH_BYTES`（32 MiB）观察字节。单条可进入队列的观察超过批次字节目标时仍单独推进，不会静默丢失
- `ResidentRuntime` 的空闲 tick、`ResidentRuntime::dispatch_pending` 以及快速选择器加载下一页结果都会调用 `advance_thumbnail_recovery`，逐步覆盖全部普通图片。超出队列预算的任务返回 `Deferred` 并保留待恢复标识，容量释放后继续调度，不产生错误或重复诊断
- 恢复扫描在读取内容表示前跳过敏感条目，真实调度失败继续使用既有脱敏降级诊断。缓存队列关闭后恢复状态被静默清除，不再尝试调度
- 图片单删或批删撤销会从已过滤的删除快照重建普通图片缓存键，立即同步到 `GpuiResidentShell` 的 `thumbnail_keys`，再把恢复条目送入同一预算队列。敏感、过期或重复撤销不会建立键或调度缩略图

## 应用设置持久化契约

`lumaclip_application::settings` 提供版本化的应用设置读写，宿主通过它把自动粘贴开关、主题、语言、减少动效和用户配置的全局快捷键从内存状态提升为跨重启配置。

### 存储位置与格式

- 设置文件名为 `settings`，与历史数据位于同一应用数据目录；`SettingsStore::open_in_data_dir(data_dir)`、`SettingsStore::open(path)` 和 `SettingsStore::alongside_history(history_path)` 均接受显式路径或目录，测试必须使用临时目录，不得触碰真实用户数据目录
- 当前格式版本为 `version=1`，固定六行键值：
  ```text
  version=1
  auto_paste_enabled=true
  theme=system
  locale=zh-CN
  reduced_motion=false
  hotkey=
  ```
- `theme` 仅接受 `system`、`light`、`dark`，`locale` 仅接受 `zh-CN`、`en-US`，`hotkey` 为空或不超过 128 字符且不含控制字符的快捷键文本
- 文件必须以换行结尾且包含全部字段；缺字段、重复键、未知键、非法值、非法 UTF-8 或超过 64 KiB 都视为损坏
- 写入先在同目录创建独占临时文件（Unix 权限 `0600`）并同步到磁盘，再原子替换目标文件；失败时清理临时文件并报告错误，不会部分覆盖既有有效设置

### 默认值、降级与诊断

- 设置文件缺失时使用 `AppSettings::default()`（自动粘贴启用、跟随系统主题、简体中文、不减少动效、无自定义快捷键），不产生降级诊断
- 读取失败、内容损坏或部分写入、版本未知时使用 `AppSettings::degraded_fallback()`（自动粘贴关闭，其余字段回到默认值），并通过 `SettingsLoad::degradation` 返回脱敏诊断
- 稳定诊断代码为 `settings_read_failed`、`settings_corrupt`、`settings_version_unsupported` 和 `settings_write_failed`
- 保存失败时返回 `UiEvent::Error` 与 `DiagnosticEvent`，保留本次运行的内存设置并继续运行，不会静默忽略，也不会破坏既有有效设置文件
- 所有设置错误与诊断只包含稳定代码和固定说明，不包含设置文件路径、原始设置内容、剪贴板正文或图片字节

### 应用服务与宿主接线

- `ApplicationService::with_settings(SettingsStore)` 在启动时加载设置；`settings()` 返回当前设置快照，`settings_degradation()` 返回启动降级诊断，`startup_hotkey()` 返回启动时应优先注册的持久化快捷键
- `set_auto_paste_enabled`、`set_theme_mode`、`set_locale`、`set_reduced_motion` 会同步更新内存并立即持久化，写入失败时返回脱敏 `UiEvent::Error`；`register_global_hotkey` 与 `replace_global_hotkey` 成功注册后保存快捷键，冲突失败时不会改写已持久化值
- `GpuiResidentShell::new` 已从 `service.settings()` 初始化主题、语言和减少动效，并从 `service.auto_paste_enabled()` 初始化自动粘贴开关。`service.settings_degradation()` 存在时，启动降级诊断会作为脱敏 `UiEvent::Error` 应用到初始视图状态
- `GpuiResidentShell::set_auto_paste_enabled`、`set_theme_mode`、`set_locale`、`set_reduced_motion` 已调用对应服务方法并立即持久化，返回的 `UiEvent::Error` 会交给视图。设置页与托盘命令共用同一入口
- 壳首次注册全局快捷键时优先使用 `service.startup_hotkey()`，仅在未配置时回退默认快捷键。`replace_global_hotkey` 仅在注册成功后保存快捷键，冲突失败不改写持久化值
- `lumaclip` 与 `lumaclip_native` 都已通过 `SettingsStore::alongside_history(&history_path)` 创建显式设置存储并调用 `with_settings`。`lumaclip_native` 在启动注册前读取持久化快捷键并把设置、历史与快捷键降级作为脱敏启动提示投递给视图，`lumaclip` 将设置降级诊断输出到 stderr 并通过同一壳注册路径使用持久化快捷键
