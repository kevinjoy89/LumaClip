# Rust 核心接口契约

这份契约让原生 GUI 和 Tauri + TypeScript 共用同一套剪切板领域逻辑。领域层不依赖具体 GUI 框架、WebView 或平台窗口 API。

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
pub struct SearchQuery {
    pub text: String,
    pub offset: u32,
    pub limit: u32,
    pub include_pinned: bool,
}

pub struct SearchPage {
    pub items: Vec<ClipRecord>,
    pub total: u32,
    pub next_offset: Option<u32>,
}
```

搜索、排序、分页和敏感内容过滤由 Rust 完成。UI 只接收当前视口所需的数据。

## UI 命令

```rust
pub enum UiCommand {
    Search(SearchQuery),
    Select { id: i64, mode: PasteMode },
    TogglePinned { id: i64 },
    Delete { id: i64 },
    ClearHistory,
    PauseCapture { paused: bool },
    ClosePicker,
}

pub enum PasteMode {
    Default,
    PlainText,
}
```

## UI 事件

```rust
pub enum UiEvent {
    SearchPage(SearchPage),
    ClipboardAdded(ClipRecord),
    ClipboardUpdated(ClipRecord),
    ClipboardDeleted { id: i64 },
    PasteCompleted { id: i64 },
    PasteFailed { id: i64, reason: String },
    CaptureStateChanged { paused: bool },
    Error { code: String, message: String },
}
```

## 混合路线的 IPC 约束

- 命令和事件使用版本化序列化结构
- 搜索结果按页发送，不把完整历史推入 WebView
- 图片和大对象使用受控资源 URL 或临时文件引用
- 错误使用稳定的 `code`，UI 不解析 Rust 错误文本
- Tauri capabilities 只开放必要命令和资源范围
- 原生 GUI 直接调用同一 Rust service，不经过 JSON IPC
