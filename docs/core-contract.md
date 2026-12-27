# Rust 核心接口契约

这份契约定义 `clipboard-domain` 的平台无关剪切板领域接口。领域层使用 `#![forbid(unsafe_code)]`，不依赖具体 GUI 框架、外部运行时或平台窗口 API。

## 领域对象

```rust
pub struct ClipRecord {
    pub id: i64,
    pub kind: ClipKind,
    pub preview: String,
    pub plain_text: Option<String>,
    pub source_app: Option<SourceApp>,
    pub created_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
    pub pinned: bool,
    pub sensitive: SensitiveState,
}

pub enum ClipKind {
    Text,
    Html,
    Image,
    FileUri,
}

pub enum SensitiveState {
    Normal,
    Excluded,
    PendingReview,
}

pub struct SourceApp {
    pub process_name: String,
    pub display_name: Option<String>,
}
```

## 查询接口

```rust
pub enum PinnedFilter {
    All,
    PinnedOnly,
    UnpinnedOnly,
}

pub struct SearchQuery {
    pub text: String,
    pub offset: u32,
    pub limit: u32,
    pub kind: Option<ClipKind>,
    pub pinned_filter: PinnedFilter,
}

pub struct SearchPage {
    pub items: Vec<ClipRecord>,
    pub total: u32,
    pub next_offset: Option<u32>,
}
```

搜索、排序、分页和敏感内容过滤由 Rust 核心完成。UI 只接收当前视口所需的分页数据。

## UI 命令

```rust
pub enum UiCommand {
    Search(SearchQuery),
    Select { id: i64, mode: PasteMode },
    TogglePinned { id: i64 },
    Delete { id: i64 },
    DeleteMany { ids: Vec<i64> },
    /// 撤销最近一次单条或批量删除
    UndoDelete,
    ClearHistory,
    /// 请求显示清空全部历史的确认状态
    ClearAll,
    /// 在确认状态下清除全部历史
    ConfirmClearAll,
    /// 取消清空全部历史的确认状态
    CancelClearAll,
    PauseCapture { paused: bool },
    /// 设置来源应用的持久忽略状态
    SetSourceAppIgnored {
        process_name: String,
        ignored: bool,
    },
    ClosePicker,
}

pub enum PasteMode {
    Default,
    PlainText,
}
```

## 强类型错误码与自动粘贴失败原因

领域事件不携带裸字符串错误码、未本地化错误正文或自由中文原因，所有用户可见文案均由界面层通过 `StringKey`（简体中文 / 英文）渲染：

```rust
pub enum ErrorCode {
    AutoPasteFailed,
    AutoPasteUnavailable,
    BlockingPathForbidden,
    CaptureActorCaptureQueueFull,
    CaptureActorInputChannelClosed,
    CaptureUnsupported,
    ClearAllConfirmationRequired,
    ClipNotFound,
    ClipboardChangeMonitorUnavailable,
    ClipboardChangedDuringRead,
    ClipboardIdle,
    ClipboardReadFailed,
    ClipboardSizeLimitExceeded,
    ClipboardUnavailable,
    ClipboardWriteFailed,
    ClipboardWriteProtocolViolation,
    ClipboardWriteUnavailable,
    ForegroundCaptureFailed,
    ForegroundRestoreFailed,
    ForegroundUnavailable,
    HistoryDecodeFailed,
    HistoryDeleteFailed,
    HistoryMirrorAborted,
    HistoryOpenFailed,
    HistoryReadFailed,
    HistoryRecovered,
    HistorySearchFailed,
    HistoryUnavailable,
    HistoryWriteFailed,
    HotkeyConflict,
    HotkeyInvalid,
    HotkeyRegistrationFailed,
    HotkeyUnavailable,
    MacosClipboardReadFailed,
    MarkUsedFailed,
    NativeClipboardUnavailable,
    NativePasteboardUnavailable,
    PlatformCommandFailed,
    PlatformCommandTimeout,
    PlainTextUnavailable,
    RichRejected,
    SettingsCorrupt,
    SettingsReadFailed,
    SettingsVersionUnsupported,
    SettingsWriteFailed,
    SourceAppInvalid,
    SourceIgnoreUnsupported,
    StartupDegraded,
    ThumbnailDegraded,
    ThumbnailGenerationUnavailable,
    ThumbnailQueueFull,
    ThumbnailScheduleFailed,
    Unsupported,
    WaylandPortalEventStream,
    WindowGone,
    Unknown,
}

pub enum PasteFailureReason {
    AccessibilityRequired,
    PermissionDenied,
    AutomationUnavailable,
    ForegroundTargetMissing,
    ForegroundWindowGone,
    ForegroundRestoreFailed,
    ForegroundUnavailable,
    WaylandUnsupported,
    AutoPasteUnavailable,
    AutoPasteFailed,
    Unknown,
}
```

两个枚举均提供 `ALL`、`as_str()`、`Display` 及安全的字符串收敛入口（`ErrorCode::from_code` / `from_known_code`、`PasteFailureReason::from_code`）。未知或不可信输入统一收敛为 `Unknown`，不回显路径、剪贴板正文或系统原始错误。

## UI 事件

```rust
pub enum UiEvent {
    SearchPage(SearchPage),
    ClipboardAdded(ClipRecord),
    ClipboardUpdated(ClipRecord),
    ClipboardDeleted { id: i64 },
    /// 已从删除快照恢复的历史条目
    ClipboardRestored(ClipRecord),
    /// 最近一次删除可撤销及其条目数量
    DeleteUndoAvailable { count: usize },
    /// 当前不存在可用的删除撤销
    DeleteUndoUnavailable,
    /// 最近一次删除撤销已完成及其恢复数量
    DeleteUndoCompleted { count: usize },
    ClipboardWriteCompleted { id: i64 },
    /// 要求界面明确确认清空全部历史
    ClearAllConfirmationRequired,
    /// 清空全部历史的确认状态已取消
    ClearAllConfirmationCancelled,
    PasteCompleted { id: i64 },
    PasteFailed { id: i64, reason: PasteFailureReason },
    CaptureStateChanged { paused: bool },
    /// 来源应用忽略状态已更新
    SourceAppIgnoreChanged {
        process_name: String,
        ignored: bool,
    },
    /// 已忽略来源应用的完整规范化列表已更新（确定性升序）
    IgnoredSourceAppsChanged {
        apps: Vec<String>,
    },
    Error { code: ErrorCode },
}
```

## 会话语义与边界约束

- **删除撤销（Delete Undo）**：单条（`Delete`）或批量（`DeleteMany`）删除后在内存中保留 10 秒单个撤销槽，可通过 `UndoDelete` 恢复；在窗口关闭后重开且未超时时仍可用。`ClearHistory`、已确认的 `ClearAll`、自动保留清理或应用退出会清空撤销槽并发送 `DeleteUndoUnavailable`。
- **清空全部确认（Clear All Confirmation）**：`ClearAll` 仅触发 `ClearAllConfirmationRequired`；未确认前调用 `ConfirmClearAll` 会返回 `Error { code: ErrorCode::ClearAllConfirmationRequired }`；`CancelClearAll`、关闭窗口或切换视图会取消确认状态并发送 `ClearAllConfirmationCancelled`。
- **来源应用忽略规则（Source App Ignore Rule）**：`SetSourceAppIgnored` 规范化进程名后持久化，仅阻止未来采集，不删除或隐藏已有或固定条目；空或非法标识返回 `Error { code: ErrorCode::SourceAppInvalid }`。应用服务与存储 actor 在启动时（`CaptureStorageOutput::Ready` 与同步壳初始化）及每次规则变更后（`UiEvent::IgnoredSourceAppsChanged`）向界面同步完整的确定性升序规范化列表。
- **快速选择器锁定（Quick Picker Lock）**：锁定为界面会话级状态（壳层 `ToggleQuickPickerLock` / `QuickPickerState::toggle_lock`），不写入磁盘设置、不跨重启保留；锁定期间阻止失焦自动隐藏，并阻止全局快捷键重置当前选择器。按 `Escape`、成功完成选择、切换视图或退出时解除锁定；写回或自动粘贴失败时保持选择器打开与锁定状态。
- **原生调用边界**：原生 GPUI 壳层直接通过 Rust 类型与 `ApplicationService` / `CaptureStorageActor` 交互，不经过 JSON 序列化 IPC。
- **隐私与本地化**：错误与自动粘贴失败事件仅传递稳定枚举码；设置降级、缩略图降级及界面回退提示均由可翻译资源（`StringKey`）按当前语言渲染，界面层不反解析错误文本或提示模板。
