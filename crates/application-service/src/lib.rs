#![forbid(unsafe_code)]

use clipboard_domain::{ClipRecord, PasteMode, SearchPage, SearchQuery, UiCommand, UiEvent};

/// 外部端口返回的稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortError {
    /// 面向调用方的稳定错误代码
    pub code: String,
    /// 用于展示或诊断的错误说明
    pub message: String,
}

impl PortError {
    /// 创建一个外部端口错误
    ///
    /// @param code 稳定错误代码
    /// @param message 错误说明
    /// @return 新的外部端口错误
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 平台能力的单项状态
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// 能力可用
    Available,
    /// 能力不可用并附带用户可读原因
    Unavailable { reason: String },
}

/// 当前平台对常驻壳所需能力的快照
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// 系统剪切板读写能力
    pub clipboard: CapabilityStatus,
    /// 全局快捷键能力
    pub global_hotkey: CapabilityStatus,
    /// 自动粘贴能力
    pub auto_paste: CapabilityStatus,
    /// 原前台窗口恢复能力
    pub foreground_window: CapabilityStatus,
}

impl PlatformCapabilities {
    /// 创建所有能力可用的快照
    ///
    /// @return 所有能力均可用的平台能力快照
    pub fn available() -> Self {
        Self {
            clipboard: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }
}

/// 提供剪切板历史读写能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait HistoryPort: Send {
    /// 执行一页历史搜索
    ///
    /// @param query 搜索条件和分页参数
    /// @return 搜索结果页
    /// @throws PortError 历史存储不可用时返回
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError>;

    /// 读取指定历史条目
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回条目，否则返回 `None`
    /// @throws PortError 历史存储不可用时返回
    fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError>;

    /// 切换指定条目的固定状态
    ///
    /// @param id 条目标识
    /// @return 更新后的条目
    /// @throws PortError 条目不存在或历史存储不可用时返回
    fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError>;

    /// 删除指定历史条目
    ///
    /// @param id 条目标识
    /// @return 条目存在并删除时返回 `true`
    /// @throws PortError 历史存储不可用时返回
    fn delete(&mut self, id: i64) -> Result<bool, PortError>;

    /// 清理普通历史并返回已删除的标识
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    fn clear_history(&mut self) -> Result<Vec<i64>, PortError>;
}

/// 提供系统剪切板写回能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait ClipboardPort: Send {
    /// 将条目的内容表示写回系统剪切板
    ///
    /// @param record 要写回的条目
    /// @param mode 写回模式
    /// @throws PortError 系统剪切板不可用时返回
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError>;
}

/// 提供自动粘贴能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait AutoPastePort: Send {
    /// 向被保存的原前台窗口发送粘贴动作
    ///
    /// @throws PortError 自动粘贴权限或目标窗口不可用时返回
    fn paste(&mut self) -> Result<(), PortError>;
}

/// 提供原前台窗口恢复能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait ForegroundWindowPort: Send {
    /// 尝试恢复唤起选择器之前的前台窗口
    ///
    /// @throws PortError 窗口恢复失败时返回
    fn restore_previous(&mut self) -> Result<(), PortError>;
}

/// 提供平台能力状态的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait CapabilitiesPort: Send {
    /// 读取当前平台能力快照
    ///
    /// @return 当前平台能力快照
    fn snapshot(&self) -> PlatformCapabilities;
}

/// 平台能力端口的语义别名
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub use CapabilitiesPort as PlatformCapabilitiesPort;

/// 接收 UI 命令并产生领域 UI 事件的应用服务
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub struct ApplicationService {
    history: Box<dyn HistoryPort>,
    clipboard: Box<dyn ClipboardPort>,
    foreground: Box<dyn ForegroundWindowPort>,
    auto_paste: Box<dyn AutoPastePort>,
    capabilities: Box<dyn CapabilitiesPort>,
    capture_paused: bool,
    auto_paste_enabled: bool,
}

impl ApplicationService {
    /// 组装应用服务及其外部端口
    ///
    /// @param history 历史存储端口
    /// @param clipboard 系统剪切板端口
    /// @param foreground 原前台窗口端口
    /// @param auto_paste 自动粘贴端口
    /// @param capabilities 平台能力端口
    /// @return 可处理 UI 命令的应用服务
    pub fn new<H, C, F, A, K>(
        history: H,
        clipboard: C,
        foreground: F,
        auto_paste: A,
        capabilities: K,
    ) -> Self
    where
        H: HistoryPort + 'static,
        C: ClipboardPort + 'static,
        F: ForegroundWindowPort + 'static,
        A: AutoPastePort + 'static,
        K: CapabilitiesPort + 'static,
    {
        Self {
            history: Box::new(history),
            clipboard: Box::new(clipboard),
            foreground: Box::new(foreground),
            auto_paste: Box::new(auto_paste),
            capabilities: Box::new(capabilities),
            capture_paused: false,
            auto_paste_enabled: true,
        }
    }

    /// 读取应用启动时的平台能力快照
    ///
    /// @return 当前平台能力快照
    pub fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities.snapshot()
    }

    /// 设置是否在写回剪切板后尝试自动粘贴
    ///
    /// @param enabled `true` 表示启用自动粘贴
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) {
        self.auto_paste_enabled = enabled;
    }

    /// 将一个 UI 命令映射为稳定的 UI 事件序列
    ///
    /// @param command 来自 UI 的命令
    /// @return 按发生顺序排列的 UI 事件
    pub fn handle(&mut self, command: UiCommand) -> Vec<UiEvent> {
        match command {
            UiCommand::Search(query) => self.search(&query),
            UiCommand::Select { id, mode } => self.select(id, mode),
            UiCommand::TogglePinned { id } => self.toggle_pinned(id),
            UiCommand::Delete { id } => self.delete(id),
            UiCommand::ClearHistory => self.clear_history(),
            UiCommand::PauseCapture { paused } => {
                self.capture_paused = paused;
                vec![UiEvent::CaptureStateChanged { paused }]
            }
            UiCommand::ClosePicker => self.close_picker(),
        }
    }

    /// 使用 dispatch 名称处理一个 UI 命令
    ///
    /// @param command 来自 UI 的命令
    /// @return 按发生顺序排列的 UI 事件
    pub fn dispatch(&mut self, command: UiCommand) -> Vec<UiEvent> {
        self.handle(command)
    }

    /// 读取当前是否处于暂停采集状态
    ///
    /// @return `true` 表示暂停采集
    pub fn capture_paused(&self) -> bool {
        self.capture_paused
    }

    /// 处理搜索命令并将存储结果转为 UI 事件
    ///
    /// @param query 搜索条件
    /// @return 搜索结果或稳定错误事件
    fn search(&mut self, query: &SearchQuery) -> Vec<UiEvent> {
        match self.history.search(query) {
            Ok(page) => vec![UiEvent::SearchPage(page)],
            Err(error) => vec![Self::error_event(error)],
        }
    }

    /// 处理选择命令并保持剪切板写回与自动粘贴的失败边界
    ///
    /// @param id 被选择的条目标识
    /// @param mode 剪切板写回模式
    /// @return 粘贴结果或稳定错误事件
    fn select(&mut self, id: i64, mode: PasteMode) -> Vec<UiEvent> {
        let record = match self.history.get(id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return vec![UiEvent::Error {
                    code: "clip_not_found".into(),
                    message: format!("未找到剪切板条目 {id}"),
                }]
            }
            Err(error) => return vec![Self::error_event(error)],
        };

        if let Err(error) = self.clipboard.write(&record, mode) {
            return vec![Self::error_event(error)];
        }

        if !self.auto_paste_enabled {
            return Vec::new();
        }

        if let CapabilityStatus::Unavailable { reason } = self.capabilities().auto_paste {
            return vec![UiEvent::PasteFailed { id, reason }];
        }

        match self.auto_paste.paste() {
            Ok(()) => vec![UiEvent::PasteCompleted { id }],
            Err(error) => vec![UiEvent::PasteFailed {
                id,
                reason: error.message,
            }],
        }
    }

    /// 处理固定状态切换命令
    ///
    /// @param id 条目标识
    /// @return 条目更新事件或稳定错误事件
    fn toggle_pinned(&mut self, id: i64) -> Vec<UiEvent> {
        match self.history.toggle_pinned(id) {
            Ok(record) => vec![UiEvent::ClipboardUpdated(record)],
            Err(error) => vec![Self::error_event(error)],
        }
    }

    /// 处理单条历史删除命令
    ///
    /// @param id 条目标识
    /// @return 删除事件或稳定错误事件
    fn delete(&mut self, id: i64) -> Vec<UiEvent> {
        match self.history.delete(id) {
            Ok(true) => vec![UiEvent::ClipboardDeleted { id }],
            Ok(false) => vec![UiEvent::Error {
                code: "clip_not_found".into(),
                message: format!("未找到剪切板条目 {id}"),
            }],
            Err(error) => vec![Self::error_event(error)],
        }
    }

    /// 处理历史清理命令
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn clear_history(&mut self) -> Vec<UiEvent> {
        match self.history.clear_history() {
            Ok(ids) => ids
                .into_iter()
                .map(|id| UiEvent::ClipboardDeleted { id })
                .collect(),
            Err(error) => vec![Self::error_event(error)],
        }
    }

    /// 处理选择器关闭并尝试恢复原前台窗口
    ///
    /// @return 恢复失败时返回错误事件
    fn close_picker(&mut self) -> Vec<UiEvent> {
        match self.foreground.restore_previous() {
            Ok(()) => Vec::new(),
            Err(error) => vec![UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: error.message,
            }],
        }
    }

    /// 将端口错误转换为稳定 UI 错误事件
    ///
    /// @param error 外部端口错误
    /// @return 稳定错误事件
    fn error_event(error: PortError) -> UiEvent {
        UiEvent::Error {
            code: error.code,
            message: error.message,
        }
    }
}

/// 用于应用服务边界测试的 fake 外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub mod fakes {
    use super::*;

    /// 可控制响应的历史端口 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    #[derive(Default)]
    pub struct FakeHistory {
        records: Vec<ClipRecord>,
        page: Option<SearchPage>,
        search_error: Option<PortError>,
    }

    impl FakeHistory {
        /// 创建包含一条记录的历史 fake
        ///
        /// @param record 初始历史记录
        /// @return 历史端口 fake
        pub fn with_record(record: ClipRecord) -> Self {
            Self {
                records: vec![record],
                ..Self::default()
            }
        }

        /// 创建返回固定搜索页的历史 fake
        ///
        /// @param page 搜索页
        /// @return 历史端口 fake
        pub fn with_page(page: SearchPage) -> Self {
            Self {
                page: Some(page),
                ..Self::default()
            }
        }

        /// 配置搜索失败响应
        ///
        /// @param error 搜索错误
        /// @return 更新后的历史端口 fake
        pub fn failing_search(mut self, error: PortError) -> Self {
            self.search_error = Some(error);
            self
        }
    }

    impl HistoryPort for FakeHistory {
        fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
            if let Some(error) = &self.search_error {
                return Err(error.clone());
            }
            if let Some(page) = &self.page {
                return Ok(page.clone());
            }
            let start = query.offset as usize;
            let end = (start + query.limit as usize).min(self.records.len());
            let items = self.records.get(start..end).unwrap_or_default().to_vec();
            let next_offset = (end < self.records.len()).then_some(end as u32);
            Ok(SearchPage {
                total: self.records.len() as u32,
                items,
                next_offset,
            })
        }

        fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
            Ok(self.records.iter().find(|record| record.id == id).cloned())
        }

        fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
            let record = self
                .records
                .iter_mut()
                .find(|record| record.id == id)
                .ok_or_else(|| {
                    PortError::new("clip_not_found", format!("未找到剪切板条目 {id}"))
                })?;
            record.pinned = !record.pinned;
            Ok(record.clone())
        }

        fn delete(&mut self, id: i64) -> Result<bool, PortError> {
            let before = self.records.len();
            self.records.retain(|record| record.id != id);
            Ok(before != self.records.len())
        }

        fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
            let ids = self.records.iter().map(|record| record.id).collect();
            self.records.clear();
            Ok(ids)
        }
    }

    /// 可控制写回响应的系统剪切板 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeClipboard {
        /// 下一次写回的响应
        pub next_result: Result<(), PortError>,
        /// 已写回的条目标识和模式
        pub writes: Vec<(i64, PasteMode)>,
    }

    impl Default for FakeClipboard {
        fn default() -> Self {
            Self {
                next_result: Ok(()),
                writes: Vec::new(),
            }
        }
    }

    impl ClipboardPort for FakeClipboard {
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            let result = self.next_result.clone();
            if result.is_ok() {
                self.writes.push((record.id, mode));
            }
            result
        }
    }

    /// 可控制窗口恢复响应的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeForeground {
        /// 下一次恢复的响应
        pub next_result: Result<(), PortError>,
        /// 恢复调用次数
        pub restore_calls: usize,
    }

    impl Default for FakeForeground {
        fn default() -> Self {
            Self {
                next_result: Ok(()),
                restore_calls: 0,
            }
        }
    }

    impl ForegroundWindowPort for FakeForeground {
        fn restore_previous(&mut self) -> Result<(), PortError> {
            self.restore_calls += 1;
            self.next_result.clone()
        }
    }

    /// 可控制自动粘贴响应的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeAutoPaste {
        /// 下一次粘贴的响应
        pub next_result: Result<(), PortError>,
        /// 粘贴调用次数
        pub paste_calls: usize,
    }

    impl Default for FakeAutoPaste {
        fn default() -> Self {
            Self {
                next_result: Ok(()),
                paste_calls: 0,
            }
        }
    }

    impl FakeAutoPaste {
        /// 创建一个失败的自动粘贴 fake
        ///
        /// @param code 稳定错误代码
        /// @param message 错误说明
        /// @return 自动粘贴端口 fake
        pub fn failing(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                next_result: Err(PortError::new(code, message)),
                ..Self::default()
            }
        }
    }

    impl AutoPastePort for FakeAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            self.paste_calls += 1;
            self.next_result.clone()
        }
    }

    /// 可控制平台能力快照的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeCapabilities {
        /// 平台能力快照
        pub state: PlatformCapabilities,
    }

    impl FakeCapabilities {
        /// 创建所有能力可用的 fake
        ///
        /// @return 平台能力端口 fake
        pub fn available() -> Self {
            Self {
                state: PlatformCapabilities::available(),
            }
        }

        /// 创建带有单项降级状态的 fake
        ///
        /// @param capability 要标记为不可用的能力名称
        /// @param reason 能力不可用原因
        /// @return 平台能力端口 fake
        pub fn degraded(capability: &str, reason: &str) -> Self {
            let mut state = PlatformCapabilities::available();
            let value = CapabilityStatus::Unavailable {
                reason: reason.into(),
            };
            match capability {
                "clipboard" => state.clipboard = value,
                "global_hotkey" => state.global_hotkey = value,
                "auto_paste" => state.auto_paste = value,
                "foreground_window" => state.foreground_window = value,
                _ => {}
            }
            Self { state }
        }
    }

    impl CapabilitiesPort for FakeCapabilities {
        fn snapshot(&self) -> PlatformCapabilities {
            self.state.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory,
    };
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 记录剪切板写回的测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    struct RecordingClipboard {
        writes: Arc<Mutex<Vec<(i64, PasteMode)>>>,
    }

    impl ClipboardPort for RecordingClipboard {
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            self.writes
                .lock()
                .expect("测试锁不应失败")
                .push((record.id, mode));
            Ok(())
        }
    }

    #[test]
    fn search_command_is_mapped_to_search_page_event() {
        let record = test_record(7);
        let history = FakeHistory::with_page(SearchPage {
            items: vec![record.clone()],
            total: 1,
            next_offset: None,
        });
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Search(SearchQuery {
            text: "hel".into(),
            offset: 0,
            limit: 10,
            include_pinned: true,
        }));

        assert_eq!(
            events,
            vec![UiEvent::SearchPage(SearchPage {
                items: vec![record],
                total: 1,
                next_offset: None,
            })]
        );
    }

    #[test]
    fn selection_keeps_clipboard_when_auto_paste_fails() {
        let record = test_record(8);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            FakeForeground::default(),
            FakeAutoPaste::failing("accessibility_denied", "自动粘贴权限不可用"),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            events,
            vec![UiEvent::PasteFailed {
                id: record.id,
                reason: "自动粘贴权限不可用".into(),
            }]
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
    }

    #[test]
    fn service_exposes_platform_capabilities_without_touching_ui_ports() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded("global_hotkey", "快捷键已被其他应用占用"),
        );

        assert_eq!(
            service.capabilities().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: "快捷键已被其他应用占用".into(),
            }
        );
    }

    #[test]
    fn history_failure_is_returned_as_stable_error_event() {
        let mut service = ApplicationService::new(
            FakeHistory::default()
                .failing_search(PortError::new("history_unavailable", "历史存储暂时不可用")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::Search(SearchQuery {
                text: "x".into(),
                offset: 0,
                limit: 10,
                include_pinned: false,
            })),
            vec![UiEvent::Error {
                code: "history_unavailable".into(),
                message: "历史存储暂时不可用".into(),
            }]
        );
    }

    #[test]
    fn unavailable_auto_paste_capability_keeps_writeback_boundary() {
        let record = test_record(10);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded("auto_paste", "自动粘贴权限不可用"),
        );

        assert_eq!(
            service.handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            }),
            vec![UiEvent::PasteFailed {
                id: record.id,
                reason: "自动粘贴权限不可用".into(),
            }]
        );
    }

    #[test]
    fn clipboard_write_failure_becomes_stable_error_without_auto_paste() {
        let record = test_record(9);
        let clipboard = FakeClipboard {
            next_result: Err(PortError::new("clipboard_unavailable", "系统剪切板不可用")),
            ..FakeClipboard::default()
        };
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            clipboard,
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::PlainText,
        });

        assert_eq!(
            events,
            vec![UiEvent::Error {
                code: "clipboard_unavailable".into(),
                message: "系统剪切板不可用".into(),
            }]
        );
    }

    #[test]
    fn close_picker_reports_restore_failure_without_blocking_close() {
        let foreground = FakeForeground {
            next_result: Err(PortError::new("window_gone", "原前台窗口已关闭")),
            ..FakeForeground::default()
        };
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            foreground,
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::ClosePicker),
            vec![UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: "原前台窗口已关闭".into(),
            }]
        );
    }

    #[test]
    fn pause_capture_emits_state_event() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::PauseCapture { paused: true }),
            vec![UiEvent::CaptureStateChanged { paused: true }]
        );
        assert!(service.capture_paused());
    }

    /// 创建测试用的普通文本条目
    ///
    /// @param id 条目标识
    /// @return 普通文本条目
    fn test_record(id: i64) -> ClipRecord {
        ClipRecord {
            id,
            kind: clipboard_domain::ClipKind::Text,
            preview: format!("item-{id}"),
            plain_text: Some(format!("item-{id}")),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: clipboard_domain::SensitiveState::Normal,
        }
    }
}
