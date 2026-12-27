use super::{
    ApplicationService, CapabilityStatus, CapabilityUnavailableReason, ClipboardObservation,
    ClipboardObservationPoll, ClipboardObservationPollError, ClipboardObservationPort,
    ClipboardPort, ClipboardRepresentations, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// macOS 剪切板观察到的一次文本快照
///
/// `change_count` 对应 `NSPasteboard.changeCount`，平台适配层负责提供单调变化令牌
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardSnapshot {
    /// macOS 剪切板所有权变化计数
    pub change_count: u64,
    /// 产生此次变化的来源应用，权限不足时为 `None`
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl MacClipboardSnapshot {
    /// 创建一次 macOS 纯文本剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 macOS 采集循环的快照
    pub fn text(
        change_count: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            change_count,
            source_app,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 macOS 剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(
        change_count: u64,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            change_count,
            source_app,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 macOS 快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 macOS 采集循环的快照
    pub fn with_representations(
        change_count: u64,
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            change_count,
            source_app,
            representations,
            sensitive,
            observed_at_ms,
        }
    }

    /// 按需借用快照表示集合中的纯文本正文
    ///
    /// @return 存在纯文本表示时返回正文，否则返回 `None`
    pub fn plain_text(&self) -> Option<&str> {
        self.representations.plain_text()
    }
}

/// macOS 剪切板单次非阻塞轮询结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacClipboardPoll {
    /// 没有待消费的变化
    Idle,
    /// 产生了稳定且可投递的快照
    Observed(MacClipboardSnapshot),
    /// 已消费一个只包含不受支持类型的变化
    Unsupported {
        /// 被消费的变化计数
        change_count: u64,
    },
    /// 平台在轮询过程中失败
    Failed {
        /// 平台稳定错误
        error: PortError,
        /// 失败前是否已经观察到剪切板变化
        change_observed: bool,
        /// 失败前已确认消费的平台变化计数
        change_count: Option<u64>,
    },
}

/// macOS 剪切板及权限状态的最小抽象
///
/// 真实 AppKit 实现可在 `cfg(target_os = "macos")` 集成层中注入，本 crate 不链接 Objective-C 依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait MacClipboardApi: Send {
    /// 读取下一次剪切板变化
    ///
    /// 平台实现通常轮询 `NSPasteboard.changeCount`，并在计数变化后读取文本和可选来源应用
    ///
    /// @return 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>;

    /// 尝试读取尚未消费的剪切板变化，不等待新的系统变化
    ///
    /// 常驻采集线程通过该入口在两次轮询之间检查退出信号，避免退出时被无限等待阻塞
    ///
    /// @return 有变化时返回快照，没有待处理变化时返回 `None`
    /// @throws PortError 平台 API 读取失败时返回
    fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
        self.next_change().map(Some)
    }

    /// 轮询一次变化并保留无支持类型与失败前变化观察状态
    ///
    /// 默认实现兼容只实现阻塞读取的端口；原生轮询实现会覆盖该入口
    ///
    /// @return 空闲、快照、已丢弃的不支持类型或带观察状态的失败
    /// @throws PortError 无法把平台失败包装为轮询结果时返回
    fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
        match self.poll_change() {
            Ok(Some(snapshot)) => Ok(MacClipboardPoll::Observed(snapshot)),
            Ok(None) => Ok(MacClipboardPoll::Idle),
            Err(error) => Ok(MacClipboardPoll::Failed {
                error,
                change_observed: false,
                change_count: None,
            }),
        }
    }

    /// 写入纯文本到系统剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;

    /// 写入纯文本并返回写回完成后的平台变化计数
    ///
    /// 默认实现兼容只提供写回与计数查询分离入口的平台适配器；真实主线程桥接
    /// 会在同一次写回回复中携带精确计数，避免写回后再次查询时被外部写入干扰
    ///
    /// @param text 要写入的纯文本
    /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text_with_revision(&mut self, text: &str) -> Result<Option<u64>, PortError> {
        self.write_text(text)?;
        Ok(self.current_change_count())
    }

    /// 写入剪切板中的全部可用表示
    ///
    /// 默认实现回退到纯文本，原生集成可覆盖以保留 HTML、图片和文件表示
    ///
    /// @param representations 要写回的表示集合
    /// @param _mode 写回模式
    /// @throws PortError 平台 API 写入失败时返回
    fn write_representations(
        &mut self,
        representations: &ClipboardRepresentations,
        _mode: PasteMode,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        self.write_text(&text)
    }

    /// 写入全部可用表示并返回写回完成后的平台变化计数
    ///
    /// 默认实现兼容写回与计数查询分离的平台适配器；主线程桥接会在同一回复中
    /// 携带精确计数，避免额外查询跨越外部写入
    ///
    /// @param representations 要写回的表示集合
    /// @param mode 写回模式
    /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
    /// @throws PortError 平台 API 写入失败时返回
    fn write_representations_with_revision(
        &mut self,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<Option<u64>, PortError> {
        self.write_representations(representations, mode)?;
        Ok(self.current_change_count())
    }

    /// 读取剪切板及 macOS 权限能力状态
    ///
    /// 默认值适合不需要额外权限的 fake 和基础文本读写实现
    ///
    /// @return macOS 剪切板能力状态
    fn capabilities(&self) -> MacClipboardCapabilities {
        MacClipboardCapabilities::available()
    }

    /// 返回当前 macOS 粘贴板变化计数
    ///
    /// 仅真实平台实现能提供时返回该令牌，fake 端口默认返回 `None`
    ///
    /// @return 当前平台变化计数
    fn current_change_count(&mut self) -> Option<u64> {
        None
    }
}

/// macOS 剪切板相关能力状态
///
/// 剪切板读写不依赖额外权限；Accessibility 决定是否允许模拟键盘输入；osascript 与
/// System Events Automation 决定自动粘贴和前台窗口操作；来源应用优先通过不依赖这些
/// 权限的 NSWorkspace 读取
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardCapabilities {
    /// 系统剪切板读写能力
    pub clipboard: CapabilityStatus,
    /// Accessibility 辅助功能权限状态
    pub accessibility: CapabilityStatus,
    /// 自动粘贴能力状态
    pub auto_paste: CapabilityStatus,
    /// 来源应用信息读取能力状态
    pub source_app: CapabilityStatus,
    /// 原前台窗口捕获与恢复能力状态
    pub foreground_window: CapabilityStatus,
}

impl MacClipboardCapabilities {
    /// 创建后台能力探测尚未完成时的保守快照
    ///
    /// 所有可能触发系统权限或自动化授权的能力均标记为不可用，避免界面线程等待探测结果
    ///
    /// @return 后台探测完成前可安全返回的能力快照
    pub fn pending_probe() -> Self {
        Self {
            clipboard: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosClipboardProbing,
            },
            accessibility: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityProbing,
            },
            auto_paste: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteProbing,
            },
            source_app: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosSourceAppProbing,
            },
            foreground_window: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosForegroundWindowProbing,
            },
        }
    }

    /// 创建所有 macOS 剪切板相关能力均可用的状态
    ///
    /// @return 所有能力均可用的状态
    pub fn available() -> Self {
        Self {
            clipboard: CapabilityStatus::Available,
            accessibility: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }

    /// 将 macOS 剪切板权限映射为应用服务能力
    ///
    /// @param global_hotkey 全局快捷键状态
    /// @return 应用服务平台能力快照
    pub fn platform_capabilities_with_hotkey(
        &self,
        global_hotkey: CapabilityStatus,
    ) -> super::PlatformCapabilities {
        super::PlatformCapabilities {
            clipboard: self.clipboard,
            global_hotkey,
            auto_paste: self.auto_paste,
            foreground_window: self.foreground_window,
        }
    }
}

/// macOS 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，AppKit 句柄由 `MacClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextClipboardAdapter<A> {
    api: A,
    last_write_revision: Option<u64>,
}

impl<A> MacTextClipboardAdapter<A> {
    /// 使用平台 API 创建文本剪切板适配器
    ///
    /// @param api macOS 平台 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self {
            api,
            last_write_revision: None,
        }
    }

    /// 返回底层平台 API 的可变引用
    ///
    /// @return 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次平台剪切板变化
    ///
    /// @return 平台剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>
    where
        A: MacClipboardApi,
    {
        self.api.next_change()
    }

    /// 非阻塞地尝试读取下一次平台剪切板变化
    ///
    /// @return 有变化时返回快照，没有待处理变化时返回 `None`
    /// @throws PortError 平台 API 读取失败时返回
    pub fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError>
    where
        A: MacClipboardApi,
    {
        self.api.poll_change()
    }

    /// 非阻塞地轮询一次平台变化并保留丢弃与失败上下文
    ///
    /// @return 平台轮询结果
    /// @throws PortError 平台调用本身无法返回结构化结果时返回
    pub fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError>
    where
        A: MacClipboardApi,
    {
        self.api.poll_change_outcome()
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities
    where
        A: MacClipboardApi,
    {
        self.api.capabilities()
    }
}

impl<A> ClipboardPort for MacTextClipboardAdapter<A>
where
    A: MacClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        self.last_write_revision = None;
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 macOS 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => {
                self.last_write_revision = self.api.write_text_with_revision(text)?;
                Ok(())
            }
        }
    }

    fn write_representations(
        &mut self,
        record: &ClipRecord,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        self.last_write_revision = None;
        if representations.is_empty() {
            return self.write(record, mode);
        }
        self.last_write_revision = self
            .api
            .write_representations_with_revision(representations, mode)?;
        Ok(())
    }

    fn last_write_revision(&self) -> Option<u64> {
        self.last_write_revision
    }
}

/// macOS 文本采集循环
///
/// 每个 `NSPasteboard.changeCount` 最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextCapture<A> {
    adapter: MacTextClipboardAdapter<A>,
    last_change_count: Option<u64>,
    last_consumed_revision: Option<u64>,
}

impl<A> MacTextCapture<A>
where
    A: MacClipboardApi,
{
    /// 创建 macOS 文本采集循环
    ///
    /// @param api macOS 平台 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: MacTextClipboardAdapter::new(api),
            last_change_count: None,
            last_consumed_revision: None,
        }
    }

    /// 轮询一次平台变化并区分空闲、丢弃与可投递观察
    ///
    /// @return 平台观察轮询结果
    /// @throws ClipboardObservationPollError 平台读取失败时返回，并保留失败前是否已看到变化
    pub fn poll_observation_outcome(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        self.last_consumed_revision = None;
        let polled =
            self.adapter
                .poll_change_outcome()
                .map_err(|error| ClipboardObservationPollError {
                    error,
                    change_observed: false,
                })?;
        let polled = match polled {
            MacClipboardPoll::Idle => return Ok(ClipboardObservationPoll::Idle),
            MacClipboardPoll::Unsupported { change_count } => {
                self.last_change_count = Some(change_count);
                self.last_consumed_revision = Some(change_count);
                return Ok(ClipboardObservationPoll::Discarded);
            }
            MacClipboardPoll::Failed {
                error,
                change_observed,
                change_count,
            } => {
                self.last_consumed_revision = change_count;
                return Err(ClipboardObservationPollError {
                    error,
                    change_observed,
                });
            }
            MacClipboardPoll::Observed(snapshot) => snapshot,
        };
        if self.last_change_count == Some(polled.change_count) {
            return Ok(ClipboardObservationPoll::Idle);
        }
        self.last_change_count = Some(polled.change_count);
        self.last_consumed_revision = Some(polled.change_count);
        let representations = polled.representations;
        if representations.is_empty() {
            return Ok(ClipboardObservationPoll::Discarded);
        }
        Ok(ClipboardObservationPoll::Observed(
            ClipboardObservation::with_representations_and_sensitive_state(
                representations,
                polled.source_app,
                polled.observed_at_ms,
                polled.sensitive,
            ),
        ))
    }

    /// 读取一次尚未消费的剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        match self.poll_observation_outcome() {
            Ok(ClipboardObservationPoll::Observed(observation)) => Ok(Some(observation)),
            Ok(ClipboardObservationPoll::Idle | ClipboardObservationPoll::Discarded) => Ok(None),
            Err(error) => Err(error.error),
        }
    }

    /// 轮询一次剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        Ok(self
            .next_observation()?
            .map(|observation| service.capture(observation))
            .unwrap_or_default())
    }

    /// 返回已消费的最后 `changeCount`
    ///
    /// @return 最后变化计数，没有消费时为 `None`
    pub fn last_change_count(&self) -> Option<u64> {
        self.last_change_count
    }

    /// 返回最近一次平台轮询实际消费的变化计数
    ///
    /// @return 消费了平台变化时返回对应计数，空闲或未确认变化时返回 `None`
    pub fn last_consumed_revision(&self) -> Option<u64> {
        self.last_consumed_revision
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities {
        self.adapter.capabilities()
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> MacTextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for MacTextCapture<A>
where
    A: MacClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }

    fn poll_observation(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        self.poll_observation_outcome()
    }

    fn last_consumed_revision(&self) -> Option<u64> {
        MacTextCapture::last_consumed_revision(self)
    }
}

#[cfg(test)]
mod polling_tests {
    use super::*;

    /// 只实现非阻塞轮询的测试端点
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Default)]
    struct PollingClipboard {
        polls: usize,
        next: Option<MacClipboardSnapshot>,
    }

    impl MacClipboardApi for PollingClipboard {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError> {
            let _ = self.polls;
            Err(PortError::new(
                "blocking_path_forbidden",
                "常驻采集不应进入阻塞读取",
            ))
        }

        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            self.polls += 1;
            Ok(self.next.take())
        }

        fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
            Ok(())
        }
    }

    /// 常驻采集入口在无变化时应立即返回，使宿主线程能及时检查退出信号
    #[test]
    fn capture_poll_returns_without_entering_blocking_change_wait() {
        let mut capture = MacTextCapture::new(PollingClipboard::default());

        assert!(capture.next_observation().unwrap().is_none());
        assert!(capture.next_observation().unwrap().is_none());
        assert_eq!(capture.adapter.api_mut().polls, 2);
    }

    /// 非阻塞轮询到变化后仍应交给采集循环消费
    #[test]
    fn capture_poll_returns_new_change_once() {
        let snapshot = MacClipboardSnapshot::text(7, "LumaClip", None, 42);
        let mut capture = MacTextCapture::new(PollingClipboard {
            polls: 0,
            next: Some(snapshot),
        });

        let observation = capture.next_observation().unwrap().unwrap();
        assert_eq!(observation.plain_text(), "LumaClip");
        assert_eq!(capture.last_change_count(), Some(7));
    }

    /// 主线程快照按需提取纯文本且克隆时共享表示内容
    #[test]
    fn snapshot_clone_reuses_shared_representation_storage() {
        let text = "snapshot-shared-text-".repeat(64);
        let snapshot = MacClipboardSnapshot::with_representations(
            9,
            ClipboardRepresentations::from_plain_text(text.clone()),
            None,
            90,
            SensitiveState::Normal,
        );

        assert_eq!(snapshot.plain_text(), Some(text.as_str()));
        let cloned = snapshot.clone();
        assert!(
            snapshot
                .representations
                .shares_storage_with(&cloned.representations),
            "主线程多等待方克隆快照时不得复制整份表示正文"
        );
    }
}

/// macOS 平台真实适配器的编译边界
///
/// 原生 AppKit 实现由上层集成注入，非 macOS 构建不会引用平台句柄或平台依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(target_os = "macos")]
pub mod native {
    use super::{MacClipboardApi, MacClipboardPoll, MacClipboardSnapshot};
    use crate::native_command::{
        capture, command_available, has_sensitive_pasteboard_marker, macos_legacy_file_name,
        macos_legacy_file_uri, macos_legacy_file_uri_len, mime_type_for_name, now_ms,
        pasteboard_history_allowed, write,
    };
    use crate::{
        AutoPastePort, CapabilityStatus, CapabilityUnavailableReason, ClipboardRepresentation,
        ClipboardRepresentations, ForegroundRestoreDriver, ForegroundRestoreProgress,
        ForegroundWindowPort, GlobalHotkeyPort, PortError,
    };
    use clipboard_domain::{SensitiveState, SourceApp};
    use lumaclip_macos_accessibility::{AxCaptureOutcome, AxError, AxWindowToken};
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSApplicationActivationOptions, NSPasteboard, NSPasteboardItem, NSPasteboardWriting,
        NSRunningApplication, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSData, NSString, NSUTF8StringEncoding};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::OnceLock;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, ThreadId};
    use std::time::{Duration, Instant};

    /// 原生 AppKit 操作未在进程主线程执行时的稳定错误码
    pub const MAIN_THREAD_REQUIRED_ERROR_CODE: &str = "main_thread_required";
    /// 主线程剪切板请求队列关闭时返回的稳定错误码
    pub const MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE: &str = "main_thread_clipboard_closed";
    /// 主线程剪切板请求队列已满时返回的稳定错误码
    pub const MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE: &str = "main_thread_clipboard_busy";
    /// 原生后端异常失败时返回的稳定错误码
    pub const MAIN_THREAD_CLIPBOARD_FAILED_ERROR_CODE: &str = "main_thread_clipboard_failed";
    /// 在所有者线程同步等待自身主线程服务时返回的稳定错误码
    pub const MAIN_THREAD_CLIPBOARD_REENTRANT_ERROR_CODE: &str = "main_thread_clipboard_reentrant";

    /// 主线程单次读取原生粘贴板时允许物化到 owned Rust 内存的最大字节数
    const MAX_NATIVE_SNAPSHOT_BYTES: usize = crate::MAX_CLIPBOARD_OBJECT_BYTES;
    /// 粘贴板历史开关标记值允许读取的最大字节数
    const MAX_HISTORY_MARKER_BYTES: usize = 64;
    /// 粘贴板类型名元数据允许读取的最大总字节数
    const MAX_PASTEBOARD_METADATA_BYTES: usize = 256 * 1024;
    /// 单次快照允许读取的类型条目数量上限
    const MAX_PASTEBOARD_TYPE_ENTRIES: usize = 4096;
    /// 单次快照允许读取的粘贴板 item 数量上限
    const MAX_PASTEBOARD_ITEMS: usize = 1024;
    /// 单个合并 PollChange 允许等待的后台客户端数量上限
    const MAX_MERGED_POLL_WAITERS: usize = 32;
    /// 主线程剪切板脱敏指标的最小输出间隔
    const MAIN_THREAD_METRICS_LOG_INTERVAL: Duration = Duration::from_secs(60);

    /// 当前进程首次访问 AppKit 粘贴板的结果
    static NATIVE_PASTEBOARD_AVAILABLE: OnceLock<bool> = OnceLock::new();
    /// 运行期发现 AppKit 粘贴板失效后置为 `true`，避免重复触发 panic
    static NATIVE_PASTEBOARD_LOST: AtomicBool = AtomicBool::new(false);
    /// 最近一次在主线程确认到的 NSWorkspace 来源应用能力
    static NATIVE_SOURCE_APP_AVAILABLE: AtomicBool = AtomicBool::new(false);

    /// 判断当前线程是否为进程主线程
    ///
    /// @return 当前线程为进程主线程时返回 `true`
    fn is_process_main_thread() -> bool {
        lumaclip_macos_accessibility::is_process_main_thread()
    }

    /// 构造主线程边界的稳定失败
    ///
    /// @param operation 需要在主线程执行的操作名称
    /// @return 带稳定错误码的主线程错误
    fn main_thread_required_error(operation: &str) -> PortError {
        PortError::new(
            MAIN_THREAD_REQUIRED_ERROR_CODE,
            format!("{operation} 必须在 macOS 主线程执行"),
        )
    }

    /// 在进入原生 AppKit 调用前校验进程主线程
    ///
    /// @param operation 需要在主线程执行的操作名称
    /// @return 已在主线程时返回 `Ok(())`
    /// @throws PortError 当前线程不是进程主线程时返回
    fn ensure_process_main_thread(operation: &str) -> Result<(), PortError> {
        if is_process_main_thread() {
            Ok(())
        } else {
            Err(main_thread_required_error(operation))
        }
    }

    /// 探测当前桌面会话是否可以访问 AppKit 粘贴板
    ///
    /// 结果在进程内缓存，避免无桌面会话反复调用 `NSPasteboard.generalPasteboard` 时
    /// 每次都由 `catch_unwind` 捕获 panic
    ///
    /// @return AppKit 粘贴板可用时返回 `true`
    pub fn probe_native_pasteboard() -> bool {
        if !is_process_main_thread() {
            return false;
        }
        let probed = *NATIVE_PASTEBOARD_AVAILABLE.get_or_init(|| {
            std::panic::catch_unwind(|| {
                let _ = NSPasteboard::generalPasteboard();
            })
            .is_ok()
        });
        probed && !NATIVE_PASTEBOARD_LOST.load(Ordering::Relaxed)
    }

    /// 读取主线程已缓存的 AppKit 粘贴板可用性
    ///
    /// 后台能力探测线程只能读取该缓存，不能自行访问 `NSPasteboard`
    ///
    /// @return 主线程已确认 AppKit 粘贴板可用且未失效时返回 `true`
    pub fn cached_native_pasteboard_available() -> bool {
        NATIVE_PASTEBOARD_AVAILABLE.get().copied().unwrap_or(false)
            && !NATIVE_PASTEBOARD_LOST.load(Ordering::Relaxed)
    }

    /// 在主线程刷新 NSWorkspace 来源应用能力缓存
    ///
    /// @return 当前主线程可读取一片前景应用时返回 `true`
    pub fn probe_native_source_app_available() -> bool {
        if !is_process_main_thread() {
            return false;
        }
        let available = current_source_app_nsworkspace().is_some();
        NATIVE_SOURCE_APP_AVAILABLE.store(available, Ordering::Relaxed);
        available
    }

    /// 读取主线程已缓存的 NSWorkspace 来源应用能力
    ///
    /// @return 最近一次主线程探测成功时返回 `true`
    pub fn cached_native_source_app_available() -> bool {
        NATIVE_SOURCE_APP_AVAILABLE.load(Ordering::Relaxed)
    }

    /// 标记运行期 AppKit 粘贴板不可用
    ///
    /// 后续轮询直接走命令回退路径，不再反复调用会 panic 的 AppKit 入口
    fn mark_native_pasteboard_unavailable() {
        NATIVE_PASTEBOARD_LOST.store(true, Ordering::Relaxed);
    }

    /// 构造 NSPasteboard 类型名对象
    ///
    /// 直接使用 UTI 字符串构造，避免在禁止 unsafe 的 crate 中访问 extern static 常量
    ///
    /// @param name NSPasteboard 类型 UTI 名称
    /// @return 可用于 NSPasteboard 查询与写入的 NSString
    fn pasteboard_type(name: &str) -> Retained<NSString> {
        NSString::from_str(name)
    }

    /// 主线程单次读取原生粘贴板时的累计字节预算
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Debug)]
    struct NativeReadBudget {
        /// 允许物化到 owned Rust 内存的最大字节数
        limit: usize,
        /// 已经计入预算的字节数
        used: usize,
        /// 是否已因超过总预算而失败关闭
        exceeded: bool,
    }

    impl NativeReadBudget {
        /// 创建指定上限的读取预算
        ///
        /// @param limit 允许物化的最大字节数
        /// @return 尚未使用的读取预算
        fn new(limit: usize) -> Self {
            Self {
                limit,
                used: 0,
                exceeded: false,
            }
        }

        /// 尝试把一次物化计入总预算
        ///
        /// @param bytes 即将物化的字节数
        /// @return 仍在预算内时返回 `true`，超限时失败关闭并返回 `false`
        fn charge(&mut self, bytes: usize) -> bool {
            if self.exceeded {
                return false;
            }
            let next = self.used.saturating_add(bytes);
            if next > self.limit {
                self.exceeded = true;
                return false;
            }
            self.used = next;
            true
        }

        /// 返回是否已经超过总预算
        ///
        /// @return 已失败关闭时返回 `true`
        fn exceeded(&self) -> bool {
            self.exceeded
        }

        /// 返回已计入预算的字节数
        ///
        /// @return 已计入的字节数
        #[cfg(test)]
        fn used_bytes(&self) -> usize {
            self.used
        }
    }

    /// 构造原生粘贴板内容超限时的稳定错误
    ///
    /// @return 超限错误
    fn native_size_limit_error() -> PortError {
        PortError::new(
            crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
            "macOS 剪切板对象超过单项大小限制",
        )
    }

    /// 在预算内把 NSString 物化为 owned Rust 字符串
    ///
    /// @param value 原生字符串
    /// @param budget 当前读取预算
    /// @return 预算内返回 owned 字符串，超限或无法编码时返回 `None` 并标记失败关闭
    fn read_bounded_nsstring(value: &NSString, budget: &mut NativeReadBudget) -> Option<String> {
        if budget.exceeded() {
            return None;
        }
        let utf16_len = value.length();
        let utf8_len = value.lengthOfBytesUsingEncoding(NSUTF8StringEncoding);
        if utf8_len == 0 && utf16_len > 0 {
            // 无法计算 UTF-8 长度时失败关闭，避免无预算复制未知规模内容
            budget.exceeded = true;
            return None;
        }
        if !budget.charge(utf8_len) {
            return None;
        }
        Some(value.to_string())
    }

    /// 在预算内把 NSData 物化为 owned Rust 字节
    ///
    /// @param value 原生字节数据
    /// @param budget 当前读取预算
    /// @return 预算内返回 owned 字节，超限时返回 `None` 并标记失败关闭
    fn read_bounded_nsdata(value: &NSData, budget: &mut NativeReadBudget) -> Option<Vec<u8>> {
        if budget.exceeded() {
            return None;
        }
        let length = value.length();
        if !budget.charge(length) {
            return None;
        }
        Some(value.to_vec())
    }

    /// 在元数据预算内把 AppKit 类型名数组转换为 owned Rust 字符串
    ///
    /// @param types AppKit 返回的类型名数组
    /// @param budget 元数据读取预算
    /// @return 预算内返回类型名列表，超限或无法编码时返回 `None`
    fn read_type_names_with_budget(
        types: &NSArray<NSString>,
        budget: &mut NativeReadBudget,
    ) -> Option<Vec<String>> {
        let count = types.len();
        if count > MAX_PASTEBOARD_TYPE_ENTRIES
            || !budget.charge(count.saturating_mul(std::mem::size_of::<String>()))
        {
            budget.exceeded = true;
            return None;
        }
        let mut names = Vec::with_capacity(count);
        for index in 0..count {
            let value = types.objectAtIndex(index);
            names.push(read_bounded_nsstring(&value, budget)?);
        }
        Some(names)
    }

    /// 从 AppKit 属性列表中提取旧式文件路径并计入读取预算
    ///
    /// @param array `NSFilenamesPboardType` 返回的属性列表数组
    /// @param budget 当前读取预算
    /// @return 预算内提取的路径列表
    /// @throws PortError 任一字符串超过总预算时返回大小上限错误
    fn extract_legacy_file_paths(
        array: &NSArray,
        budget: &mut NativeReadBudget,
    ) -> Result<Vec<String>, PortError> {
        let count = array.len();
        if count > MAX_PASTEBOARD_ITEMS
            || !budget.charge(count.saturating_mul(std::mem::size_of::<String>()))
        {
            budget.exceeded = true;
            return Err(native_size_limit_error());
        }
        let mut paths = Vec::with_capacity(count);
        for index in 0..count {
            let element = array.objectAtIndex(index);
            let Some(path) = element.downcast_ref::<NSString>() else {
                continue;
            };
            let Some(path) = read_bounded_nsstring(path, budget) else {
                if budget.exceeded() {
                    return Err(native_size_limit_error());
                }
                continue;
            };
            paths.push(path);
        }
        Ok(paths)
    }

    /// 一次快照共享的粘贴板类型元数据
    ///
    /// 同一次读取中的表示收集、敏感标记判定和历史排除判定都复用这份元数据，避免在
    /// 主线程上重复扫描全部 item 类型并重复消耗元数据预算
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Debug)]
    struct PasteboardMetadata {
        /// 粘贴板顶层声明的类型名
        top_types: Vec<String>,
        /// 每个 item 声明的类型名
        item_types: Vec<Vec<String>>,
    }

    impl PasteboardMetadata {
        /// 迭代顶层和全部 item 声明的类型名
        ///
        /// @return 按顶层到 item 顺序排列的类型名迭代器
        fn all_type_names(&self) -> impl Iterator<Item = &str> {
            self.top_types
                .iter()
                .map(String::as_str)
                .chain(self.item_types.iter().flatten().map(String::as_str))
        }

        /// 判断元数据是否声明任意受支持的表示类型
        ///
        /// @return 至少声明一种受支持类型时返回 `true`
        fn declares_supported_representation(&self) -> bool {
            std::iter::once(self.top_types.as_slice())
                .chain(self.item_types.iter().map(Vec::as_slice))
                .any(declares_supported_representation)
        }
    }

    /// NSPasteboard 使用的纯文本类型名，覆盖现代 UTI 与旧式 Apple 类型
    const PLAIN_TEXT_TYPES: [&str; 5] = [
        "public.utf8-plain-text",
        "NSStringPboardType",
        "public.utf16-plain-text",
        "public.utf16-external-plain-text",
        "public.plain-text",
    ];

    /// NSPasteboard 使用的富文本与旧式文件列表类型名
    const RICH_TEXT_TYPES: [&str; 3] = ["public.html", "public.rtf", "NSFilenamesPboardType"];

    /// NSPasteboard 使用的图片与 URL 类型名
    const IMAGE_AND_URL_TYPES: [&str; 4] =
        ["public.png", "public.tiff", "public.file-url", "public.url"];

    /// 判断 NSPasteboard 类型名是否声明了纯文本
    ///
    /// @param types NSPasteboard 声明的全部类型名
    /// @return 声明任一种纯文本类型时返回 `true`
    fn declares_plain_text(types: &[String]) -> bool {
        PLAIN_TEXT_TYPES
            .iter()
            .any(|candidate| types.iter().any(|value| value == candidate))
    }

    /// 按声明顺序读取第一个非空纯文本表示
    ///
    /// 只发布 UTF-16 或旧式 `NSStringPboardType` 的应用不会同时提供 UTF-8 类型，
    /// 固定读取 UTF-8 会让这类剪切板在原生路径上读不到文本
    ///
    /// @param types NSPasteboard 声明的全部类型名
    /// @param read 按类型名读取字符串的闭包
    /// @return 第一个非空文本，全部缺失或为空时返回 `None`
    fn read_plain_text_with<F>(types: &[String], mut read: F) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        for candidate in PLAIN_TEXT_TYPES {
            if !types.iter().any(|value| value == candidate) {
                continue;
            }
            // 空字符串视为该类型没有内容，继续尝试下一个已声明类型
            if let Some(value) = read(candidate).filter(|value| !value.is_empty()) {
                return Some(value);
            }
        }
        None
    }

    /// 判断粘贴板声明的类型是否包含受支持的表示
    ///
    /// 常驻采集据此区分「当前内容没有可支持的表示」与「平台读取临时失败」
    /// 前者是终态，重复读取同一份内容不会得到不同结果，后者才值得重试
    ///
    /// @param types NSPasteboard 声明的全部类型名
    /// @return 至少出现一种受支持类型时返回 `true`
    fn declares_supported_representation(types: &[String]) -> bool {
        PLAIN_TEXT_TYPES
            .iter()
            .chain(RICH_TEXT_TYPES.iter())
            .chain(IMAGE_AND_URL_TYPES.iter())
            .any(|candidate| types.iter().any(|value| value == candidate))
    }

    /// 将 MIME 类型映射为 NSPasteboard 使用的 UTI
    ///
    /// @param mime_type 表示携带的 MIME 类型
    /// @return 标准 UTI 或原样返回的自定义粘贴板类型
    fn pasteboard_uti_for_mime(mime_type: &str) -> String {
        let normalized = mime_type.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "text/rtf" | "application/rtf" => "public.rtf".into(),
            "text/html" => "public.html".into(),
            "image/png" => "public.png".into(),
            "image/tiff" => "public.tiff".into(),
            "image/jpeg" => "public.jpeg".into(),
            "image/gif" => "com.compuserve.gif".into(),
            "image/bmp" => "com.microsoft.bmp".into(),
            "image/webp" => "org.webmproject.webp".into(),
            _ => normalized,
        }
    }

    /// 在元数据预算内一次性读取顶层和全部 item 的类型名
    ///
    /// 类型容器按 `String` 与 `Vec<String>` 的真实元素尺寸计费，并在分配前检查显式
    /// 条目上限，避免 AppKit 返回超大类型数组时先构造巨型 Rust 容器
    ///
    /// @param pasteboard 目标粘贴板
    /// @param items 已读取的粘贴板 item 数组
    /// @return 元数据读取成功时返回共享类型信息
    /// @throws PortError 类型名数量或编码字节超过元数据预算时返回大小上限错误
    fn read_pasteboard_metadata(
        pasteboard: &NSPasteboard,
        items: Option<&NSArray<NSPasteboardItem>>,
    ) -> Result<PasteboardMetadata, PortError> {
        let mut budget = NativeReadBudget::new(MAX_PASTEBOARD_METADATA_BYTES);
        let top_types = match pasteboard.types() {
            Some(types) => read_type_names_with_budget(&types, &mut budget)
                .ok_or_else(native_size_limit_error)?,
            None => Vec::new(),
        };
        let item_count = items.map_or(0, NSArray::len);
        if item_count > MAX_PASTEBOARD_ITEMS
            || !budget.charge(item_count.saturating_mul(std::mem::size_of::<Vec<String>>()))
        {
            return Err(native_size_limit_error());
        }
        let mut item_types = Vec::with_capacity(item_count);
        if let Some(items) = items {
            for index in 0..item_count {
                let item = items.objectAtIndex(index);
                item_types.push(
                    read_type_names_with_budget(&item.types(), &mut budget)
                        .ok_or_else(native_size_limit_error)?,
                );
            }
        }
        Ok(PasteboardMetadata {
            top_types,
            item_types,
        })
    }

    /// `CanIncludeInClipboardHistory` 标记读取后的判定结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum HistoryMarkerDecision {
        /// 粘贴板没有声明该标记
        Absent,
        /// 标记明确允许进入历史
        Allowed,
        /// 标记禁止进入历史，或标记存在但无法读取、无法解析
        Excluded,
    }

    /// 根据标记声明和原始值保守判定是否允许进入历史
    ///
    /// 标记已声明但数据与字符串都读取失败时返回排除，避免把读取失败误判为允许
    ///
    /// @param declared 粘贴板类型列表是否声明了该标记
    /// @param data 标记的原始数据
    /// @param text 标记的字符串形式
    /// @return 标记判定结果
    fn classify_history_marker(
        declared: bool,
        data: Option<&[u8]>,
        text: Option<&str>,
    ) -> HistoryMarkerDecision {
        if !declared && data.is_none() && text.is_none() {
            return HistoryMarkerDecision::Absent;
        }
        if data.is_none() && text.is_none() {
            return HistoryMarkerDecision::Excluded;
        }
        if let Some(allowed) = data.and_then(pasteboard_history_allowed) {
            return if allowed {
                HistoryMarkerDecision::Allowed
            } else {
                HistoryMarkerDecision::Excluded
            };
        }
        if let Some(allowed) = text.and_then(|value| pasteboard_history_allowed(value.as_bytes())) {
            return if allowed {
                HistoryMarkerDecision::Allowed
            } else {
                HistoryMarkerDecision::Excluded
            };
        }
        // 标记存在但值无法识别时保守排除，避免误采集声明了限制的内容
        HistoryMarkerDecision::Excluded
    }

    /// 判断类型名列表是否声明了指定粘贴板标记
    ///
    /// @param types 类型名列表
    /// @param marker 目标标记名
    /// @return 忽略 ASCII 大小写匹配时返回 `true`
    fn type_names_contain_marker(types: &[String], marker: &str) -> bool {
        types.iter().any(|value| value.eq_ignore_ascii_case(marker))
    }

    /// 在固定小上限内读取历史开关标记的原始字节
    ///
    /// @param value AppKit 返回的标记数据
    /// @return 未声明或在上限内时返回数据，超过上限时返回失败关闭标记
    /// @throws () 标记数据超过固定上限时返回
    fn bounded_history_marker_data(value: Option<Retained<NSData>>) -> Result<Option<Vec<u8>>, ()> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.length() > MAX_HISTORY_MARKER_BYTES {
            return Err(());
        }
        Ok(Some(value.to_vec()))
    }

    /// 在固定小上限内读取历史开关标记的字符串
    ///
    /// @param value AppKit 返回的标记字符串
    /// @return 未声明或在上限内时返回字符串，超过上限或无法编码时返回失败关闭标记
    /// @throws () 标记字符串超过固定上限或无法编码时返回
    fn bounded_history_marker_string(
        value: Option<Retained<NSString>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = value else {
            return Ok(None);
        };
        let utf8_len = value.lengthOfBytesUsingEncoding(NSUTF8StringEncoding);
        if utf8_len > MAX_HISTORY_MARKER_BYTES || (utf8_len == 0 && value.length() > 0) {
            return Err(());
        }
        Ok(Some(value.to_string()))
    }

    /// 仅在类型列表声明历史开关标记后读取标记值并判定历史策略
    ///
    /// @param types 粘贴板或单个 item 声明的类型名
    /// @param marker 目标标记名
    /// @param read_data 读取标记原始字节的闭包
    /// @param read_text 读取标记字符串的闭包
    /// @return 标记未声明、明确允许或需要保守排除的判定
    fn declared_history_marker_decision<FData, FText>(
        types: &[String],
        marker: &str,
        read_data: FData,
        read_text: FText,
    ) -> HistoryMarkerDecision
    where
        FData: FnOnce() -> Result<Option<Vec<u8>>, ()>,
        FText: FnOnce() -> Result<Option<String>, ()>,
    {
        if !type_names_contain_marker(types, marker) {
            return HistoryMarkerDecision::Absent;
        }
        let Ok(data) = read_data() else {
            return HistoryMarkerDecision::Excluded;
        };
        let Ok(text) = read_text() else {
            return HistoryMarkerDecision::Excluded;
        };
        classify_history_marker(true, data.as_deref(), text.as_deref())
    }

    /// 判断粘贴板是否通过 `CanIncludeInClipboardHistory` 禁止进入历史
    ///
    /// `org.nspasteboard.canIncludeInClipboardHistory` 只有值为 0 / false 时才明确排除；
    /// 标记已声明但值读取失败或无法解析时同样保守排除
    ///
    /// @param pasteboard 目标粘贴板
    /// @param items 当前粘贴板的 item 数组
    /// @param metadata 本次快照已读取并共享的类型元数据
    /// @return 任一位置禁止或无法确认允许时返回 `true`
    fn pasteboard_declares_history_exclusion(
        pasteboard: &NSPasteboard,
        items: Option<&NSArray<NSPasteboardItem>>,
        metadata: &PasteboardMetadata,
    ) -> bool {
        const MARKERS: [&str; 2] = [
            "org.nspasteboard.canIncludeInClipboardHistory",
            "CanIncludeInClipboardHistory",
        ];
        for name in MARKERS {
            let uti = pasteboard_type(name);
            if declared_history_marker_decision(
                &metadata.top_types,
                name,
                || bounded_history_marker_data(pasteboard.dataForType(&uti)),
                || bounded_history_marker_string(pasteboard.stringForType(&uti)),
            ) == HistoryMarkerDecision::Excluded
            {
                return true;
            }
            if let Some(items) = items {
                for (index, types) in metadata.item_types.iter().enumerate() {
                    let item = items.objectAtIndex(index);
                    if declared_history_marker_decision(
                        types,
                        name,
                        || bounded_history_marker_data(item.dataForType(&uti)),
                        || bounded_history_marker_string(item.stringForType(&uti)),
                    ) == HistoryMarkerDecision::Excluded
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 根据一次快照已共享的类型元数据判定敏感状态
    ///
    /// 任一位置声明敏感标记，或历史开关标记禁止、无法读取时都保守排除
    ///
    /// @param pasteboard 目标粘贴板
    /// @param items 当前粘贴板的 item 数组
    /// @param metadata 本次快照已读取并共享的类型元数据
    /// @return 内容可安全进入历史时返回 `Normal`，否则返回 `Excluded`
    fn sensitive_state_from_metadata(
        pasteboard: &NSPasteboard,
        items: Option<&NSArray<NSPasteboardItem>>,
        metadata: &PasteboardMetadata,
    ) -> SensitiveState {
        if metadata
            .all_type_names()
            .any(has_sensitive_pasteboard_marker)
            || pasteboard_declares_history_exclusion(pasteboard, items, metadata)
        {
            SensitiveState::Excluded
        } else {
            SensitiveState::Normal
        }
    }

    /// 收集粘贴板表示时的输出状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct PasteboardRepresentationCollection<'a> {
        /// 累积的表示集合
        values: &'a mut Vec<ClipboardRepresentation>,
        /// 与表示集合对齐的分组编号
        group_ids: &'a mut Vec<usize>,
        /// 下一个可分配的分组编号
        next_group: &'a mut usize,
        /// 是否已经读到文件表示
        has_file: &'a mut bool,
        /// 当前内容读取预算
        budget: &'a RefCell<NativeReadBudget>,
    }

    /// 读取单个粘贴板 item 声明的全部受支持表示
    ///
    /// @param types 当前 item 声明的类型名
    /// @param read_string 按类型名读取字符串的闭包
    /// @param read_data 按类型名读取原始字节的闭包
    /// @param values 累积全部 item 表示的输出集合
    /// @param has_file 标记是否已经读到文件表示
    /// @param budget 当前内容读取预算，用于派生字符串分配前计费
    fn append_representations_from_pasteboard_item<FString, FData>(
        types: &[String],
        mut read_string: FString,
        mut read_data: FData,
        values: &mut Vec<ClipboardRepresentation>,
        has_file: &mut bool,
        budget: &RefCell<NativeReadBudget>,
    ) where
        FString: FnMut(&str) -> Option<String>,
        FData: FnMut(&str) -> Option<Vec<u8>>,
    {
        let has_type = |name: &str| types.iter().any(|value| value == name);
        if declares_plain_text(types) {
            let text = read_plain_text_with(types, |name| read_string(name));
            if let Some(text) = text.filter(|value| !value.is_empty()) {
                values.push(ClipboardRepresentation::PlainText(text));
            }
        }
        if has_type("public.html") {
            let html = read_string("public.html")
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    read_data("public.html")
                        .filter(|data| !data.is_empty())
                        .and_then(|data| html_from_utf8_bytes_with_budget(data, budget))
                })
                .filter(|value| !value.is_empty());
            if let Some(html) = html {
                values.push(ClipboardRepresentation::Html(html));
            }
        }
        if has_type("public.rtf") {
            if let Some(data) = read_data("public.rtf").filter(|data| !data.is_empty()) {
                values.push(ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data,
                });
            }
        }
        if has_type("public.png") {
            if let Some(data) = read_data("public.png").filter(|data| !data.is_empty()) {
                values.push(ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data,
                });
            }
        }
        if has_type("public.tiff") {
            if let Some(data) = read_data("public.tiff").filter(|data| !data.is_empty()) {
                values.push(ClipboardRepresentation::Image {
                    mime_type: "image/tiff".into(),
                    data,
                });
            }
        }
        // 文件 URL 与普通 URL 分开读取，避免同一条目被同时记录为文件和 URI
        if let Some(file_url) = read_string("public.file-url") {
            if !file_url.is_empty() {
                let parsed =
                    crate::native_command::parse_uri_list_owned_with_budget(file_url, |bytes| {
                        budget.borrow_mut().charge(bytes)
                    })
                    .unwrap_or_default();
                *has_file |= parsed
                    .iter()
                    .any(|value| matches!(value, ClipboardRepresentation::File { .. }));
                values.extend(parsed);
            }
            return;
        }
        if let Some(url) = read_string("public.url").filter(|value| !value.is_empty()) {
            values.push(ClipboardRepresentation::Uri { uri: url });
        }
    }

    /// 在预算内把 HTML 字节回退转换为字符串
    ///
    /// 有效 UTF-8 直接复用读取缓冲区；无效字节先按 lossy 输出长度计费，再分配替换后的字符串
    ///
    /// @param data 从粘贴板读取的 HTML 原始字节
    /// @param budget 当前内容读取预算
    /// @return 预算内返回 HTML 文本，超限时返回 `None` 并标记失败关闭
    fn html_from_utf8_bytes_with_budget(
        data: Vec<u8>,
        budget: &RefCell<NativeReadBudget>,
    ) -> Option<String> {
        match String::from_utf8(data) {
            Ok(text) => Some(text),
            Err(error) => {
                let bytes = error.as_bytes();
                let lossy_len = crate::native_command::utf8_lossy_len(bytes);
                if !budget.borrow_mut().charge(lossy_len) {
                    return None;
                }
                Some(String::from_utf8_lossy(bytes).into_owned())
            }
        }
    }

    /// 按粘贴板 item 边界收集全部受支持表示并记录稳定分组
    ///
    /// @param item_types 每个粘贴板 item 声明的类型名列表
    /// @param read_string 按 item 序号与类型名读取字符串的闭包
    /// @param read_data 按 item 序号与类型名读取原始字节的闭包
    /// @param collection 本次快照的表示与分组收集状态
    fn collect_pasteboard_item_representations<FString, FData>(
        item_types: &[Vec<String>],
        mut read_string: FString,
        mut read_data: FData,
        collection: &mut PasteboardRepresentationCollection<'_>,
    ) where
        FString: FnMut(usize, &str) -> Option<String>,
        FData: FnMut(usize, &str) -> Option<Vec<u8>>,
    {
        for (item_index, types) in item_types.iter().enumerate() {
            let start = collection.values.len();
            append_representations_from_pasteboard_item(
                types,
                |name| read_string(item_index, name),
                |name| read_data(item_index, name),
                collection.values,
                collection.has_file,
                collection.budget,
            );
            let added = collection.values.len().saturating_sub(start);
            if added > 0 {
                let group = *collection.next_group;
                collection
                    .group_ids
                    .extend(std::iter::repeat_n(group, added));
                *collection.next_group = group.saturating_add(1);
            }
        }
    }

    /// 在共享预算内把单个旧式 macOS 文件路径转换为文件表示
    ///
    /// 路径不经过拆行或空白裁剪，派生名称、MIME 类型和 URI 都计入同一内容预算
    ///
    /// @param path AppKit 返回的原始路径
    /// @param budget 当前内容读取预算
    /// @return 保留原始文件名的文件表示
    /// @throws PortError 派生字段超过内容预算时返回大小上限错误
    fn legacy_file_representation_with_budget(
        path: &str,
        budget: &mut NativeReadBudget,
    ) -> Result<ClipboardRepresentation, PortError> {
        let name = macos_legacy_file_name(path);
        let mime_type = mime_type_for_name(name);
        let derived_bytes = name
            .len()
            .saturating_add(mime_type.map_or(0, str::len))
            .saturating_add(macos_legacy_file_uri_len(path));
        if !budget.charge(derived_bytes) {
            return Err(native_size_limit_error());
        }
        Ok(ClipboardRepresentation::File {
            name: name.to_owned(),
            mime_type: mime_type.map(str::to_owned),
            uri: macos_legacy_file_uri(path),
        })
    }

    /// 从 NSPasteboard 原生读取全部可用表示
    ///
    /// @param pasteboard 目标粘贴板
    /// @param items 当前粘贴板的 item 数组
    /// @param metadata 本次快照已读取并共享的类型元数据
    /// @return 读取到至少一个受支持表示时返回表示集合，没有受支持表示时返回 `None`
    /// @throws PortError 物化字节超过总预算时返回大小上限错误
    fn read_native_pasteboard_inner(
        pasteboard: &NSPasteboard,
        items: Option<&NSArray<NSPasteboardItem>>,
        metadata: &PasteboardMetadata,
    ) -> Result<Option<ClipboardRepresentations>, PortError> {
        let budget = RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES));
        let mut values = Vec::new();
        let mut group_ids = Vec::new();
        let mut next_group = 0usize;
        let mut has_file = false;
        let item_count = items.map_or(0, NSArray::len);
        let has_items = item_count > 0;
        let read_string = |item_index: usize, name: &str| -> Option<String> {
            if budget.borrow().exceeded() {
                return None;
            }
            let value = match items {
                Some(items) if has_items => items
                    .objectAtIndex(item_index)
                    .stringForType(&pasteboard_type(name)),
                _ => pasteboard.stringForType(&pasteboard_type(name)),
            }?;
            read_bounded_nsstring(&value, &mut budget.borrow_mut())
        };
        let read_data = |item_index: usize, name: &str| -> Option<Vec<u8>> {
            if budget.borrow().exceeded() {
                return None;
            }
            let data = match items {
                Some(items) if has_items => items
                    .objectAtIndex(item_index)
                    .dataForType(&pasteboard_type(name)),
                _ => pasteboard.dataForType(&pasteboard_type(name)),
            }?;
            read_bounded_nsdata(&data, &mut budget.borrow_mut())
        };
        let mut collection = PasteboardRepresentationCollection {
            values: &mut values,
            group_ids: &mut group_ids,
            next_group: &mut next_group,
            has_file: &mut has_file,
            budget: &budget,
        };
        let declares_legacy_filenames = metadata
            .all_type_names()
            .any(|value| value == "NSFilenamesPboardType");
        if has_items {
            collect_pasteboard_item_representations(
                &metadata.item_types,
                |item_index, name| read_string(item_index, name),
                |item_index, name| read_data(item_index, name),
                &mut collection,
            );
        } else {
            collect_pasteboard_item_representations(
                std::slice::from_ref(&metadata.top_types),
                |_, name| read_string(0, name),
                |_, name| read_data(0, name),
                &mut collection,
            );
        }
        // 现代 file-url 已解析出文件时以其为准；旧式列表仅在尚无文件表示时兜底
        let legacy_paths = if declares_legacy_filenames && !has_file {
            pasteboard
                .propertyListForType(&pasteboard_type("NSFilenamesPboardType"))
                .and_then(|property_list| property_list.downcast::<NSArray>().ok())
                .map(|array| {
                    let mut content_budget = budget.borrow_mut();
                    extract_legacy_file_paths(&array, &mut content_budget)
                })
                .transpose()?
        } else {
            None
        };
        if let Some(paths) = legacy_paths {
            // 旧式文件列表是权威来源，移除 AppKit 自动派生的相对 URI 或文件表示
            let mut filtered_values = Vec::with_capacity(values.len());
            let mut filtered_groups = Vec::with_capacity(group_ids.len());
            for (value, group) in values.into_iter().zip(group_ids) {
                if !matches!(
                    value,
                    ClipboardRepresentation::File { .. } | ClipboardRepresentation::Uri { .. }
                ) {
                    filtered_values.push(value);
                    filtered_groups.push(group);
                }
            }
            values = filtered_values;
            group_ids = filtered_groups;
            let mut content_budget = budget.borrow_mut();
            for path in &paths {
                let representation =
                    legacy_file_representation_with_budget(path, &mut content_budget)?;
                values.push(representation);
                group_ids.push(next_group);
                next_group = next_group.saturating_add(1);
            }
            if content_budget.exceeded() {
                return Err(native_size_limit_error());
            }
        }
        if budget.borrow().exceeded() {
            return Err(native_size_limit_error());
        }
        if budget.borrow().exceeded() {
            return Err(native_size_limit_error());
        }
        if values.is_empty() {
            Ok(None)
        } else if group_ids.len() == values.len() {
            Ok(Some(ClipboardRepresentations::from_group_ids(
                values, group_ids,
            )))
        } else {
            Ok(Some(ClipboardRepresentations::new(values)))
        }
    }

    /// 从单个 NSPasteboard 快照读取表示和敏感状态
    ///
    /// 整个快照只读取一次类型元数据，并将其同时用于表示读取、敏感标记判定和历史
    /// 排除判定
    ///
    /// @param pasteboard 目标粘贴板
    /// @return 可用表示与敏感状态，或仅包含不支持类型的标记
    /// @throws PortError 元数据、表示读取超过预算或已声明表示无法读取时返回
    fn read_native_pasteboard_snapshot_inner(
        pasteboard: &NSPasteboard,
    ) -> Result<SnapshotContentRead, PortError> {
        let items = pasteboard.pasteboardItems();
        let metadata = read_pasteboard_metadata(pasteboard, items.as_deref())?;
        let inner = read_native_pasteboard_inner(pasteboard, items.as_deref(), &metadata)?;
        match inner {
            Some(representations) => {
                let sensitive = sensitive_state_guarded(|| {
                    sensitive_state_from_metadata(pasteboard, items.as_deref(), &metadata)
                });
                Ok(SnapshotContentRead::Available {
                    representations,
                    sensitive,
                })
            }
            None if metadata.declares_supported_representation() => Err(PortError::new(
                "clipboard_read_failed",
                "当前 macOS 剪切板无法读取已声明的受支持表示",
            )),
            None => Ok(SnapshotContentRead::Unsupported),
        }
    }

    /// 安全读取 NSPasteboard 一次快照的表示和敏感状态
    ///
    /// @return AppKit 可用时返回共享元数据读取结果
    /// @throws PortError 非主线程、AppKit 不可用、运行期失效或内容超过预算时返回
    fn read_native_pasteboard_snapshot() -> Result<SnapshotContentRead, PortError> {
        ensure_process_main_thread("读取 NSPasteboard 快照")?;
        if !probe_native_pasteboard() {
            return Err(PortError::new(
                "native_clipboard_unavailable",
                "NSPasteboard generalPasteboard 在当前桌面会话不可用",
            ));
        }
        match std::panic::catch_unwind(|| {
            let pasteboard = NSPasteboard::generalPasteboard();
            read_native_pasteboard_snapshot_inner(&pasteboard)
        }) {
            Ok(result) => result,
            Err(_) => {
                mark_native_pasteboard_unavailable();
                Err(PortError::new(
                    "native_clipboard_unavailable",
                    "NSPasteboard generalPasteboard 在当前桌面会话不可用",
                ))
            }
        }
    }

    /// 按表示集合记录的稳定 item 归属生成 NSPasteboard item 分组
    ///
    /// 新读取的粘贴板快照保留每个原始 item 的分组边界，旧式扁平构造则已按历史
    /// 写回启发式推导分组，文件与 URI 始终各自独占 item
    ///
    /// @param representations 要写回的表示集合
    /// @return 按分组首次出现顺序排列的 item 分组
    fn native_pasteboard_item_groups(
        representations: &ClipboardRepresentations,
    ) -> Vec<Vec<&ClipboardRepresentation>> {
        representations.groups()
    }

    /// 将全部可用表示一次性写入 NSPasteboard
    ///
    /// 每个可恢复的分组使用独立 item，纯文本回退与同一内容的其他表示共同写入
    ///
    /// @param representations 要写回的表示集合
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError AppKit 不可用或 NSPasteboard 拒绝写入时返回
    fn write_native_pasteboard(
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        ensure_process_main_thread("写回 NSPasteboard")?;
        if !probe_native_pasteboard() {
            return Err(PortError::new(
                "clipboard_write_failed",
                "NSPasteboard generalPasteboard 在当前桌面会话不可用",
            ));
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write_native_pasteboard_inner(representations)
        }))
        .map_err(|_| {
            mark_native_pasteboard_unavailable();
            PortError::new(
                "clipboard_write_failed",
                "NSPasteboard generalPasteboard 在当前桌面会话不可用",
            )
        })?
    }

    /// 在 AppKit 可用时构造并写入全部粘贴板 item
    ///
    /// @param representations 要写回的表示集合
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError 没有可写入表示或写入被拒绝时返回
    fn write_native_pasteboard_inner(
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        debug_assert!(is_process_main_thread());
        let pasteboard = NSPasteboard::generalPasteboard();
        let mut objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = Vec::new();
        for group in native_pasteboard_item_groups(representations) {
            let item = NSPasteboardItem::new();
            for value in group {
                match value {
                    ClipboardRepresentation::PlainText(text) => {
                        let value = NSString::from_str(text);
                        let uti = pasteboard_type("public.utf8-plain-text");
                        if !item.setString_forType(&value, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入纯文本表示",
                            ));
                        }
                    }
                    ClipboardRepresentation::Html(html) => {
                        let value = NSString::from_str(html);
                        let uti = pasteboard_type("public.html");
                        if !item.setString_forType(&value, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入 HTML 表示",
                            ));
                        }
                    }
                    ClipboardRepresentation::RichText { mime_type, data } => {
                        let data = NSData::with_bytes(data.as_slice());
                        let uti = pasteboard_uti_for_mime(mime_type);
                        let uti = NSString::from_str(&uti);
                        if !item.setData_forType(&data, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入富文本表示",
                            ));
                        }
                    }
                    ClipboardRepresentation::Image { mime_type, data } => {
                        let data = NSData::with_bytes(data.as_slice());
                        let uti = pasteboard_uti_for_mime(mime_type);
                        let uti = NSString::from_str(&uti);
                        if !item.setData_forType(&data, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入图片表示",
                            ));
                        }
                    }
                    ClipboardRepresentation::File { uri, .. } => {
                        let value = NSString::from_str(uri);
                        let uti = pasteboard_type("public.file-url");
                        if !item.setString_forType(&value, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入文件表示",
                            ));
                        }
                    }
                    ClipboardRepresentation::Uri { uri } => {
                        let value = NSString::from_str(uri);
                        let uti = pasteboard_type("public.url");
                        if !item.setString_forType(&value, &uti) {
                            return Err(PortError::new(
                                "clipboard_write_failed",
                                "NSPasteboard 拒绝写入 URI 表示",
                            ));
                        }
                    }
                }
            }
            objects.push(ProtocolObject::from_retained(item));
        }
        if objects.is_empty() {
            return Err(PortError::new(
                "clipboard_write_failed",
                "没有可写回的 NSPasteboard 表示",
            ));
        }
        let array = NSArray::from_retained_slice(&objects);
        pasteboard.clearContents();
        if pasteboard.writeObjects(&array) {
            Ok(())
        } else {
            Err(PortError::new(
                "clipboard_write_failed",
                "NSPasteboard 拒绝写入剪切板表示",
            ))
        }
    }

    /// 单次读取到的剪切板内容表示与敏感状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum SnapshotContentRead {
        /// 当前变化包含至少一个受支持表示
        Available {
            /// 当前快照的可用内容表示
            representations: ClipboardRepresentations,
            /// 与同一份类型元数据对应的敏感状态
            sensitive: SensitiveState,
        },
        /// 当前变化只包含不受支持的类型
        Unsupported,
    }

    /// 经过变化计数校验后的单次快照读取结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum SnapshotAttempt {
        /// 前后变化计数一致，快照可以提交
        Ready(MacClipboardSnapshot),
        /// 前后变化计数一致，但没有受支持表示
        Unsupported { change_count: u64 },
        /// 读取期间粘贴板发生变化，必须整份丢弃
        Changed { current_count: u64 },
    }

    /// 可进行前后变化计数校验的 macOS 快照来源
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    trait PasteboardSnapshotSource {
        /// 读取当前 NSPasteboard 变化计数
        ///
        /// @return 当前变化计数
        /// @throws PortError 无法访问 NSPasteboard 时返回
        fn change_count(&mut self) -> Result<u64, PortError>;

        /// 读取当前内容表示与敏感状态
        ///
        /// @return 可用表示及敏感状态，或仅含不受支持类型的标记
        /// @throws PortError 平台内容读取失败时返回
        fn read_snapshot_content(&mut self) -> Result<SnapshotContentRead, PortError>;

        /// 读取当前前台应用作为来源元数据
        ///
        /// @return 可识别时返回来源应用
        fn read_source_app(&mut self) -> Option<SourceApp>;
    }

    /// 在指定起始计数之后读取一次快照并校验粘贴板是否发生变化
    ///
    /// @param source 快照来源
    /// @param before 读取内容前观察到的变化计数
    /// @return 稳定快照、仅不支持类型或变化冲突结果
    /// @throws PortError 平台访问失败且读取期间未发生并发变化时返回
    fn read_snapshot_attempt_after<S>(
        source: &mut S,
        before: u64,
    ) -> Result<SnapshotAttempt, PortError>
    where
        S: PasteboardSnapshotSource,
    {
        let content_result = source.read_snapshot_content();
        let body = match content_result {
            Ok(SnapshotContentRead::Available {
                representations,
                sensitive,
            }) => {
                let source_app = source.read_source_app();
                Ok(Some((representations, sensitive, source_app)))
            }
            Ok(SnapshotContentRead::Unsupported) => Ok(None),
            Err(error) => Err(error),
        };
        let after = source.change_count()?;
        if before != after {
            return Ok(SnapshotAttempt::Changed {
                current_count: after,
            });
        }
        match body? {
            Some((representations, sensitive, source_app)) => Ok(SnapshotAttempt::Ready(
                MacClipboardSnapshot::with_representations(
                    before,
                    representations,
                    source_app,
                    now_ms(),
                    sensitive,
                ),
            )),
            None => Ok(SnapshotAttempt::Unsupported {
                change_count: before,
            }),
        }
    }

    /// 尝试从来源读取一个未发生并发变化的快照，并保留变化观察上下文
    ///
    /// @param source 快照来源
    /// @param last_change_count 监听器最近一次消费的变化计数
    /// @param _wait_interval 没有新变化时的等待间隔
    /// @return 空闲、快照、已丢弃的不支持类型或带变化观察状态的失败
    fn poll_change_outcome_with_source<S>(
        source: &mut S,
        last_change_count: &mut u64,
        _wait_interval: Duration,
    ) -> MacClipboardPoll
    where
        S: PasteboardSnapshotSource,
    {
        let before = match source.change_count() {
            Ok(change_count) => change_count,
            Err(error) => {
                return MacClipboardPoll::Failed {
                    error,
                    change_observed: false,
                    change_count: None,
                };
            }
        };
        if before == *last_change_count {
            return MacClipboardPoll::Idle;
        }

        match read_snapshot_attempt_after(source, before) {
            Ok(SnapshotAttempt::Ready(snapshot)) => {
                *last_change_count = snapshot.change_count;
                MacClipboardPoll::Observed(snapshot)
            }
            Ok(SnapshotAttempt::Unsupported { change_count }) => {
                // 粘贴板只声明了不受支持的类型时，推进令牌避免常驻线程反复读取同一份内容
                *last_change_count = change_count;
                MacClipboardPoll::Unsupported { change_count }
            }
            Ok(SnapshotAttempt::Changed { .. }) => MacClipboardPoll::Idle,
            Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
                // 超限内容已经稳定并完成预算校验，推进令牌避免常驻线程反复读取同一份超限对象
                *last_change_count = before;
                MacClipboardPoll::Failed {
                    error,
                    change_observed: true,
                    change_count: Some(before),
                }
            }
            Err(error) => MacClipboardPoll::Failed {
                error,
                change_observed: true,
                change_count: Some(before),
            },
        }
    }

    /// 尝试从来源读取一个未发生并发变化的快照
    ///
    /// @param source 快照来源
    /// @param last_change_count 监听器最近一次消费的变化计数
    /// @param wait_interval 没有新变化时的等待间隔
    /// @return 稳定时不返回旧快照；竞态变化立即返回 `None` 交给下一轮重试
    /// @throws PortError 平台访问失败时返回
    fn poll_change_with_source<S>(
        source: &mut S,
        last_change_count: &mut u64,
        wait_interval: Duration,
    ) -> Result<Option<MacClipboardSnapshot>, PortError>
    where
        S: PasteboardSnapshotSource,
    {
        match poll_change_outcome_with_source(source, last_change_count, wait_interval) {
            MacClipboardPoll::Idle | MacClipboardPoll::Unsupported { .. } => Ok(None),
            MacClipboardPoll::Observed(snapshot) => Ok(Some(snapshot)),
            MacClipboardPoll::Failed { error, .. } => Err(error),
        }
    }

    /// 精确变化计数下读取到的 macOS 剪切板结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum MacClipboardSnapshotRead {
        /// 前后变化计数一致且包含可用表示
        Stable(MacClipboardSnapshot),
        /// 当前变化只包含不受支持的类型
        Unsupported {
            /// 已消费的变化计数
            change_count: u64,
        },
        /// 当前变化计数已经偏离调用方预期
        Stale {
            /// 最新观察到的变化计数
            current_count: u64,
        },
        /// 读取失败并保留失败前已观察到的变化计数
        Failed {
            /// 平台稳定错误
            error: PortError,
            /// 失败前已观察到的变化计数
            observed_count: Option<u64>,
        },
    }

    /// AppKit 写回后的精确变化计数结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum MacClipboardNativeWriteOutcome {
        /// 写回成功且写回前后的变化计数都可读取
        Confirmed {
            /// 写回前的变化计数
            before_count: u64,
            /// 写回后的变化计数
            after_count: u64,
        },
        /// 写回明确失败
        Failed {
            /// 平台稳定错误
            error: PortError,
            /// 失败时已观察到的变化计数
            observed_count: Option<u64>,
        },
        /// 写回成功但无法确认写回后的变化计数
        OutcomeUnknown {
            /// 写回前已观察到的变化计数
            observed_count: Option<u64>,
        },
    }

    /// 接入 macOS 系统剪切板写回与快照读取边界
    ///
    /// 优先通过 AppKit `NSPasteboard` 读写全部受支持表示；AppKit 不可用时仅保留
    /// `pbpaste`/`pbcopy` 纯文本写回与快照辅助，不提供可用的后台变化监听
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandClipboard;

    impl MacCommandClipboard {
        /// 重新探测 macOS 剪切板与权限能力
        ///
        /// 后台能力缓存线程会同步执行外部命令与 Apple Event 探测；主线程调用时禁止
        /// 启动外部命令，只返回依赖进程内 AppKit/AX 探测的保守降级快照
        ///
        /// @return macOS 剪切板能力快照
        pub fn capabilities(&self) -> super::MacClipboardCapabilities {
            if is_process_main_thread() {
                return main_thread_mac_capabilities();
            }
            let accessibility_trusted = probe_accessibility_trust();
            let osascript_available = command_available("osascript");
            let system_events_available = osascript_available && probe_system_events_automation();
            mac_capabilities_from_probes(
                probe_clipboard_capability(),
                accessibility_trusted,
                osascript_available,
                system_events_available,
                cached_native_source_app_available(),
            )
        }

        /// 读取当前精确变化计数供 helper 探测
        ///
        /// @return 当前 AppKit 粘贴板变化计数
        /// @throws PortError 非主线程或 AppKit 不可用时返回
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        pub(crate) fn probe_change_count(&mut self) -> Result<u64, PortError> {
            current_change_count()
        }

        /// 仅在调用方预期变化计数下读取 AppKit 粘贴板快照
        ///
        /// 该方法不重试竞态变化，读取期间计数发生变化时返回 `Stale`
        ///
        /// @param expected_count 调用方预期读取的变化计数
        /// @return 稳定快照、不受支持类型、过期或平台读取失败
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        pub(crate) fn read_snapshot_at(&mut self, expected_count: u64) -> MacClipboardSnapshotRead {
            if let Err(error) = ensure_process_main_thread("读取 NSPasteboard 快照") {
                return MacClipboardSnapshotRead::Failed {
                    error,
                    observed_count: None,
                };
            }
            let before = match <Self as PasteboardSnapshotSource>::change_count(self) {
                Ok(change_count) => change_count,
                Err(error) => {
                    return MacClipboardSnapshotRead::Failed {
                        error,
                        observed_count: None,
                    };
                }
            };
            if before != expected_count {
                return MacClipboardSnapshotRead::Stale {
                    current_count: before,
                };
            }
            match read_snapshot_attempt_after(self, before) {
                Ok(SnapshotAttempt::Ready(snapshot)) => MacClipboardSnapshotRead::Stable(snapshot),
                Ok(SnapshotAttempt::Unsupported { change_count }) => {
                    MacClipboardSnapshotRead::Unsupported { change_count }
                }
                Ok(SnapshotAttempt::Changed { current_count }) => {
                    MacClipboardSnapshotRead::Stale { current_count }
                }
                Err(error) => MacClipboardSnapshotRead::Failed {
                    error,
                    observed_count: Some(before),
                },
            }
        }

        /// 使用 AppKit 写回全部可用表示并确认前后变化计数
        ///
        /// 与普通端口写回不同，该入口不降级到 pbcopy，确保 helper 进程中的
        /// NSPasteboard 访问保持单一 AppKit 事务与精确计数确认
        ///
        /// @param representations 要写回的内容表示集合
        /// @return 写回确认、明确失败或写回结果未知
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        pub(crate) fn write_native_representations_with_revision(
            &mut self,
            representations: &ClipboardRepresentations,
        ) -> MacClipboardNativeWriteOutcome {
            let before_count = match current_change_count() {
                Ok(change_count) => change_count,
                Err(error) => {
                    return MacClipboardNativeWriteOutcome::Failed {
                        error,
                        observed_count: None,
                    };
                }
            };
            match write_native_pasteboard(representations) {
                Ok(()) => match current_change_count() {
                    Ok(after_count) => MacClipboardNativeWriteOutcome::Confirmed {
                        before_count,
                        after_count,
                    },
                    Err(_) => MacClipboardNativeWriteOutcome::OutcomeUnknown {
                        observed_count: Some(before_count),
                    },
                },
                Err(error) => {
                    let observed_count = current_change_count().ok().or(Some(before_count));
                    MacClipboardNativeWriteOutcome::Failed {
                        error,
                        observed_count,
                    }
                }
            }
        }
    }

    impl MacClipboardApi for MacCommandClipboard {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, crate::PortError> {
            ensure_process_main_thread("读取 NSPasteboard 快照")?;
            loop {
                let before = <Self as PasteboardSnapshotSource>::change_count(self)?;
                match read_snapshot_attempt_after(self, before)? {
                    SnapshotAttempt::Ready(snapshot) => return Ok(snapshot),
                    SnapshotAttempt::Changed { .. } => continue,
                    SnapshotAttempt::Unsupported { .. } => {
                        return Err(PortError::new(
                            "clipboard_read_failed",
                            "当前 macOS 剪切板没有可支持的表示",
                        ));
                    }
                }
            }
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            ensure_process_main_thread("写入 macOS 剪切板")?;
            write("pbcopy", &[], text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            ensure_process_main_thread("写入 macOS 剪切板表示")?;
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                return write_plain_text(self, representations);
            }
            // AppKit 可访问时一次性写入全部表示，不可用时命令边界只写纯文本，不伪造富表示
            if write_native_pasteboard(representations).is_ok() {
                return Ok(());
            }
            write_plain_text(self, representations)
        }

        fn current_change_count(&mut self) -> Option<u64> {
            is_process_main_thread()
                .then(current_change_count)
                .and_then(Result::ok)
        }
    }

    impl PasteboardSnapshotSource for MacCommandClipboard {
        fn change_count(&mut self) -> Result<u64, PortError> {
            current_change_count()
        }

        fn read_snapshot_content(&mut self) -> Result<SnapshotContentRead, PortError> {
            read_native_pasteboard_snapshot()
        }

        fn read_source_app(&mut self) -> Option<SourceApp> {
            current_source_app()
        }
    }

    /// 使用 AppKit `NSPasteboard.changeCount` 检查系统剪切板所有权变化
    ///
    /// macOS 没有公开的剪切板变更通知，`changeCount` 是系统提供的原生变化令牌
    /// 主线程非阻塞轮询只在令牌变化时读取内容，内容由 `MacCommandClipboard` 读取，
    /// 因此内容读取失败时错误会继续向上层传播；构造失败说明 AppKit 粘贴板不可用，
    /// 上层必须把采集标记为不可用并保持空闲，不得回退到无法读取敏感声明的命令轮询
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug)]
    pub struct MacPasteboardChangeListener {
        command: MacCommandClipboard,
        last_change_count: u64,
    }

    impl MacPasteboardChangeListener {
        /// 创建从当前系统剪切板令牌开始监听的实例
        ///
        /// 没有 AppKit pasteboard（例如无桌面会话的测试进程）时返回稳定错误，
        /// 调用方应把剪切板采集标记为不可用，不再启动命令轮询
        ///
        /// @return 从当前变化令牌开始监听的实例
        /// @throws PortError 不在主线程或 AppKit 粘贴板不可用时返回
        pub fn new() -> Result<Self, PortError> {
            ensure_process_main_thread("初始化 NSPasteboard 监听器")?;
            Ok(Self {
                command: MacCommandClipboard,
                last_change_count: current_change_count()?,
            })
        }

        /// 使用自定义等待间隔创建监听器，便于宿主和测试调整响应延迟
        ///
        /// 主线程轮询必须非阻塞，保留该参数仅为兼容既有调用；
        /// 监听器不会在 `poll_change` 中休眠
        ///
        /// @param _wait_interval 兼容既有调用保留的等待间隔
        /// @return 从当前变化令牌开始监听的实例
        /// @throws PortError 不在主线程或 AppKit 粘贴板不可用时返回
        pub fn with_interval(_wait_interval: Duration) -> Result<Self, PortError> {
            Self::new()
        }

        /// 返回监听器最近消费的 AppKit 变化令牌
        ///
        /// @return 最近一次消费的 AppKit 变化令牌
        pub fn last_change_count(&self) -> u64 {
            self.last_change_count
        }

        /// 在当前主线程非阻塞检查一次粘贴板变化
        ///
        /// @return 有新且稳定的快照时返回 `Some`，没有变化或只有不支持类型时返回 `None`
        /// @throws PortError 不在主线程或 AppKit 访问失败时返回
        pub fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            ensure_process_main_thread("轮询 NSPasteboard")?;
            poll_change_with_source(
                &mut self.command,
                &mut self.last_change_count,
                Duration::from_millis(50),
            )
        }

        /// 在当前主线程非阻塞检查一次粘贴板变化并保留丢弃与失败上下文
        ///
        /// @return 空闲、稳定快照、已丢弃的不支持类型或带观察状态的失败
        /// @throws PortError 不在主线程时返回
        pub fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
            ensure_process_main_thread("轮询 NSPasteboard")?;
            Ok(poll_change_outcome_with_source(
                &mut self.command,
                &mut self.last_change_count,
                Duration::from_millis(50),
            ))
        }
    }

    impl MacClipboardApi for MacPasteboardChangeListener {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, crate::PortError> {
            self.poll_change()?.ok_or_else(|| {
                PortError::new(
                    "clipboard_no_change",
                    "当前主线程没有待消费的 macOS 剪切板变化",
                )
            })
        }

        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, crate::PortError> {
            self.poll_change()
        }

        fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, crate::PortError> {
            self.poll_change_outcome()
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            self.command.write_text(text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            self.command.write_representations(representations, mode)
        }

        fn capabilities(&self) -> super::MacClipboardCapabilities {
            self.command.capabilities()
        }

        fn current_change_count(&mut self) -> Option<u64> {
            self.command.current_change_count()
        }
    }

    /// 只能在应用主线程调用的 macOS 粘贴板后端
    ///
    /// 后端实例始终留在应用所有者线程；后台客户端只能通过 owned Rust 请求访问它，
    /// 不得跨线程持有 `NSPasteboard`、`NSPasteboardItem` 或其它 AppKit 对象
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    pub trait MacPasteboardMainThreadBackend: Send + 'static {
        /// 非阻塞检查一次粘贴板变化
        ///
        /// @return 有新且稳定的 owned 快照时返回 `Some`
        /// @throws PortError 平台访问失败时返回
        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError>;

        /// 非阻塞检查一次粘贴板变化并保留丢弃与失败上下文
        ///
        /// 默认实现兼容只返回快照的后端；原生监听器会覆盖该入口
        ///
        /// @return 空闲、快照、已丢弃的不支持类型或带观察状态的失败
        /// @throws PortError 后端调用无法返回结构化结果时返回
        fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
            match self.poll_change() {
                Ok(Some(snapshot)) => Ok(MacClipboardPoll::Observed(snapshot)),
                Ok(None) => Ok(MacClipboardPoll::Idle),
                Err(error) => Ok(MacClipboardPoll::Failed {
                    error,
                    change_observed: false,
                    change_count: None,
                }),
            }
        }

        /// 在主线程写入纯文本
        ///
        /// @param text 要写入的 owned 文本
        /// @return 写入成功时返回 `Ok(())`
        /// @throws PortError 写入失败时返回
        fn write_text(&mut self, text: &str) -> Result<(), PortError>;

        /// 在主线程写入全部内容表示
        ///
        /// @param representations 要写入的 owned 内容表示
        /// @param mode 写回模式
        /// @return 写入成功时返回 `Ok(())`
        /// @throws PortError 写入失败时返回
        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), PortError>;

        /// 写入纯文本并返回写回完成后的平台变化计数
        ///
        /// 默认实现兼容只实现基础写回的测试后端；真实监听后端应直接返回写回事务
        /// 紧随其后的精确计数，避免后续查询跨越外部粘贴板写入
        ///
        /// @param text 要写入的纯文本
        /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
        /// @throws PortError 平台写入失败时返回
        fn write_text_with_revision(&mut self, text: &str) -> Result<Option<u64>, PortError> {
            self.write_text(text)?;
            Ok(self.current_change_count())
        }

        /// 写入全部内容表示并返回写回完成后的平台变化计数
        ///
        /// 默认实现兼容只实现基础写回的测试后端；真实监听后端应直接返回写回事务
        /// 紧随其后的精确计数，避免后续查询跨越外部粘贴板写入
        ///
        /// @param representations 要写入的内容表示
        /// @param mode 写回模式
        /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
        /// @throws PortError 平台写入失败时返回
        fn write_representations_with_revision(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<Option<u64>, PortError> {
            self.write_representations(representations, mode)?;
            Ok(self.current_change_count())
        }

        /// 读取当前粘贴板变化计数
        ///
        /// 仅真实后端或支持计数的测试后端需要覆盖该入口
        ///
        /// @return 当前平台变化计数，不支持时返回 `None`
        fn current_change_count(&mut self) -> Option<u64> {
            None
        }

        /// 在主线程读取粘贴板能力状态
        ///
        /// @return 当前 macOS 粘贴板能力快照
        fn capabilities(&self) -> super::MacClipboardCapabilities;
    }

    impl MacPasteboardMainThreadBackend for MacPasteboardChangeListener {
        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            MacPasteboardChangeListener::poll_change(self)
        }

        fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
            MacPasteboardChangeListener::poll_change_outcome(self)
        }

        fn write_text(&mut self, text: &str) -> Result<(), PortError> {
            <Self as MacClipboardApi>::write_text(self, text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), PortError> {
            <Self as MacClipboardApi>::write_representations(self, representations, mode)
        }

        fn current_change_count(&mut self) -> Option<u64> {
            self.command.current_change_count()
        }

        fn capabilities(&self) -> super::MacClipboardCapabilities {
            <Self as MacClipboardApi>::capabilities(self)
        }
    }

    /// 主线程请求的 owned 响应通道
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    type MainThreadClipboardReply<T> = SyncSender<Result<T, PortError>>;

    /// 从后台采集端发往应用主线程的请求
    ///
    /// 所有请求与响应只包含 owned Rust 值，绝不携带 AppKit 对象
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    enum MainThreadClipboardRequest {
        /// 请求非阻塞检查一次粘贴板变化
        PollChange(Vec<MainThreadClipboardReply<MacClipboardPoll>>),
        /// 请求在主线程写入纯文本
        WriteText {
            /// owned 文本
            text: String,
            /// owned 响应通道
            reply: MainThreadClipboardReply<Option<u64>>,
        },
        /// 请求在主线程写入全部内容表示
        WriteRepresentations {
            /// owned 内容表示
            representations: ClipboardRepresentations,
            /// 写回模式
            mode: clipboard_domain::PasteMode,
            /// owned 响应通道
            reply: MainThreadClipboardReply<Option<u64>>,
        },
        /// 请求读取粘贴板能力状态
        Capabilities(MainThreadClipboardReply<super::MacClipboardCapabilities>),
    }

    impl MainThreadClipboardRequest {
        /// 让等待中的客户端立即收到稳定失败
        ///
        /// @param error 失败原因
        fn fail(self, error: PortError) {
            match self {
                Self::PollChange(replies) => {
                    for reply in replies {
                        let _ = reply.send(Err(error.clone()));
                    }
                }
                Self::Capabilities(reply) => {
                    let _ = reply.send(Err(error));
                }
                Self::WriteText { reply, .. } | Self::WriteRepresentations { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
            }
        }
    }

    /// 主线程后端的所有者线程约束
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone, Copy, Debug)]
    enum MainThreadClipboardOwner {
        /// 必须是进程主线程
        ProcessMain,
        /// 测试注入后端时指定的所有者线程
        Specific(ThreadId),
    }

    impl MainThreadClipboardOwner {
        /// 判断当前线程是否就是后端所有者线程
        ///
        /// @return 当前线程可以访问原生后端时返回 `true`
        fn is_current_thread(self) -> bool {
            match self {
                Self::ProcessMain => is_process_main_thread(),
                Self::Specific(thread_id) => thread::current().id() == thread_id,
            }
        }
    }

    /// 主线程剪切板服务的运行指标
    ///
    /// 记录变化检测和回复分发耗时，便于确认昂贵原生读取的主线程预算
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct MainThreadClipboardMetrics {
        /// 已由主线程处理的请求数量
        pub serviced_requests: u64,
        /// 因已有待处理变化轮询而合并的重复 PollChange 数量
        pub merged_poll_requests: u64,
        /// 主线程检测到粘贴板变化的次数
        pub detected_changes: u64,
        /// 主线程空 tick 次数
        pub idle_ticks: u64,
        /// 最近一次检测到变化并构造 owned 快照的主线程耗时
        pub last_change_duration: Option<Duration>,
        /// 主线程检测到变化并构造 owned 快照的最大耗时
        pub max_change_duration: Duration,
        /// 最近一次向等待方克隆并发送回复的主线程耗时
        pub last_reply_dispatch_duration: Option<Duration>,
        /// 主线程向等待方克隆并发送回复的最大耗时
        pub max_reply_dispatch_duration: Duration,
    }

    impl MainThreadClipboardMetrics {
        /// 生成不包含正文、路径或平台错误消息的诊断摘要
        ///
        /// @return 只包含固定字段名、计数和耗时的单行诊断文本
        pub fn redacted_diagnostic_line(&self) -> String {
            let duration_us = |value: Option<Duration>| {
                value.map_or_else(|| "none".to_owned(), |value| value.as_micros().to_string())
            };

            format!(
                "macos_clipboard_metrics serviced_requests={} merged_poll_requests={} detected_changes={} idle_ticks={} last_change_us={} max_change_us={} last_reply_dispatch_us={} max_reply_dispatch_us={}",
                self.serviced_requests,
                self.merged_poll_requests,
                self.detected_changes,
                self.idle_ticks,
                duration_us(self.last_change_duration),
                self.max_change_duration.as_micros(),
                duration_us(self.last_reply_dispatch_duration),
                self.max_reply_dispatch_duration.as_micros(),
            )
        }
    }

    /// 主线程请求队列的共享状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct MainThreadClipboardQueue {
        /// 请求队列及关闭标志
        state: Mutex<MainThreadClipboardQueueState>,
        /// 服务运行指标
        metrics: Mutex<MainThreadClipboardMetrics>,
        /// 同时排队的请求上限
        capacity: usize,
        /// 允许访问原生后端的线程身份
        owner: MainThreadClipboardOwner,
    }

    /// 请求队列的内部可变状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct MainThreadClipboardQueueState {
        /// 尚未被主线程处理的请求
        requests: VecDeque<MainThreadClipboardRequest>,
        /// 服务关闭后拒绝后续请求
        closed: bool,
    }

    impl MainThreadClipboardQueue {
        /// 创建有界主线程请求队列
        ///
        /// @param capacity 同时排队的请求上限
        /// @param owner 允许处理请求的后端所有者线程
        /// @return 可跨后台线程共享的请求队列
        fn new(capacity: usize, owner: MainThreadClipboardOwner) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MainThreadClipboardQueueState {
                    requests: VecDeque::new(),
                    closed: false,
                }),
                metrics: Mutex::new(MainThreadClipboardMetrics::default()),
                capacity: capacity.max(1),
                owner,
            })
        }

        /// 排入一个请求并等待主线程处理
        ///
        /// @param make_request 把 owned 响应通道绑定到具体请求
        /// @return 主线程处理结果
        /// @throws PortError 所有者线程重入、队列关闭、已满或主线程处理失败时返回
        fn enqueue<T>(
            &self,
            make_request: impl FnOnce(MainThreadClipboardReply<T>) -> MainThreadClipboardRequest,
        ) -> Result<T, PortError> {
            if self.owner.is_current_thread() {
                return Err(PortError::new(
                    MAIN_THREAD_CLIPBOARD_REENTRANT_ERROR_CODE,
                    "不能在 macOS 剪切板所有者线程同步等待主线程服务",
                ));
            }
            let (reply, receiver) = sync_channel(1);
            let mut merged = false;
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.closed {
                    return Err(PortError::new(
                        MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE,
                        "macOS 主线程剪切板服务已关闭",
                    ));
                }
                let request = make_request(reply);
                match request {
                    MainThreadClipboardRequest::PollChange(mut replies) => {
                        // 已有待处理的 PollChange 时把等待方合并到同一次后端读取
                        let existing =
                            state.requests.iter_mut().find_map(|request| match request {
                                MainThreadClipboardRequest::PollChange(existing) => Some(existing),
                                _ => None,
                            });
                        if let Some(existing) = existing {
                            if existing.len() >= MAX_MERGED_POLL_WAITERS {
                                return Err(PortError::new(
                                    MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE,
                                    "macOS 主线程剪切板合并轮询等待方已满",
                                ));
                            }
                            existing.append(&mut replies);
                            merged = true;
                        } else {
                            if state.requests.len() >= self.capacity {
                                return Err(PortError::new(
                                    MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE,
                                    "macOS 主线程剪切板请求队列已满",
                                ));
                            }
                            state
                                .requests
                                .push_back(MainThreadClipboardRequest::PollChange(replies));
                        }
                    }
                    request => {
                        if state.requests.len() >= self.capacity {
                            return Err(PortError::new(
                                MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE,
                                "macOS 主线程剪切板请求队列已满",
                            ));
                        }
                        state.requests.push_back(request);
                    }
                }
            }
            if merged {
                self.record_merged_poll();
            }
            receiver.recv().map_err(|_| {
                PortError::new(
                    MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE,
                    "macOS 主线程剪切板服务已关闭",
                )
            })?
        }

        /// 按入队顺序取出一个待处理请求
        ///
        /// @return 下一个待处理请求，队列为空时返回 `None`
        fn pop_next(&self) -> Option<MainThreadClipboardRequest> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.requests.pop_front()
        }

        /// 取走当前全部待处理请求
        ///
        /// @return 按入队顺序排列的请求
        fn take_requests(&self) -> Vec<MainThreadClipboardRequest> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.requests.drain(..).collect()
        }

        /// 记录一次重复 PollChange 合并
        fn record_merged_poll(&self) {
            let mut metrics = self
                .metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.merged_poll_requests = metrics.merged_poll_requests.saturating_add(1);
        }

        /// 记录一次空主线程 tick
        fn record_idle_tick(&self) {
            let mut metrics = self
                .metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.idle_ticks = metrics.idle_ticks.saturating_add(1);
        }

        /// 记录一个已处理的主线程请求
        fn record_serviced_request(&self) {
            let mut metrics = self
                .metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.serviced_requests = metrics.serviced_requests.saturating_add(1);
        }

        /// 记录一次变化轮询的主线程耗时
        ///
        /// @param duration 后端检测变化并构造快照的耗时
        /// @param result 本次轮询结果
        fn record_poll_change(
            &self,
            duration: Duration,
            result: &Result<MacClipboardPoll, PortError>,
        ) {
            let mut metrics = self
                .metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(result, Ok(MacClipboardPoll::Observed(_))) {
                metrics.detected_changes = metrics.detected_changes.saturating_add(1);
            }
            metrics.last_change_duration = Some(duration);
            if duration > metrics.max_change_duration {
                metrics.max_change_duration = duration;
            }
        }

        /// 记录一次回复克隆与发送的主线程耗时
        ///
        /// @param duration 向等待方克隆并发送响应的耗时
        fn record_reply_dispatch(&self, duration: Duration) {
            let mut metrics = self
                .metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.last_reply_dispatch_duration = Some(duration);
            if duration > metrics.max_reply_dispatch_duration {
                metrics.max_reply_dispatch_duration = duration;
            }
        }

        /// 读取当前运行指标快照
        ///
        /// @return 当前运行指标
        fn metrics(&self) -> MainThreadClipboardMetrics {
            self.metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        /// 读取当前等待主线程处理的请求数量
        ///
        /// @return 队列中尚未被取走的请求数
        #[cfg(test)]
        fn pending_len(&self) -> usize {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .requests
                .len()
        }

        /// 关闭队列并让所有等待中的客户端立即解除阻塞
        fn close(&self) {
            let pending = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.closed = true;
                state.requests.drain(..).collect::<Vec<_>>()
            };
            for request in pending {
                request.fail(PortError::new(
                    MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE,
                    "macOS 主线程剪切板服务已关闭",
                ));
            }
        }
    }

    /// 后台采集线程持有的 macOS 主线程剪切板客户端
    ///
    /// 该类型只包含跨线程安全的请求队列，允许在后台线程调用；每次调用都会把 owned
    /// 请求交给应用主线程服务并等待 owned 结果，因此后台线程不会直接触碰 AppKit
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone)]
    pub struct MacPasteboardWorkerClient {
        /// 共享主线程请求队列
        queue: Arc<MainThreadClipboardQueue>,
    }

    impl MacPasteboardWorkerClient {
        /// 请求应用主线程非阻塞检查一次粘贴板变化
        ///
        /// @return 有变化时返回 owned 快照，没有变化时返回 `None`
        /// @throws PortError 主线程服务关闭或平台读取失败时返回
        pub fn poll_change(&self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            match self.poll_change_outcome()? {
                MacClipboardPoll::Idle | MacClipboardPoll::Unsupported { .. } => Ok(None),
                MacClipboardPoll::Observed(snapshot) => Ok(Some(snapshot)),
                MacClipboardPoll::Failed { error, .. } => Err(error),
            }
        }

        /// 请求应用主线程轮询变化并保留丢弃与失败上下文
        ///
        /// @return 空闲、快照、已丢弃的不支持类型或带观察状态的失败
        /// @throws PortError 主线程服务关闭或请求无法提交时返回
        pub fn poll_change_outcome(&self) -> Result<MacClipboardPoll, PortError> {
            self.queue
                .enqueue(|reply| MainThreadClipboardRequest::PollChange(vec![reply]))
        }

        /// 请求应用主线程写入纯文本
        ///
        /// @param text 要写入的文本
        /// @return 写入成功时返回 `Ok(())`
        /// @throws PortError 主线程服务关闭或写入失败时返回
        pub fn write_text(&self, text: &str) -> Result<(), PortError> {
            self.write_text_with_revision(text).map(|_| ())
        }

        /// 请求应用主线程写入纯文本并返回写回完成后的精确变化计数
        ///
        /// 主线程会在同一次写回请求的回复中携带该计数，不再额外查询可能被外部
        /// 粘贴板写入干扰的当前计数
        ///
        /// @param text 要写入的文本
        /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
        /// @throws PortError 主线程服务关闭或写入失败时返回
        pub fn write_text_with_revision(&self, text: &str) -> Result<Option<u64>, PortError> {
            let text = text.to_owned();
            self.queue
                .enqueue(move |reply| MainThreadClipboardRequest::WriteText { text, reply })
        }

        /// 请求应用主线程写入全部内容表示
        ///
        /// @param representations 要写入的内容表示
        /// @param mode 写回模式
        /// @return 写入成功时返回 `Ok(())`
        /// @throws PortError 主线程服务关闭或写入失败时返回
        pub fn write_representations(
            &self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), PortError> {
            self.write_representations_with_revision(representations, mode)
                .map(|_| ())
        }

        /// 请求应用主线程写入全部内容表示并返回写回完成后的精确变化计数
        ///
        /// 主线程会在同一次写回请求的回复中携带该计数，不再额外查询可能被外部
        /// 粘贴板写入干扰的当前计数
        ///
        /// @param representations 要写入的内容表示
        /// @param mode 写回模式
        /// @return 写回完成后的平台变化计数，无法取得时返回 `None`
        /// @throws PortError 主线程服务关闭或写入失败时返回
        pub fn write_representations_with_revision(
            &self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<Option<u64>, PortError> {
            let representations = representations.clone();
            self.queue.enqueue(
                move |reply| MainThreadClipboardRequest::WriteRepresentations {
                    representations,
                    mode,
                    reply,
                },
            )
        }

        /// 请求应用主线程读取平台能力状态
        ///
        /// @return owned 能力快照
        /// @throws PortError 主线程服务关闭或读取失败时返回
        pub fn request_capabilities(&self) -> Result<super::MacClipboardCapabilities, PortError> {
            self.queue.enqueue(MainThreadClipboardRequest::Capabilities)
        }
    }

    impl MacClipboardApi for MacPasteboardWorkerClient {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError> {
            self.poll_change()?.ok_or_else(|| {
                PortError::new(
                    "clipboard_no_change",
                    "当前主线程没有待消费的 macOS 剪切板变化",
                )
            })
        }

        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            MacPasteboardWorkerClient::poll_change(self)
        }

        fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
            MacPasteboardWorkerClient::poll_change_outcome(self)
        }

        fn write_text(&mut self, text: &str) -> Result<(), PortError> {
            MacPasteboardWorkerClient::write_text(self, text)
        }

        fn write_text_with_revision(&mut self, text: &str) -> Result<Option<u64>, PortError> {
            MacPasteboardWorkerClient::write_text_with_revision(self, text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), PortError> {
            MacPasteboardWorkerClient::write_representations(self, representations, mode)
        }

        fn write_representations_with_revision(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<Option<u64>, PortError> {
            MacPasteboardWorkerClient::write_representations_with_revision(
                self,
                representations,
                mode,
            )
        }

        fn capabilities(&self) -> super::MacClipboardCapabilities {
            self.request_capabilities()
                .unwrap_or_else(|_| super::MacClipboardCapabilities::pending_probe())
        }
    }

    /// 持有原生后端、必须在应用主线程接受服务请求的 macOS 剪切板服务
    ///
    /// 主线程定时/事件泵每次调用 `service_pending` 最多处理一个已到达的 owned 请求，
    /// 剩余请求留待后续 tick，避免一次事件泵内无界阻塞；没有请求时不会访问 AppKit；
    /// 析构时关闭队列并唤醒等待中的后台客户端
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    pub struct MacPasteboardMainThread<B = MacPasteboardChangeListener> {
        /// 跨线程共享请求队列
        queue: Arc<MainThreadClipboardQueue>,
        /// 仅在本服务所有者线程调用的原生后端
        backend: B,
        /// 允许服务请求的线程身份
        owner: MainThreadClipboardOwner,
        /// 最近一次输出脱敏运行指标的时间
        last_metrics_log: Instant,
        /// 周期性输出脱敏运行指标的最小间隔
        metrics_log_interval: Duration,
    }

    impl MacPasteboardMainThread<MacPasteboardChangeListener> {
        /// 在进程主线程初始化真实 `NSPasteboard` 边界
        ///
        /// @return 持有真实监听后端的服务实例
        /// @throws PortError 不在主线程或初始 `changeCount` 读取失败时返回
        pub fn new() -> Result<Self, PortError> {
            ensure_process_main_thread("初始化 macOS 主线程剪切板服务")?;
            let backend = MacPasteboardChangeListener::new()?;
            Ok(Self {
                queue: MainThreadClipboardQueue::new(8, MainThreadClipboardOwner::ProcessMain),
                backend,
                owner: MainThreadClipboardOwner::ProcessMain,
                last_metrics_log: Instant::now(),
                metrics_log_interval: MAIN_THREAD_METRICS_LOG_INTERVAL,
            })
        }
    }

    impl<B> MacPasteboardMainThread<B>
    where
        B: MacPasteboardMainThreadBackend,
    {
        /// 使用注入后端构造服务，并把当前线程记录为后端所有者
        ///
        /// 该入口用于确定性测试和自定义宿主；真实 `NSPasteboard` 后端仍会独立校验
        /// 进程主线程，避免测试便利绕过生产线程契约
        ///
        /// @param backend 仅允许在所有者线程调用的后端
        /// @return 绑定当前线程为所有者的主线程服务
        /// @throws PortError 当前实现不会返回错误
        #[doc(hidden)]
        pub fn with_backend_on_current_thread(backend: B) -> Result<Self, PortError> {
            let owner = MainThreadClipboardOwner::Specific(thread::current().id());
            Ok(Self {
                queue: MainThreadClipboardQueue::new(8, owner),
                backend,
                owner,
                last_metrics_log: Instant::now(),
                metrics_log_interval: MAIN_THREAD_METRICS_LOG_INTERVAL,
            })
        }

        /// 创建可交给后台采集线程的 owned 请求客户端
        ///
        /// @return 跨线程安全的客户端句柄
        pub fn client(&self) -> MacPasteboardWorkerClient {
            MacPasteboardWorkerClient {
                queue: Arc::clone(&self.queue),
            }
        }

        /// 在所有者线程非阻塞处理当前已到达的单个请求
        ///
        /// 每次调用最多推进一个昂贵请求，剩余请求留在队列等待后续 tick；
        /// 没有请求时立即返回且不触碰原生后端；在错误线程调用时只返回稳定错误，
        /// 绝不调用后端
        pub fn service_pending(&mut self) {
            if !self.owner.is_current_thread() {
                let requests = self.queue.take_requests();
                for request in requests {
                    request.fail(main_thread_required_error("处理 macOS 剪切板请求"));
                }
                return;
            }
            let Some(request) = self.queue.pop_next() else {
                self.queue.record_idle_tick();
                self.emit_periodic_metrics();
                return;
            };
            self.handle_request(request);
            self.emit_periodic_metrics();
        }

        /// 返回主线程剪切板服务的运行指标快照
        ///
        /// @return 包含变化检测耗时与请求处理数量的指标
        pub fn metrics(&self) -> MainThreadClipboardMetrics {
            self.queue.metrics()
        }

        /// 到达输出间隔时向标准错误输出不含正文和路径的运行指标
        fn emit_periodic_metrics(&mut self) {
            if self.last_metrics_log.elapsed() < self.metrics_log_interval {
                return;
            }
            self.last_metrics_log = Instant::now();
            eprintln!("{}", self.queue.metrics().redacted_diagnostic_line());
        }

        /// 在所有者线程执行单个 owned 请求
        ///
        /// @param request 后台线程发送的 owned 请求
        fn handle_request(&mut self, request: MainThreadClipboardRequest) {
            self.queue.record_serviced_request();
            match request {
                MainThreadClipboardRequest::PollChange(replies) => {
                    let started = Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.backend.poll_change_outcome()
                    }));
                    let elapsed = started.elapsed();
                    let result = result.unwrap_or_else(|_| Err(native_bridge_failed()));
                    self.queue.record_poll_change(elapsed, &result);
                    let dispatch_started = Instant::now();
                    for reply in replies {
                        let _ = reply.send(result.clone());
                    }
                    self.queue.record_reply_dispatch(dispatch_started.elapsed());
                }
                MainThreadClipboardRequest::WriteText { text, reply } => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.backend.write_text_with_revision(&text)
                    }));
                    let dispatch_started = Instant::now();
                    let _ = reply.send(result.unwrap_or_else(|_| Err(native_bridge_failed())));
                    self.queue.record_reply_dispatch(dispatch_started.elapsed());
                }
                MainThreadClipboardRequest::WriteRepresentations {
                    representations,
                    mode,
                    reply,
                } => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.backend
                            .write_representations_with_revision(&representations, mode)
                    }));
                    let dispatch_started = Instant::now();
                    let _ = reply.send(result.unwrap_or_else(|_| Err(native_bridge_failed())));
                    self.queue.record_reply_dispatch(dispatch_started.elapsed());
                }
                MainThreadClipboardRequest::Capabilities(reply) => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.backend.capabilities()
                    }));
                    let dispatch_started = Instant::now();
                    let _ = reply.send(result.map_err(|_| native_bridge_failed()));
                    self.queue.record_reply_dispatch(dispatch_started.elapsed());
                }
            }
        }
    }

    impl<B> Drop for MacPasteboardMainThread<B> {
        fn drop(&mut self) {
            self.queue.close();
        }
    }

    /// 构造主线程粘贴板后端异常错误
    ///
    /// @return 带稳定错误码的后端异常错误
    fn native_bridge_failed() -> PortError {
        PortError::new(
            MAIN_THREAD_CLIPBOARD_FAILED_ERROR_CODE,
            "macOS 主线程剪切板后端执行失败",
        )
    }

    /// 在硬超时内运行主线程显式动作命令
    ///
    /// @param program 要执行的程序名
    /// @param args 传给程序的参数
    /// @param timeout 允许等待的最长时间
    /// @return 命令在超时内成功退出时返回 `Ok(())`
    /// @throws PortError 启动失败、超时或返回失败状态时返回
    fn run_command_with_timeout(
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<(), PortError> {
        let mut child = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| {
                PortError::new(
                    "platform_command_failed",
                    format!("无法执行平台命令 {program}: {error}"),
                )
            })?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(PortError::new(
                            "platform_command_failed",
                            format!("平台命令 {program} 返回失败状态"),
                        ))
                    };
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(PortError::new(
                            "platform_command_timeout",
                            format!("平台命令 {program} 超时"),
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PortError::new(
                        "platform_command_failed",
                        format!("无法等待平台命令 {program}: {error}"),
                    ));
                }
            }
        }
    }

    /// 读取当前 NSPasteboard 的变化计数
    ///
    /// @return 当前非负变化计数
    /// @throws PortError 非主线程调用或 NSPasteboard 不可用时返回
    fn current_change_count() -> Result<u64, PortError> {
        ensure_process_main_thread("读取 NSPasteboard.changeCount")?;
        if !probe_native_pasteboard() {
            return Err(PortError::new(
                "native_clipboard_unavailable",
                "NSPasteboard generalPasteboard 在当前桌面会话不可用",
            ));
        }
        std::panic::catch_unwind(|| NSPasteboard::generalPasteboard().changeCount().max(0) as u64)
            .map_err(|_| {
                mark_native_pasteboard_unavailable();
                PortError::new(
                    "native_clipboard_unavailable",
                    "NSPasteboard generalPasteboard 在当前桌面会话不可用",
                )
            })
    }

    /// 在探针异常时保守返回敏感排除状态
    ///
    /// @param probe 返回敏感状态的平台探针
    /// @return 探针正常完成时返回其结果，panic 时返回排除
    fn sensitive_state_guarded<F>(probe: F) -> SensitiveState
    where
        F: FnOnce() -> SensitiveState,
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe))
            .unwrap_or(SensitiveState::Excluded)
    }

    /// 根据 AppKit 可用性决定是否执行原生敏感探针
    ///
    /// pbpaste 无法读取密码管理器使用的 NSPasteboard 私有类型，AppKit 不可用时必须
    /// 失败关闭，不能把无法确认的剪切板内容视为普通内容
    ///
    /// @param native_pasteboard_available AppKit NSPasteboard 是否可用
    /// @param read_native_sensitive_state AppKit 可用时执行的敏感探针
    /// @return AppKit 可用时返回探针结果，不可用时返回排除
    #[cfg(test)]
    fn sensitive_state_for_native_pasteboard<F>(
        native_pasteboard_available: bool,
        read_native_sensitive_state: F,
    ) -> SensitiveState
    where
        F: FnOnce() -> SensitiveState,
    {
        if native_pasteboard_available {
            read_native_sensitive_state()
        } else {
            SensitiveState::Excluded
        }
    }

    /// 根据 AppKit 与命令回退探测结果映射剪切板能力状态
    ///
    /// pbpaste/pbcopy 能完成纯文本写回，但无法读取密码管理器声明的敏感类型；因此只有
    /// AppKit NSPasteboard 可用时才声明完整的剪切板采集能力，命令回退时保留明确的降级原因
    ///
    /// @param appkit_available AppKit NSPasteboard 是否可用
    /// @param commands_available pbpaste 与 pbcopy 是否同时可用
    /// @return 能安全完成采集时为可用，否则返回准确原因
    fn clipboard_capability_from_probes(
        appkit_available: bool,
        commands_available: bool,
    ) -> CapabilityStatus {
        if appkit_available {
            CapabilityStatus::Available
        } else if commands_available {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosPasteboardFallbackPlainTextOnly,
            }
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosNoClipboardBoundary,
            }
        }
    }

    /// 探测系统剪切板读写边界是否可用
    ///
    /// @return 剪切板能力状态
    fn probe_clipboard_capability() -> CapabilityStatus {
        let appkit_available = if is_process_main_thread() {
            probe_native_pasteboard()
        } else {
            cached_native_pasteboard_available()
        };
        let commands_available =
            !appkit_available && command_available("pbpaste") && command_available("pbcopy");
        clipboard_capability_from_probes(appkit_available, commands_available)
    }

    /// 探测当前进程是否拥有 Accessibility 辅助功能授权
    ///
    /// 通过本地安全封装直接调用 ApplicationServices 的 `AXIsProcessTrusted`，按真实进程
    /// 身份检查 TCC 授权状态，不使用 System Events 子进程结果推断
    ///
    /// @return macOS 上返回 `Some(当前进程是否已授权)`，不把其它能力探测结果当作授权
    fn probe_accessibility_trust() -> Option<bool> {
        lumaclip_macos_accessibility::is_process_trusted()
    }

    /// 探测 osascript 是否能访问 System Events 自动化接口
    ///
    /// 该查询不模拟键盘输入，也不作为当前进程 Accessibility 授权的替代判断
    ///
    /// @return System Events 查询成功时返回 `true`
    fn probe_system_events_automation() -> bool {
        capture(
            "osascript",
            &["-e", "tell application \"System Events\" to get version"],
        )
        .is_ok()
    }

    /// 将彼此独立的探测结果映射为 macOS 能力快照
    ///
    /// @param clipboard 剪切板探测结果
    /// @param accessibility_trusted 当前进程 Accessibility 探测结果
    /// @param osascript_available 是否找到 osascript 自动粘贴边界
    /// @param system_events_available System Events 自动化查询是否成功
    /// @param source_app_available NSWorkspace 是否成功返回当前前台应用
    /// @return macOS 能力快照
    fn mac_capabilities_from_probes(
        clipboard: CapabilityStatus,
        accessibility_trusted: Option<bool>,
        osascript_available: bool,
        system_events_available: bool,
        source_app_available: bool,
    ) -> super::MacClipboardCapabilities {
        let accessibility = match accessibility_trusted {
            Some(true) => CapabilityStatus::Available,
            Some(false) => CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            },
            None => CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityUnverifiable,
            },
        };
        let auto_paste = if !osascript_available {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteOsascriptUnavailable,
            }
        } else if accessibility_trusted != Some(true) {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
            }
        } else if !system_events_available {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable,
            }
        } else {
            CapabilityStatus::Available
        };
        let source_app = if source_app_available {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
            }
        };
        let foreground_window = if source_app_available {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
            }
        };
        super::MacClipboardCapabilities {
            clipboard,
            accessibility,
            auto_paste,
            source_app,
            foreground_window,
        }
    }

    /// 将 helper 报告的剪切板与来源应用状态和宿主权限探测结果组合为完整能力快照
    ///
    /// 该入口不访问 `NSPasteboard` 或 `NSWorkspace`，只探测宿主进程的 Accessibility 与自动化权限，
    /// 供主进程在 pasteboard helper 隔离后安全构建平台能力
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param clipboard helper 报告的剪切板能力状态
    /// @param source_app helper 报告的来源应用读取能力状态
    /// @return 完整 macOS 能力快照
    pub fn mac_host_capabilities_with_clipboard(
        clipboard: CapabilityStatus,
        source_app: CapabilityStatus,
    ) -> super::MacClipboardCapabilities {
        let accessibility_trusted = probe_accessibility_trust();
        let osascript_available = command_available("osascript");
        let system_events_available = osascript_available && probe_system_events_automation();
        mac_host_capabilities_from_parts(
            clipboard,
            source_app,
            accessibility_trusted,
            osascript_available,
            system_events_available,
        )
    }

    /// 使用可注入的探测结果组合 helper 能力与宿主权限状态
    ///
    /// 该纯函数不执行 AppKit、AX 或外部命令探测，保留 helper 给出的不可用原因，
    /// 便于生产后台探测与确定性测试共享同一映射规则
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param clipboard helper 报告的剪切板能力状态
    /// @param source_app helper 报告的来源应用读取能力状态
    /// @param accessibility_trusted 宿主 Accessibility 授权探测结果
    /// @param osascript_available 宿主是否具备 osascript 命令边界
    /// @param system_events_available System Events 自动化查询是否成功
    /// @return 完整 macOS 能力快照
    pub fn mac_host_capabilities_from_parts(
        clipboard: CapabilityStatus,
        source_app: CapabilityStatus,
        accessibility_trusted: Option<bool>,
        osascript_available: bool,
        system_events_available: bool,
    ) -> super::MacClipboardCapabilities {
        let source_app_available = matches!(source_app, CapabilityStatus::Available);
        let mut capabilities = mac_capabilities_from_probes(
            clipboard,
            accessibility_trusted,
            osascript_available,
            system_events_available,
            source_app_available,
        );
        capabilities.source_app = source_app;
        if let CapabilityStatus::Unavailable { reason } = &capabilities.source_app {
            capabilities.foreground_window = CapabilityStatus::Unavailable { reason: *reason };
        }
        capabilities
    }

    /// 构造主线程可用的保守 macOS 能力快照
    ///
    /// 只执行进程内 AppKit/AX 探测，不启动 osascript 或其它外部命令
    ///
    /// @return 不等待后台自动化探测的能力快照
    fn main_thread_mac_capabilities() -> super::MacClipboardCapabilities {
        let clipboard = if probe_native_pasteboard() {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosPasteboardProbingInBackground,
            }
        };
        let mut capabilities = mac_capabilities_from_probes(
            clipboard,
            probe_accessibility_trust(),
            false,
            false,
            probe_native_source_app_available(),
        );
        capabilities.auto_paste = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::MacosAutoPasteProbingInBackground,
        };
        capabilities
    }

    /// 收集 macOS 命令回退能读到的剪切板表示
    ///
    /// `pbpaste` 只支持 `rtf`、`ps` 与 `txt` 三种偏好，未知类型会被当成纯文本返回，
    /// 因此命令回退只采信纯文本和旧式文件路径列表，富文本与图片交给 AppKit 路径
    ///
    /// @param plain 纯文本读取器
    /// @param files 文件路径列表读取器
    /// @return 至少包含一个表示时返回表示集合
    /// @throws PortError 所有读取路径均失败时返回
    #[cfg(test)]
    fn collect_mac_representations<FPlain, FFiles>(
        plain: FPlain,
        files: FFiles,
    ) -> Result<ClipboardRepresentations, PortError>
    where
        FPlain: FnOnce() -> Result<String, PortError>,
        FFiles: FnOnce() -> Result<String, PortError>,
    {
        let mut values = Vec::new();
        let plain_error = match plain() {
            Ok(text) if !text.is_empty() => {
                values.push(ClipboardRepresentation::PlainText(text));
                None
            }
            Ok(_) => None,
            Err(error) => Some(error),
        };
        append_file_representation_with(&mut values, files);
        if values.is_empty() {
            return Err(plain_error.unwrap_or_else(|| {
                PortError::new("clipboard_read_failed", "当前 macOS 剪切板没有可支持的表示")
            }));
        }
        Ok(ClipboardRepresentations::new(values))
    }

    /// 使用注入的文件列表读取器追加文件表示
    ///
    /// @param values 表示集合
    /// @param read 文件路径读取器
    #[cfg(test)]
    fn append_file_representation_with<F>(values: &mut Vec<ClipboardRepresentation>, read: F)
    where
        F: FnOnce() -> Result<String, PortError>,
    {
        let Ok(paths) = read() else {
            return;
        };
        values.extend(crate::native_command::parse_path_list(&paths));
    }

    /// 将 NSRunningApplication 映射为来源应用元数据
    ///
    /// @param application NSWorkspace 返回的前台应用
    /// @return 至少能识别显示名或标识符时返回来源应用
    fn source_app_from_running_application(
        application: &NSRunningApplication,
    ) -> Option<SourceApp> {
        let display_name = application
            .localizedName()
            .map(|value| value.to_string())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let bundle_identifier = application
            .bundleIdentifier()
            .map(|value| value.to_string())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let process_name = display_name.clone().or(bundle_identifier)?;
        Some(SourceApp {
            process_name,
            display_name,
        })
    }

    /// 通过 NSWorkspace 读取当前前台应用
    ///
    /// @return AppKit 返回可用前台应用时返回来源应用
    fn current_source_app_nsworkspace() -> Option<SourceApp> {
        if !is_process_main_thread() {
            return None;
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let workspace = NSWorkspace::sharedWorkspace();
            workspace
                .frontmostApplication()
                .and_then(|application| source_app_from_running_application(&application))
        }))
        .ok()
        .flatten()
    }

    /// 捕获当前前台应用实例，供会话内恢复使用
    ///
    /// 返回的实例只保存在内存中，不序列化到数据库、日志或磁盘，避免持久化窗口相关隐私元数据
    ///
    /// @return 可访问 AppKit 且存在前台应用时返回应用实例
    fn current_frontmost_application() -> Option<Retained<NSRunningApplication>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            NSWorkspace::sharedWorkspace().frontmostApplication()
        }))
        .ok()
        .flatten()
    }

    /// 将无符号进程标识安全转换为 AppKit 使用的有符号进程标识
    ///
    /// @param pid `std::process::id()` 返回的进程标识
    /// @return 能表示为正 `pid_t` 时返回 `Some`
    fn process_pid_from_u32(pid: u32) -> Option<i32> {
        let pid = i32::try_from(pid).ok()?;
        (pid > 0).then_some(pid)
    }

    /// 读取当前 LumaClip 进程标识
    ///
    /// @return 安全转换为 AppKit 进程标识时返回当前进程 PID
    /// @throws PortError 当前进程标识无法转换时返回
    fn current_process_pid() -> Result<i32, PortError> {
        process_pid_from_u32(std::process::id()).ok_or_else(|| {
            PortError::new("foreground_capture_failed", "无法确认当前 macOS 进程标识")
        })
    }

    /// 读取当前前台应用作为剪切板来源元数据
    ///
    /// 只使用不依赖 System Events 权限的 NSWorkspace 原生路径；读取失败时返回无来源，
    /// 不在主线程启动外部命令或等待自动化授权
    ///
    /// @return 能识别前台应用时返回来源应用
    fn current_source_app() -> Option<SourceApp> {
        current_source_app_nsworkspace()
    }

    /// 计算所有表示的变化令牌
    ///
    /// @param representations 剪切板表示集合
    /// @return 稳定的非零变化令牌
    #[cfg(test)]
    fn representation_sequence(representations: &ClipboardRepresentations) -> u64 {
        let mut bytes = Vec::new();
        for value in representations.iter() {
            match value {
                ClipboardRepresentation::PlainText(text) | ClipboardRepresentation::Html(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                }
                ClipboardRepresentation::RichText { mime_type, data }
                | ClipboardRepresentation::Image { mime_type, data } => {
                    bytes.extend_from_slice(mime_type.as_bytes());
                    bytes.extend_from_slice(data);
                }
                ClipboardRepresentation::File { uri, .. }
                | ClipboardRepresentation::Uri { uri } => bytes.extend_from_slice(uri.as_bytes()),
            }
        }
        crate::native_command::sequence_bytes(&bytes)
    }

    /// 用集合中的纯文本表示写回剪切板
    ///
    /// @param clipboard macOS 剪切板端口
    /// @param representations 剪切板表示集合
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有纯文本表示或系统写回失败时返回
    fn write_plain_text(
        clipboard: &mut MacCommandClipboard,
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        crate::native_command::write_plain_fallback(representations, |text| {
            clipboard.write_text(text)
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fakes::{
            FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory,
            FakeMacClipboard, FakeThumbnail,
        };
        use crate::macos::{MacTextCapture, MacTextClipboardAdapter};
        use crate::{ApplicationService, ThumbnailCache};

        /// 校验显式执行的真实 NSPasteboard 用例具备系统能力
        ///
        /// @param available 当前会话能否访问真实 NSPasteboard
        /// @throws Panic 不具备真实能力时直接失败
        fn require_real_native_pasteboard(available: bool) {
            assert!(
                available,
                "真实 NSPasteboard 用例被显式执行，但当前会话无法访问 NSPasteboard。请在已登录的交互式 macOS 桌面会话中运行"
            );
        }

        /// 缺少真实 NSPasteboard 时，显式用例的强制校验必须失败
        #[test]
        #[should_panic(expected = "无法访问 NSPasteboard")]
        fn explicit_native_pasteboard_test_fails_when_capability_is_missing() {
            require_real_native_pasteboard(false);
        }

        /// 真实 NSPasteboard 可用时，显式用例的强制校验应通过
        #[test]
        fn explicit_native_pasteboard_test_accepts_available_capability() {
            require_real_native_pasteboard(true);
        }

        /// 纯文本类型声明判断应覆盖新旧 UTI 与旧式类型名
        #[test]
        fn plain_text_declaration_covers_modern_and_legacy_types() {
            assert!(declares_plain_text(&["public.utf8-plain-text".into()]));
            assert!(declares_plain_text(&["NSStringPboardType".into()]));
            assert!(!declares_plain_text(&["public.url".into()]));
        }

        /// 只声明 UTF-16 或旧式类型时，纯文本读取仍应取到内容
        #[test]
        fn plain_text_reader_falls_back_to_declared_non_utf8_types() {
            let utf16_types = [
                "public.utf16-plain-text".to_string(),
                "public.utf16-external-plain-text".to_string(),
            ];
            let value = read_plain_text_with(&utf16_types, |name| {
                (name == "public.utf16-plain-text").then(|| "来自 UTF-16 的文本".to_string())
            });
            assert_eq!(value.as_deref(), Some("来自 UTF-16 的文本"));

            let legacy_types = ["NSStringPboardType".to_string()];
            let value = read_plain_text_with(&legacy_types, |name| {
                (name == "NSStringPboardType").then(|| "旧式粘贴板文本".to_string())
            });
            assert_eq!(value.as_deref(), Some("旧式粘贴板文本"));
        }

        /// 声明类型为空字符串或未声明时不应返回内容，以便继续尝试后续类型
        #[test]
        fn plain_text_reader_skips_empty_values_and_undeclared_types() {
            let types = ["public.utf8-plain-text".to_string()];
            let value = read_plain_text_with(&types, |_| Some(String::new()));
            assert_eq!(value, None);

            // 只声明 URL 等非纯文本类型时，候选类型一个都不匹配，读取闭包不应被调用
            let non_text_types = ["public.url".to_string()];
            let value = read_plain_text_with(&non_text_types, |_| {
                panic!("未声明且不在候选内的类型不应被读取")
            });
            assert_eq!(value, None);
        }

        /// 受支持类型判定应覆盖文本、富文本、图片、文件与 URL
        #[test]
        fn supported_representation_declaration_covers_all_supported_families() {
            for name in [
                "public.utf8-plain-text",
                "NSStringPboardType",
                "public.html",
                "public.rtf",
                "public.png",
                "public.tiff",
                "public.file-url",
                "public.url",
                "NSFilenamesPboardType",
            ] {
                assert!(
                    declares_supported_representation(&[name.into()]),
                    "{name} 应被视为受支持类型"
                );
            }
        }

        /// 只声明私有类型时不应被视为受支持，常驻监听据此跳过重复读取
        #[test]
        fn unsupported_only_declaration_is_not_treated_as_supported() {
            assert!(!declares_supported_representation(&[
                "com.example.private-swatch".into(),
                "org.example.custom-blob".into(),
            ]));
            assert!(!declares_supported_representation(&[]));
        }

        /// MIME 类型应映射到标准 NSPasteboard UTI
        #[test]
        fn pasteboard_uti_mapping_uses_standard_names() {
            assert_eq!(pasteboard_uti_for_mime("image/png"), "public.png");
            assert_eq!(pasteboard_uti_for_mime("image/tiff"), "public.tiff");
            assert_eq!(pasteboard_uti_for_mime("text/rtf"), "public.rtf");
            assert_eq!(
                pasteboard_uti_for_mime("application/x-custom"),
                "application/x-custom"
            );
        }

        /// 读取器必须收集每个独立 item 中的 PNG 表示
        #[test]
        fn native_pasteboard_reader_collects_two_png_items() {
            let first_png = vec![0x89, b'P', b'N', b'G', 1];
            let second_png = vec![0x89, b'P', b'N', b'G', 2];
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.png".into()],
                |_| None,
                |name| (name == "public.png").then(|| first_png.clone()),
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );
            append_representations_from_pasteboard_item(
                &["public.png".into()],
                |_| None,
                |name| (name == "public.png").then(|| second_png.clone()),
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );

            assert_eq!(
                values,
                vec![
                    ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: first_png,
                    },
                    ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: second_png,
                    },
                ]
            );
        }

        /// 读取器必须收集每个独立 item 中的 RTF 表示
        #[test]
        fn native_pasteboard_reader_collects_two_rtf_items() {
            let first_rtf = br"{\rtf1 first}".to_vec();
            let second_rtf = br"{\rtf1 second}".to_vec();
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.rtf".into()],
                |_| None,
                |name| (name == "public.rtf").then(|| first_rtf.clone()),
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );
            append_representations_from_pasteboard_item(
                &["public.rtf".into()],
                |_| None,
                |name| (name == "public.rtf").then(|| second_rtf.clone()),
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );

            assert_eq!(
                values,
                vec![
                    ClipboardRepresentation::RichText {
                        mime_type: "text/rtf".into(),
                        data: first_rtf,
                    },
                    ClipboardRepresentation::RichText {
                        mime_type: "text/rtf".into(),
                        data: second_rtf,
                    },
                ]
            );
        }

        /// 同一 item 的 HTML 与纯文本组合必须完整保留
        #[test]
        fn native_pasteboard_reader_keeps_html_and_plain_text_combination() {
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.utf8-plain-text".into(), "public.html".into()],
                |name| match name {
                    "public.utf8-plain-text" => Some("回退文本".into()),
                    "public.html" => Some("<strong>富文本</strong>".into()),
                    _ => None,
                },
                |_| None,
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );

            assert_eq!(
                values,
                vec![
                    ClipboardRepresentation::PlainText("回退文本".into()),
                    ClipboardRepresentation::Html("<strong>富文本</strong>".into()),
                ]
            );
        }

        /// 同一图片 item 的 PNG 与 TIFF 替代表示必须全部保留
        #[test]
        fn native_pasteboard_reader_keeps_png_and_tiff_combination() {
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.png".into(), "public.tiff".into()],
                |_| None,
                |name| match name {
                    "public.png" => Some(vec![1, 2]),
                    "public.tiff" => Some(vec![3, 4]),
                    _ => None,
                },
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );

            assert_eq!(
                values,
                vec![
                    ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: vec![1, 2],
                    },
                    ClipboardRepresentation::Image {
                        mime_type: "image/tiff".into(),
                        data: vec![3, 4],
                    },
                ]
            );
        }

        /// 两个 PNG 必须分配到两个可恢复的写回 item 分组
        #[test]
        fn native_pasteboard_writer_allocates_two_png_groups() {
            let first = ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1],
            };
            let second = ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![2],
            };
            let representations = ClipboardRepresentations::new([first.clone(), second.clone()]);

            let groups = native_pasteboard_item_groups(&representations);

            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0], vec![&first]);
            assert_eq!(groups[1], vec![&second]);
        }

        /// 两个 RTF 必须独立分配，同时首个 item 保留纯文本回退
        #[test]
        fn native_pasteboard_writer_allocates_two_rtf_groups_with_plain_fallback() {
            let plain = ClipboardRepresentation::PlainText("回退文本".into());
            let first = ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1 first}".to_vec(),
            };
            let second = ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1 second}".to_vec(),
            };
            let representations =
                ClipboardRepresentations::new([plain.clone(), first.clone(), second.clone()]);

            let groups = native_pasteboard_item_groups(&representations);

            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0], vec![&plain, &first]);
            assert_eq!(groups[1], vec![&second]);
        }

        /// HTML 与纯文本必须留在同一个写回 item 中
        #[test]
        fn native_pasteboard_writer_keeps_html_and_plain_text_combination() {
            let plain = ClipboardRepresentation::PlainText("回退文本".into());
            let html = ClipboardRepresentation::Html("<strong>富文本</strong>".into());
            let representations = ClipboardRepresentations::new([plain.clone(), html.clone()]);

            let groups = native_pasteboard_item_groups(&representations);

            assert_eq!(groups, vec![vec![&plain, &html]]);
        }

        /// 独立的 PNG 与 RTF 不得因序号相同被误合并到同一 item
        #[test]
        fn native_pasteboard_writer_keeps_independent_png_and_rtf_groups_separate() {
            let first_png = ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1],
            };
            let second_png = ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![2],
            };
            let first_rtf = ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1 first}".to_vec(),
            };
            let second_rtf = ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1 second}".to_vec(),
            };
            let representations = ClipboardRepresentations::new([
                first_png.clone(),
                second_png.clone(),
                first_rtf.clone(),
                second_rtf.clone(),
            ]);

            let groups = native_pasteboard_item_groups(&representations);

            assert_eq!(
                groups,
                vec![
                    vec![&first_png],
                    vec![&second_png],
                    vec![&first_rtf],
                    vec![&second_rtf],
                ]
            );
        }

        /// 同一图片的 PNG 与 TIFF 替代表示必须保留在同一 item
        #[test]
        fn native_pasteboard_writer_keeps_png_and_tiff_combination() {
            let png = ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1],
            };
            let tiff = ClipboardRepresentation::Image {
                mime_type: "image/tiff".into(),
                data: vec![2],
            };
            let representations = ClipboardRepresentations::new([png.clone(), tiff.clone()]);

            let groups = native_pasteboard_item_groups(&representations);

            assert_eq!(groups, vec![vec![&png, &tiff]]);
        }

        /// 读取器必须从不同 item 收集 TIFF、文件和 URI 表示
        #[test]
        fn native_pasteboard_reader_collects_tiff_file_and_uri_items() {
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.tiff".into()],
                |_| None,
                |name| (name == "public.tiff").then(|| vec![1, 2, 3]),
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );
            append_representations_from_pasteboard_item(
                &["public.file-url".into()],
                |name| (name == "public.file-url").then(|| "file:///etc/hosts".into()),
                |_| None,
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );
            append_representations_from_pasteboard_item(
                &["public.url".into()],
                |name| (name == "public.url").then(|| "https://example.com/page".into()),
                |_| None,
                &mut values,
                &mut has_file,
                &RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES)),
            );

            assert!(has_file);
            assert_eq!(
                values,
                vec![
                    ClipboardRepresentation::Image {
                        mime_type: "image/tiff".into(),
                        data: vec![1, 2, 3],
                    },
                    ClipboardRepresentation::File {
                        name: "hosts".into(),
                        mime_type: None,
                        uri: "file:///etc/hosts".into(),
                    },
                    ClipboardRepresentation::Uri {
                        uri: "https://example.com/page".into(),
                    },
                ]
            );
        }

        /// 读取器必须为独立 PNG item 与 TIFF item 记录不同分组并按分组写回
        #[test]
        fn native_pasteboard_reader_and_writer_preserve_png_only_and_tiff_only_items() {
            let item_types = vec![
                vec!["public.png".to_string()],
                vec!["public.tiff".to_string()],
            ];
            let mut values = Vec::new();
            let mut group_ids = Vec::new();
            let mut next_group = 0usize;
            let mut has_file = false;
            let budget = RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES));
            let mut collection = PasteboardRepresentationCollection {
                values: &mut values,
                group_ids: &mut group_ids,
                next_group: &mut next_group,
                has_file: &mut has_file,
                budget: &budget,
            };
            collect_pasteboard_item_representations(
                &item_types,
                |_, _| None,
                |item_index, name| match (item_index, name) {
                    (0, "public.png") => Some(vec![1, 2]),
                    (1, "public.tiff") => Some(vec![3, 4]),
                    _ => None,
                },
                &mut collection,
            );
            let representations = ClipboardRepresentations::from_group_ids(values, group_ids);

            assert_eq!(representations.groups().len(), 2);
            let groups = native_pasteboard_item_groups(&representations);
            assert_eq!(groups.len(), 2);
            assert_eq!(
                groups[0],
                vec![&ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2],
                }]
            );
            assert_eq!(
                groups[1],
                vec![&ClipboardRepresentation::Image {
                    mime_type: "image/tiff".into(),
                    data: vec![3, 4],
                }]
            );
        }

        /// 读取器必须为独立 HTML item 与 RTF item 记录不同分组并按分组写回
        #[test]
        fn native_pasteboard_reader_and_writer_preserve_independent_html_and_rtf_items() {
            let item_types = vec![
                vec!["public.html".to_string()],
                vec!["public.rtf".to_string()],
            ];
            let mut values = Vec::new();
            let mut group_ids = Vec::new();
            let mut next_group = 0usize;
            let mut has_file = false;
            let budget = RefCell::new(NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES));
            let mut collection = PasteboardRepresentationCollection {
                values: &mut values,
                group_ids: &mut group_ids,
                next_group: &mut next_group,
                has_file: &mut has_file,
                budget: &budget,
            };
            collect_pasteboard_item_representations(
                &item_types,
                |item_index, name| match (item_index, name) {
                    (0, "public.html") => Some("<p>html item</p>".into()),
                    _ => None,
                },
                |item_index, name| match (item_index, name) {
                    (1, "public.rtf") => Some(br"{\rtf1 rtf item}".to_vec()),
                    _ => None,
                },
                &mut collection,
            );
            let representations = ClipboardRepresentations::from_group_ids(values, group_ids);

            assert_eq!(representations.groups().len(), 2);
            let groups = native_pasteboard_item_groups(&representations);
            assert_eq!(groups.len(), 2);
            assert_eq!(
                groups[0],
                vec![&ClipboardRepresentation::Html("<p>html item</p>".into())]
            );
            assert_eq!(
                groups[1],
                vec![&ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: br"{\rtf1 rtf item}".to_vec(),
                }]
            );
        }

        /// 命令回退只采信纯文本，不应把 pbpaste 的文本字节误标为富表示
        #[test]
        fn command_fallback_only_collects_plain_text() {
            let representations =
                collect_mac_representations(|| Ok("plain".into()), || Ok(String::new())).unwrap();

            assert!(matches!(
                representations.as_slice(),
                [ClipboardRepresentation::PlainText(text)] if text == "plain"
            ));
        }

        /// 命令回退没有任何纯文本或文件路径时应返回底层读取错误
        #[test]
        fn command_fallback_reports_plain_text_error_when_empty() {
            let error = collect_mac_representations(
                || {
                    Err(PortError::new(
                        "clipboard_read_failed",
                        "pbpaste has no text",
                    ))
                },
                || Ok(String::new()),
            )
            .unwrap_err();

            assert_eq!(error.code, "clipboard_read_failed");
            assert_eq!(error.message, "pbpaste has no text");
        }

        /// 模拟文件列表命令应生成可搜索的文件表示
        #[test]
        fn file_list_command_output_adds_file_representation() {
            let representations = collect_mac_representations(
                || Ok("README.md".into()),
                || Ok("/tmp/Release Notes.pdf\n".into()),
            )
            .unwrap();

            assert!(representations.iter().any(|value| matches!(
                value,
                ClipboardRepresentation::File {
                    name,
                    mime_type: Some(mime_type),
                    ..
                } if name == "Release Notes.pdf" && mime_type == "application/pdf"
            )));
        }

        /// 表示集合中二进制变化时应生成不同变化令牌
        #[test]
        fn representation_sequence_includes_binary_data() {
            let first = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 3],
                },
            ]);
            let second = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 4],
                },
            ]);
            assert_ne!(
                representation_sequence(&first),
                representation_sequence(&second)
            );
        }

        /// 测试用可编排快照来源
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-24
        struct ScriptedSnapshotSource {
            /// 当前粘贴板变化计数
            change_count: u64,
            /// 下次读取敏感状态时模拟发生的新变化计数
            change_during_sensitive_read: Option<u64>,
            /// 依次返回的内容表示与敏感状态
            contents: std::collections::VecDeque<SnapshotContentRead>,
            /// 依次返回的来源应用
            source_apps: std::collections::VecDeque<Option<SourceApp>>,
        }

        impl PasteboardSnapshotSource for ScriptedSnapshotSource {
            fn change_count(&mut self) -> Result<u64, PortError> {
                Ok(self.change_count)
            }

            fn read_snapshot_content(&mut self) -> Result<SnapshotContentRead, PortError> {
                let content = self
                    .contents
                    .pop_front()
                    .expect("测试必须预先编排内容表示与敏感状态");
                if let Some(next_change_count) = self.change_during_sensitive_read.take() {
                    self.change_count = next_change_count;
                }
                Ok(content)
            }

            fn read_source_app(&mut self) -> Option<SourceApp> {
                self.source_apps
                    .pop_front()
                    .expect("测试必须预先编排来源应用")
            }
        }

        /// 内容读取与敏感标记读取之间发生新写入时，旧快照必须整体丢弃并重试
        #[test]
        fn concurrent_change_discards_old_content_and_sensitive_state_mix() {
            let source = ScriptedSnapshotSource {
                change_count: 7,
                change_during_sensitive_read: Some(8),
                contents: std::collections::VecDeque::from([
                    SnapshotContentRead::Available {
                        representations: ClipboardRepresentations::from_plain_text(
                            "旧内容-不应进入快照",
                        ),
                        sensitive: SensitiveState::Normal,
                    },
                    SnapshotContentRead::Available {
                        representations: ClipboardRepresentations::from_plain_text("新内容"),
                        sensitive: SensitiveState::Excluded,
                    },
                ]),
                source_apps: std::collections::VecDeque::from([None, None]),
            };
            let mut source = source;
            let mut last_change_count = 6;

            let first =
                poll_change_with_source(&mut source, &mut last_change_count, Duration::ZERO)
                    .unwrap();
            assert!(first.is_none(), "竞态快照必须被丢弃");
            assert_eq!(last_change_count, 6, "丢弃快照不得推进变化令牌");

            let accepted =
                poll_change_with_source(&mut source, &mut last_change_count, Duration::ZERO)
                    .unwrap()
                    .expect("重试后应得到稳定的新快照");
            assert_eq!(accepted.change_count, 8);
            assert_eq!(accepted.plain_text(), Some("新内容"));
            assert_eq!(accepted.sensitive, SensitiveState::Excluded);
            assert_eq!(last_change_count, 8);
        }

        /// 纯图片快照应保留全部图片表示并在敏感状态下跳过缩略图派生
        #[test]
        fn image_only_snapshot_preserves_images_and_skips_sensitive_thumbnail() {
            let encode = |format| {
                let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([12, 34, 56, 255]));
                let mut bytes = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba8(image)
                    .write_to(&mut bytes, format)
                    .expect("编码测试图片不应失败");
                bytes.into_inner()
            };
            let png = encode(image::ImageFormat::Png);
            let tiff = encode(image::ImageFormat::Tiff);
            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: png,
                },
                ClipboardRepresentation::Image {
                    mime_type: "image/tiff".into(),
                    data: tiff,
                },
            ]);
            let source_app = SourceApp {
                process_name: "com.apple.Preview".into(),
                display_name: Some("Preview".into()),
            };

            let mut normal_source = ScriptedSnapshotSource {
                change_count: 41,
                change_during_sensitive_read: None,
                contents: std::collections::VecDeque::from([SnapshotContentRead::Available {
                    representations: representations.clone(),
                    sensitive: SensitiveState::Normal,
                }]),
                source_apps: std::collections::VecDeque::from([Some(source_app.clone())]),
            };
            let mut last_change_count = 40;
            let normal_snapshot =
                poll_change_with_source(&mut normal_source, &mut last_change_count, Duration::ZERO)
                    .unwrap()
                    .expect("纯图片新变化不应因缺少纯文本被丢弃");
            assert_eq!(last_change_count, 41);
            assert_eq!(normal_snapshot.change_count, 41);
            assert!(normal_snapshot.plain_text().is_none());
            assert_eq!(normal_snapshot.representations, representations);
            assert_eq!(normal_snapshot.source_app, Some(source_app.clone()));
            assert_eq!(normal_snapshot.sensitive, SensitiveState::Normal);

            let mut adapter = MacTextClipboardAdapter::new(
                FakeMacClipboard::default().push_change(normal_snapshot.clone()),
            );
            assert_eq!(
                adapter.poll_change().unwrap(),
                Some(normal_snapshot.clone())
            );

            let mut capture =
                MacTextCapture::new(FakeMacClipboard::default().push_change(normal_snapshot));
            let normal_observation = capture
                .next_observation()
                .unwrap()
                .expect("仅含图片表示的快照应生成观察结果");
            assert_eq!(capture.last_change_count(), Some(41));
            assert_eq!(normal_observation.plain_text(), "");
            assert_eq!(normal_observation.representations, representations);
            assert_eq!(normal_observation.source_app, Some(source_app.clone()));
            assert_eq!(normal_observation.sensitive, SensitiveState::Normal);
            assert!(ThumbnailCache::key(&normal_observation).is_some());

            let normal_thumbnail = FakeThumbnail::default();
            let mut service = ApplicationService::new(
                FakeHistory::default(),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            )
            .with_thumbnail(normal_thumbnail.clone());
            assert!(
                !service.capture(normal_observation).is_empty(),
                "普通纯图片不应因缺少纯文本而被应用服务丢弃"
            );
            assert_eq!(
                normal_thumbnail.observations.lock().unwrap().len(),
                1,
                "普通图片应正常进入缩略图端口"
            );

            let mut sensitive_source = ScriptedSnapshotSource {
                change_count: 42,
                change_during_sensitive_read: None,
                contents: std::collections::VecDeque::from([SnapshotContentRead::Available {
                    representations: representations.clone(),
                    sensitive: SensitiveState::Excluded,
                }]),
                source_apps: std::collections::VecDeque::from([Some(source_app.clone())]),
            };
            let sensitive_snapshot = poll_change_with_source(
                &mut sensitive_source,
                &mut last_change_count,
                Duration::ZERO,
            )
            .unwrap()
            .expect("敏感纯图片新变化不应被丢弃");
            assert_eq!(last_change_count, 42);
            assert!(sensitive_snapshot.plain_text().is_none());
            assert_eq!(sensitive_snapshot.representations, representations);
            assert_eq!(sensitive_snapshot.source_app, Some(source_app));
            assert_eq!(sensitive_snapshot.sensitive, SensitiveState::Excluded);

            let mut sensitive_capture =
                MacTextCapture::new(FakeMacClipboard::default().push_change(sensitive_snapshot));
            let sensitive_observation = sensitive_capture
                .next_observation()
                .unwrap()
                .expect("敏感纯图片快照应保留到观察层");
            assert_eq!(sensitive_capture.last_change_count(), Some(42));
            assert_eq!(sensitive_observation.representations, representations);
            assert_eq!(sensitive_observation.sensitive, SensitiveState::Excluded);
            assert!(ThumbnailCache::key(&sensitive_observation).is_some());

            let sensitive_thumbnail = FakeThumbnail::default();
            let mut sensitive_service = ApplicationService::new(
                FakeHistory::default(),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            )
            .with_thumbnail(sensitive_thumbnail.clone());
            assert!(sensitive_service.capture(sensitive_observation).is_empty());
            assert!(
                sensitive_thumbnail.observations.lock().unwrap().is_empty(),
                "敏感图片不得调度缩略图生成"
            );
        }

        /// 历史开关标记存在但读取不到值时必须保守排除
        #[test]
        fn declared_history_marker_with_unreadable_value_is_excluded() {
            assert_eq!(
                classify_history_marker(true, None, None),
                HistoryMarkerDecision::Excluded
            );
            assert_eq!(
                classify_history_marker(true, Some(&[0]), Some("1")),
                HistoryMarkerDecision::Excluded
            );
            assert_eq!(
                classify_history_marker(true, Some(&[1]), Some("1")),
                HistoryMarkerDecision::Allowed
            );
            assert_eq!(
                classify_history_marker(false, None, None),
                HistoryMarkerDecision::Absent
            );
        }

        /// 粘贴板或 item 未声明历史开关标记时不得读取其值
        #[test]
        fn undeclared_history_marker_skips_value_readers() {
            let types = vec!["public.utf8-plain-text".to_string()];
            for marker in [
                "org.nspasteboard.canIncludeInClipboardHistory",
                "CanIncludeInClipboardHistory",
            ] {
                let reads = std::cell::Cell::new(0);
                let decision = declared_history_marker_decision(
                    &types,
                    marker,
                    || {
                        reads.set(reads.get() + 1);
                        Ok(Some(vec![0]))
                    },
                    || {
                        reads.set(reads.get() + 1);
                        Ok(Some("0".to_string()))
                    },
                );

                assert_eq!(decision, HistoryMarkerDecision::Absent);
                assert_eq!(reads.get(), 0, "未声明 {marker} 时不得调用粘贴板读取闭包");
            }
        }

        /// 声明历史开关标记后仍应按原始数据和文本值判定是否允许进入历史
        #[test]
        fn declared_history_marker_preserves_value_classification() {
            let cases = [
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    Some(&[0u8][..]),
                    Some("0"),
                    HistoryMarkerDecision::Excluded,
                ),
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    Some(&[1u8][..]),
                    Some("1"),
                    HistoryMarkerDecision::Allowed,
                ),
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    None,
                    Some("false"),
                    HistoryMarkerDecision::Excluded,
                ),
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    None,
                    Some("true"),
                    HistoryMarkerDecision::Allowed,
                ),
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    None,
                    None,
                    HistoryMarkerDecision::Excluded,
                ),
                (
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    Some(&[2u8][..]),
                    None,
                    HistoryMarkerDecision::Excluded,
                ),
                (
                    "ORG.NSPASTEBOARD.CANINCLUDEINCLIPBOARDHISTORY",
                    "org.nspasteboard.canIncludeInClipboardHistory",
                    Some(&[1u8][..]),
                    None,
                    HistoryMarkerDecision::Allowed,
                ),
                (
                    "CanIncludeInClipboardHistory",
                    "CanIncludeInClipboardHistory",
                    Some(&[0u8][..]),
                    None,
                    HistoryMarkerDecision::Excluded,
                ),
            ];

            for (declared_type, marker, data, text, expected) in cases {
                let types = vec![declared_type.to_string()];
                let reads = std::cell::Cell::new(0);
                let decision = declared_history_marker_decision(
                    &types,
                    marker,
                    || {
                        reads.set(reads.get() + 1);
                        Ok(data.map(<[u8]>::to_vec))
                    },
                    || {
                        reads.set(reads.get() + 1);
                        Ok(text.map(str::to_owned))
                    },
                );

                assert_eq!(
                    decision, expected,
                    "声明 {declared_type} 且值 data={data:?} text={text:?} 时判定错误"
                );
                assert!(
                    reads.get() > 0,
                    "声明 {declared_type} 后应调用读取闭包获取标记值"
                );
            }
        }

        /// 敏感状态探测发生异常时也必须排除内容
        #[test]
        fn sensitivity_probe_panic_is_excluded() {
            assert_eq!(
                sensitive_state_guarded(|| panic!("模拟标记读取失败")),
                SensitiveState::Excluded
            );
        }

        /// AppKit 不可用时敏感探针必须失败关闭且不得继续假设内容正常
        #[test]
        fn appkit_unavailable_sensitive_probe_fails_closed() {
            let native_probe_called = std::cell::Cell::new(false);

            let fallback_state = sensitive_state_for_native_pasteboard(false, || {
                native_probe_called.set(true);
                SensitiveState::Normal
            });
            assert_eq!(fallback_state, SensitiveState::Excluded);
            assert!(
                !native_probe_called.get(),
                "AppKit 不可用时不应调用依赖 NSPasteboard 的敏感探针"
            );

            assert_eq!(
                sensitive_state_for_native_pasteboard(true, || SensitiveState::Normal),
                SensitiveState::Normal
            );
            assert_eq!(
                sensitive_state_for_native_pasteboard(true, || SensitiveState::Excluded),
                SensitiveState::Excluded
            );
        }

        /// AppKit 不可用时能力状态应说明敏感声明无法安全读取并保留命令写回语义
        #[test]
        fn appkit_unavailable_clipboard_status_reports_safe_capture_limitation() {
            assert_eq!(
                clipboard_capability_from_probes(true, false),
                CapabilityStatus::Available
            );
            assert_eq!(
                clipboard_capability_from_probes(true, true),
                CapabilityStatus::Available
            );
            assert_eq!(
                clipboard_capability_from_probes(false, true),
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosPasteboardFallbackPlainTextOnly,
                }
            );
            assert_eq!(
                clipboard_capability_from_probes(false, false),
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosNoClipboardBoundary,
                }
            );
        }

        /// 能力探测必须彼此独立，不能由 System Events 成功推导当前进程授权
        #[test]
        fn capability_probes_do_not_infer_accessibility_from_other_capabilities() {
            let without_ax_probe =
                mac_capabilities_from_probes(CapabilityStatus::Available, None, true, true, true);
            assert_eq!(without_ax_probe.clipboard, CapabilityStatus::Available);
            assert!(matches!(
                without_ax_probe.accessibility,
                CapabilityStatus::Unavailable { .. }
            ));
            assert!(matches!(
                without_ax_probe.auto_paste,
                CapabilityStatus::Unavailable { .. }
            ));
            assert_eq!(without_ax_probe.source_app, CapabilityStatus::Available);

            let trusted = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                true,
                true,
                false,
            );
            assert_eq!(trusted.accessibility, CapabilityStatus::Available);
            assert_eq!(trusted.auto_paste, CapabilityStatus::Available);
            assert!(matches!(
                trusted.source_app,
                CapabilityStatus::Unavailable { .. }
            ));

            let missing_osascript = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                false,
                false,
                true,
            );
            assert_eq!(missing_osascript.accessibility, CapabilityStatus::Available);
            assert!(matches!(
                missing_osascript.auto_paste,
                CapabilityStatus::Unavailable { .. }
            ));
            assert_eq!(missing_osascript.source_app, CapabilityStatus::Available);

            let missing_system_events = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                true,
                false,
                true,
            );
            assert_eq!(
                missing_system_events.accessibility,
                CapabilityStatus::Available
            );
            assert!(matches!(
                missing_system_events.auto_paste,
                CapabilityStatus::Unavailable { .. }
            ));
            assert_eq!(
                missing_system_events.source_app,
                CapabilityStatus::Available
            );
        }

        /// Accessibility、osascript 与 System Events Automation 应独立映射到各项能力
        #[test]
        fn capability_matrix_separates_accessibility_automation_and_foreground_window() {
            let trusted = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                true,
                true,
                true,
            );
            assert_eq!(trusted.accessibility, CapabilityStatus::Available);
            assert_eq!(trusted.auto_paste, CapabilityStatus::Available);
            assert_eq!(trusted.foreground_window, CapabilityStatus::Available);
            assert_eq!(trusted.source_app, CapabilityStatus::Available);

            let automation_without_accessibility = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(false),
                true,
                true,
                true,
            );
            assert_eq!(
                automation_without_accessibility.clipboard,
                CapabilityStatus::Available
            );
            assert_eq!(
                automation_without_accessibility.accessibility,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                }
            );
            assert_eq!(
                automation_without_accessibility.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
                }
            );
            assert_eq!(
                automation_without_accessibility.foreground_window,
                CapabilityStatus::Available
            );
            assert_eq!(
                automation_without_accessibility.source_app,
                CapabilityStatus::Available
            );

            let automation_with_unknown_accessibility =
                mac_capabilities_from_probes(CapabilityStatus::Available, None, true, true, true);
            assert!(matches!(
                automation_with_unknown_accessibility.accessibility,
                CapabilityStatus::Unavailable { .. }
            ));
            assert!(matches!(
                automation_with_unknown_accessibility.auto_paste,
                CapabilityStatus::Unavailable { .. }
            ));
            assert_eq!(
                automation_with_unknown_accessibility.foreground_window,
                CapabilityStatus::Available
            );

            let missing_automation = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                true,
                false,
                true,
            );
            assert_eq!(
                missing_automation.accessibility,
                CapabilityStatus::Available
            );
            assert_eq!(
                missing_automation.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable,
                }
            );
            assert_eq!(
                missing_automation.foreground_window,
                CapabilityStatus::Available
            );
            assert_eq!(missing_automation.clipboard, CapabilityStatus::Available);
            assert_eq!(missing_automation.source_app, CapabilityStatus::Available);

            let missing_osascript = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                false,
                true,
                true,
            );
            assert_eq!(missing_osascript.accessibility, CapabilityStatus::Available);
            assert_eq!(
                missing_osascript.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteOsascriptUnavailable,
                }
            );
            assert_eq!(
                missing_osascript.foreground_window,
                CapabilityStatus::Available
            );
            assert_eq!(missing_osascript.clipboard, CapabilityStatus::Available);
            assert_eq!(missing_osascript.source_app, CapabilityStatus::Available);

            let only_source_app_unavailable = mac_capabilities_from_probes(
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosPasteboardUnavailable,
                },
                Some(true),
                true,
                true,
                false,
            );
            assert_eq!(
                only_source_app_unavailable.clipboard,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosPasteboardUnavailable,
                }
            );
            assert_eq!(
                only_source_app_unavailable.accessibility,
                CapabilityStatus::Available
            );
            assert_eq!(
                only_source_app_unavailable.auto_paste,
                CapabilityStatus::Available
            );
            assert_eq!(
                only_source_app_unavailable.foreground_window,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
                }
            );
            assert_eq!(
                only_source_app_unavailable.source_app,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
                }
            );
        }

        /// helper 报告的剪切板与来源应用不可用时，宿主能力组合不得伪装为可用
        #[test]
        fn helper_unavailable_capabilities_preserve_unavailable_reasons() {
            let capabilities = mac_host_capabilities_from_parts(
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosClipboardUnavailable,
                },
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
                },
                Some(true),
                true,
                true,
            );

            assert_eq!(
                capabilities.clipboard,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosClipboardUnavailable,
                }
            );
            assert_eq!(
                capabilities.source_app,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
                }
            );
            assert_eq!(
                capabilities.foreground_window,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
                }
            );
            assert_eq!(capabilities.accessibility, CapabilityStatus::Available);
            assert_eq!(capabilities.auto_paste, CapabilityStatus::Available);
        }

        /// helper 可用状态与宿主权限组合时各自独立，且前台窗口跟随来源应用状态
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-29
        #[test]
        fn helper_capabilities_combine_with_host_permissions_independently() {
            let capabilities = mac_host_capabilities_from_parts(
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosClipboardHelperTimedOut,
                },
                CapabilityStatus::Available,
                Some(false),
                true,
                false,
            );

            assert_eq!(
                capabilities.clipboard,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosClipboardHelperTimedOut,
                }
            );
            assert_eq!(capabilities.source_app, CapabilityStatus::Available);
            assert_eq!(capabilities.foreground_window, CapabilityStatus::Available);
            assert_eq!(
                capabilities.accessibility,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                }
            );
            assert_eq!(
                capabilities.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
                }
            );
        }

        /// Accessibility 探测结果为 true、false 或不可探测时应映射到不同的能力状态
        #[test]
        fn accessibility_probe_values_map_to_independent_capabilities() {
            let trusted = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(true),
                true,
                true,
                true,
            );
            assert_eq!(trusted.clipboard, CapabilityStatus::Available);
            assert_eq!(trusted.accessibility, CapabilityStatus::Available);
            assert_eq!(trusted.auto_paste, CapabilityStatus::Available);
            assert_eq!(trusted.source_app, CapabilityStatus::Available);

            let denied = mac_capabilities_from_probes(
                CapabilityStatus::Available,
                Some(false),
                true,
                true,
                true,
            );
            assert_eq!(denied.clipboard, CapabilityStatus::Available);
            assert_eq!(
                denied.accessibility,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                }
            );
            assert_eq!(
                denied.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
                }
            );
            assert_eq!(denied.source_app, CapabilityStatus::Available);

            let unknown =
                mac_capabilities_from_probes(CapabilityStatus::Available, None, true, true, true);
            assert_eq!(unknown.clipboard, CapabilityStatus::Available);
            assert_eq!(
                unknown.accessibility,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityUnverifiable,
                }
            );
            assert_eq!(
                unknown.auto_paste,
                CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
                }
            );
            assert_eq!(unknown.source_app, CapabilityStatus::Available);
        }

        /// 真实系统探测必须返回当前进程的具体授权状态，不得因硬编码缺失而永远不可用
        #[test]
        fn accessibility_probe_returns_concrete_trust_state_without_panicking() {
            let trusted = probe_accessibility_trust();

            assert!(
                trusted.is_some(),
                "macOS 上不得把 Accessibility 授权硬编码为未知"
            );
        }
    }

    /// 捕获阶段得到的精确窗口状态
    ///
    /// 明确区分可降级的 Accessibility 不可用与必须失败关闭的运行时失败，避免把系统错误
    /// 压平成应用级回退
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum WindowCaptureState {
        /// 尚未捕获，或捕获阶段明确确认 Accessibility 不可用
        #[default]
        Unavailable,
        /// 已捕获精确窗口令牌，恢复必须精确成功
        Captured(AxWindowToken),
        /// 捕获阶段发生无效 PID、非主线程或运行时 AX 错误
        Failed,
    }

    /// 将 Accessibility 捕获结果转换为应用层窗口状态
    ///
    /// @param outcome 安全包装层返回的捕获结果
    /// @return 只有明确不可用才允许降级，其余失败保持失败关闭状态
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    fn window_capture_state_from_outcome(outcome: AxCaptureOutcome) -> WindowCaptureState {
        match outcome {
            AxCaptureOutcome::Captured(token) => WindowCaptureState::Captured(token),
            AxCaptureOutcome::Unavailable(_) => WindowCaptureState::Unavailable,
            AxCaptureOutcome::Failed(_) => WindowCaptureState::Failed,
        }
    }

    /// 激活等待期间有限的 macOS 应用操作抽象
    ///
    /// 真实实现委托 AppKit，测试实现可确定性推进激活状态与时间；该抽象不驱动 RunLoop，
    /// 防止在 GPUI 更新闭包中嵌套驱动主事件循环
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    trait MacForegroundActivation {
        /// 判断原前台应用是否已退出
        ///
        /// @return 已退出时返回 `true`
        fn is_terminated(&mut self) -> bool;

        /// 判断原前台应用当前是否隐藏
        ///
        /// @return 处于隐藏状态时返回 `true`
        fn is_hidden(&mut self) -> bool;

        /// 判断原前台应用当前是否处于激活状态
        ///
        /// @return 系统报告应用已激活时返回 `true`
        fn is_active(&mut self) -> bool;

        /// 请求取消隐藏原前台应用
        ///
        /// @return 请求成功时返回 `true`
        fn unhide(&mut self) -> bool;

        /// 请求激活原前台应用
        ///
        /// @return 激活请求被接受时返回 `true`，仅表示请求已提交而非最终激活成功
        fn activate(&mut self) -> bool;

        /// 在主线程恢复已捕获的精确窗口并读回验证
        ///
        /// @param token 已捕获的整数窗口令牌
        /// @return 窗口抬升、主窗口/焦点设置与读回验证成功时返回 `Ok(())`
        /// @throws AxError 窗口失效或动作/读回失败时返回
        fn restore_window(&mut self, token: &AxWindowToken) -> Result<(), AxError>;

        /// 返回单调时钟当前时间，供有限等待计算截止时间
        ///
        /// @return 当前时间点
        fn now(&mut self) -> Instant {
            Instant::now()
        }
    }

    /// 真实 AppKit 与 Accessibility 前台激活实现
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct AppKitActivation<'a> {
        application: &'a NSRunningApplication,
    }

    impl MacForegroundActivation for AppKitActivation<'_> {
        fn is_terminated(&mut self) -> bool {
            self.application.isTerminated()
        }

        fn is_hidden(&mut self) -> bool {
            self.application.isHidden()
        }

        fn is_active(&mut self) -> bool {
            self.application.isActive()
        }

        fn unhide(&mut self) -> bool {
            self.application.unhide()
        }

        fn activate(&mut self) -> bool {
            self.application
                .activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows)
        }

        fn restore_window(&mut self, token: &AxWindowToken) -> Result<(), AxError> {
            token.raise_and_focus()
        }
    }

    /// 单次激活观察的最长等待时间
    const MAC_ACTIVATION_TIMEOUT: Duration = Duration::from_millis(750);
    /// CLI 顶层驱动主 RunLoop 单次轮询的步长
    const MAC_ACTIVATION_POLL_INTERVAL: Duration = Duration::from_millis(10);

    /// 单个挂起中的 macOS 激活观察状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct PendingMacForegroundRestore {
        /// 原前台应用进程标识
        application_pid: i32,
        /// 捕获阶段得到的精确窗口状态
        window_state: WindowCaptureState,
        /// 等待激活的截止时间
        deadline: Instant,
    }

    /// 一次前台读取获得的应用实例与进程标识
    ///
    /// 生产路径始终携带真实的 `NSRunningApplication`；确定性测试只注入进程标识与窗口状态，
    /// 不构造或伪造 AppKit 对象
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    struct CapturedFrontmostApplication {
        /// 前台应用的运行中实例；测试注入时为 `None`
        application: Option<Retained<NSRunningApplication>>,
        /// 前台应用进程标识
        pid: i32,
    }

    /// 测试注入的当前前台捕获结果
    ///
    /// 测试只模拟进程标识与窗口捕获状态，不依赖测试机器的真实前台应用或 AppKit 可用性
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[cfg(test)]
    #[derive(Clone, Copy, Debug)]
    enum MacForegroundTestCapture {
        /// 模拟 `NSWorkspace` 未返回当前前台应用
        Unavailable,
        /// 模拟返回前台应用进程及其窗口捕获状态
        Application {
            /// 前台应用进程标识
            pid: i32,
            /// 捕获阶段得到的窗口状态
            window: WindowCaptureState,
        },
    }

    /// 仅用于测试注入主线程判断、当前进程标识与前台捕获结果的钩子
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(test)]
    #[derive(Clone)]
    struct MacForegroundTestHooks {
        /// 测试模拟的当前线程是否为主线程
        main_thread: bool,
        /// 测试模拟的当前 LumaClip 进程标识
        current_process_pid: i32,
        /// 测试按调用顺序注入的前台捕获结果
        frontmost_captures:
            std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<MacForegroundTestCapture>>>,
        /// 测试期间记录调用 AX 窗口捕获的前台进程标识
        captured_window_pids: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
        /// 测试期间按调用顺序记录的令牌释放
        released: std::sync::Arc<std::sync::Mutex<Vec<AxWindowToken>>>,
    }

    /// 通过 AppKit 与 Accessibility 保存并恢复 macOS 原前台应用窗口
    ///
    /// 始终持有 `NSRunningApplication` 进程实例，并在 Accessibility 可用时额外持有具体聚焦窗口的
    /// 整数令牌；窗口令牌只驻留内存，原始 AX 元素保存在主线程注册表，不持久化标题、路径或正文；
    /// 只有捕获阶段明确确认 Accessibility 不可用时才保留应用级降级，捕获后任何失败都失败关闭
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Default)]
    pub struct MacCommandForeground {
        application: Option<Retained<NSRunningApplication>>,
        application_pid: Option<i32>,
        window: WindowCaptureState,
        /// 仅提交了激活请求、等待后续事件循环回合确认的恢复
        pending_restore: Option<PendingMacForegroundRestore>,
        /// 测试期间隔离线程判断与 AX 释放的钩子
        #[cfg(test)]
        test_hooks: Option<MacForegroundTestHooks>,
    }

    impl std::fmt::Debug for MacCommandForeground {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("MacCommandForeground")
                .field("pid", &self.application_pid)
                .field(
                    "has_window_token",
                    &matches!(self.window, WindowCaptureState::Captured(_)),
                )
                .field("restore_pending", &self.pending_restore.is_some())
                .finish()
        }
    }

    /// 提交一次取消隐藏与激活请求并返回挂起观察状态
    ///
    /// 本函数只提交系统请求，不驱动 RunLoop，也不把激活请求被接受误判为最终成功
    ///
    /// @param activation 可注入的激活状态抽象
    /// @param application_pid 原前台应用进程标识
    /// @param window_state 捕获阶段得到的精确窗口状态
    /// @param timeout 最长等待时间
    /// @return 请求提交成功时返回挂起状态
    /// @throws PortError 应用已退出、取消失败、激活请求失败或截止时间溢出时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn begin_mac_foreground_restore<A>(
        activation: &mut A,
        application_pid: i32,
        window_state: WindowCaptureState,
        timeout: Duration,
    ) -> Result<PendingMacForegroundRestore, PortError>
    where
        A: MacForegroundActivation,
    {
        if activation.is_terminated() {
            return Err(PortError::new(
                "foreground_restore_failed",
                "原前台应用已退出，无法恢复窗口",
            ));
        }
        if activation.is_hidden() && !activation.unhide() {
            return Err(PortError::new(
                "foreground_restore_failed",
                "无法取消隐藏原前台应用",
            ));
        }
        if !activation.activate() {
            return Err(PortError::new(
                "foreground_restore_failed",
                "无法激活原前台应用",
            ));
        }
        let deadline = activation.now().checked_add(timeout).ok_or_else(|| {
            PortError::new("foreground_restore_failed", "原前台应用未在限定时间内激活")
        })?;
        Ok(PendingMacForegroundRestore {
            application_pid,
            window_state,
            deadline,
        })
    }

    /// 在后续事件循环回合确认应用激活并执行精确窗口恢复
    ///
    /// 只有在读回 `isActive` 且未隐藏后才执行窗口抬升；捕获到 AX 窗口后任何失败都保持失败关闭
    ///
    /// @param activation 可注入的激活状态抽象
    /// @param pending 初始提交后保存的挂起观察状态
    /// @return 仍等待时为 `Pending`，完成精确恢复时为 `Completed`
    /// @throws PortError 目标退出、取消失败、超时、窗口无效或恢复失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn poll_mac_foreground_restore<A>(
        activation: &mut A,
        pending: PendingMacForegroundRestore,
    ) -> Result<ForegroundRestoreProgress, PortError>
    where
        A: MacForegroundActivation,
    {
        if activation.is_terminated() {
            return Err(PortError::new(
                "foreground_restore_failed",
                "原前台应用已退出，无法恢复窗口",
            ));
        }
        if activation.is_hidden() && !activation.unhide() {
            return Err(PortError::new(
                "foreground_restore_failed",
                "无法取消隐藏原前台应用",
            ));
        }
        let hidden = activation.is_hidden();
        if !hidden && activation.is_active() {
            return complete_mac_foreground_restore(
                activation,
                pending.application_pid,
                pending.window_state,
            );
        }
        if activation.now() >= pending.deadline {
            return Err(PortError::new(
                "foreground_restore_failed",
                "原前台应用未在限定时间内激活",
            ));
        }
        Ok(ForegroundRestoreProgress::Pending)
    }

    /// 在确认激活后执行精确窗口恢复并复核应用状态
    ///
    /// @param activation 可注入的激活状态与窗口恢复抽象
    /// @param application_pid 原前台应用进程标识
    /// @param window_state 捕获阶段得到的精确窗口状态
    /// @return 应用级或精确窗口恢复成功时返回 `Completed`
    /// @throws PortError 捕获状态失败、窗口 PID 不匹配、窗口恢复失败或激活保持失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn complete_mac_foreground_restore<A>(
        activation: &mut A,
        application_pid: i32,
        window_state: WindowCaptureState,
    ) -> Result<ForegroundRestoreProgress, PortError>
    where
        A: MacForegroundActivation,
    {
        match window_state {
            WindowCaptureState::Unavailable => Ok(ForegroundRestoreProgress::Completed),
            WindowCaptureState::Failed => Err(PortError::new(
                "foreground_restore_failed",
                "无法确认原前台窗口状态",
            )),
            WindowCaptureState::Captured(token) => {
                if token.pid() != application_pid || activation.restore_window(&token).is_err() {
                    return Err(PortError::new(
                        "foreground_restore_failed",
                        "原前台窗口已关闭或无法恢复",
                    ));
                }
                if activation.is_terminated() || activation.is_hidden() || !activation.is_active() {
                    return Err(PortError::new(
                        "foreground_restore_failed",
                        "原前台应用在窗口恢复后不再处于激活状态",
                    ));
                }
                Ok(ForegroundRestoreProgress::Completed)
            }
        }
    }

    impl MacCommandForeground {
        /// 判断当前调用是否允许访问 AppKit 与 Accessibility 主线程状态
        ///
        /// @return 当前线程为进程主线程时返回 `true`
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn is_main_thread(&self) -> bool {
            #[cfg(test)]
            if let Some(hooks) = &self.test_hooks {
                return hooks.main_thread;
            }
            lumaclip_macos_accessibility::is_process_main_thread()
        }

        /// 在主线程安全释放一个 AX 窗口令牌
        ///
        /// 非主线程调用会直接跳过，绝不跨线程触碰 Accessibility 注册表
        ///
        /// @param token 需要释放的整数窗口令牌
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn release_window_token_on_main_thread(&self, token: AxWindowToken) {
            if !self.is_main_thread() {
                return;
            }
            #[cfg(test)]
            if let Some(hooks) = &self.test_hooks {
                hooks
                    .released
                    .lock()
                    .expect("测试令牌释放记录锁不应失败")
                    .push(token);
                return;
            }
            // 当前线程已确认是主线程，由注册表移除并释放原始 AXUIElement
            let _ = token.release();
        }

        /// 替换当前精确窗口状态并释放被替换的主线程令牌
        ///
        /// @param next 新的窗口捕获状态
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn replace_window_state(&mut self, next: WindowCaptureState) {
            let previous = std::mem::replace(&mut self.window, next);
            if let WindowCaptureState::Captured(token) = previous {
                self.release_window_token_on_main_thread(token);
            }
        }

        /// 在重新捕获目标或终态销毁时清除业务状态
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn reset_foreground_state(&mut self) {
            self.pending_restore = None;
            self.application = None;
            self.application_pid = None;
            if self.is_main_thread() {
                self.replace_window_state(WindowCaptureState::Unavailable);
            } else {
                // 非主线程不能释放 AX 注册表条目，只丢弃不含原生指针的整数状态
                self.window = WindowCaptureState::Unavailable;
            }
        }

        /// 应用一次前台捕获结果
        ///
        /// 当前前台为 LumaClip 自身时绝不保存自身：已有外部目标保留原应用、PID、窗口令牌与
        /// 挂起状态并返回成功；尚未捕获外部目标时返回失败；只有确认外部应用后才捕获窗口并
        /// 替换旧目标；`NSWorkspace` 未返回应用时失败关闭并清除旧目标，避免向过期目标粘贴
        ///
        /// @param own_pid 当前 LumaClip 进程标识
        /// @param captured 前台应用实例与进程标识；测试注入时应用实例为 `None`
        /// @param capture_window 对确认属于外部应用的 PID 执行 AX 窗口捕获
        /// @return 外部目标已刷新，或自身前台时保留了既有外部目标时返回 `Ok(())`
        /// @throws PortError 没有当前前台应用、首次即自身或自身前台且没有可保留目标时返回
        fn remember_captured_application<F>(
            &mut self,
            own_pid: i32,
            captured: Option<CapturedFrontmostApplication>,
            capture_window: F,
        ) -> Result<(), PortError>
        where
            F: FnOnce(i32) -> WindowCaptureState,
        {
            let Some(captured) = captured else {
                // 无法确认当前外部目标时必须清除旧目标，防止后续恢复到过期应用并误粘贴
                self.reset_foreground_state();
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "NSWorkspace 未返回当前前台应用",
                ));
            };
            if captured.pid == own_pid {
                if self.application_pid.is_some() {
                    return Ok(());
                }
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "当前前台应用是 LumaClip 自身，且没有可保留的外部目标",
                ));
            }
            let window = capture_window(captured.pid);
            // 只有确认外部前台应用后才释放旧挂起与旧 AX 窗口令牌
            self.reset_foreground_state();
            // 保留确切运行中实例，避免同显示名的多个进程之间误恢复
            self.application = captured.application;
            self.application_pid = Some(captured.pid);
            // 只有明确 AX 不可用才保存空窗口状态；运行时错误保持失败关闭
            self.window = window;
            Ok(())
        }

        /// 使用测试注入的前台捕获结果执行确定性捕获
        ///
        /// @return 捕获结果被接受或保留既有外部目标时返回 `Ok(())`
        /// @throws PortError 没有当前前台应用、首次即自身或自身前台且没有可保留目标时返回
        #[cfg(test)]
        fn remember_current_for_test(&mut self) -> Result<(), PortError> {
            let (own_pid, capture, captured_window_pids) = {
                let hooks = self.test_hooks.as_ref().expect("测试钩子缺失");
                let capture = hooks
                    .frontmost_captures
                    .lock()
                    .expect("前台捕获队列锁不应失败")
                    .pop_front()
                    .expect("测试前台捕获队列不应为空");
                (
                    hooks.current_process_pid,
                    capture,
                    std::sync::Arc::clone(&hooks.captured_window_pids),
                )
            };
            match capture {
                MacForegroundTestCapture::Unavailable => {
                    self.remember_captured_application(own_pid, None, |_| {
                        unreachable!("没有前台应用时不应调用窗口捕获")
                    })
                }
                MacForegroundTestCapture::Application { pid, window } => self
                    .remember_captured_application(
                        own_pid,
                        Some(CapturedFrontmostApplication {
                            application: None,
                            pid,
                        }),
                        move |captured_pid| {
                            assert_eq!(captured_pid, pid);
                            captured_window_pids
                                .lock()
                                .expect("窗口捕获记录锁不应失败")
                                .push(captured_pid);
                            window
                        },
                    ),
            }
        }
    }

    impl Drop for MacCommandForeground {
        fn drop(&mut self) {
            self.pending_restore = None;
            if self.is_main_thread() {
                self.replace_window_state(WindowCaptureState::Unavailable);
            } else {
                // 非主线程析构不得跨线程进入 Accessibility 注册表
                self.window = WindowCaptureState::Unavailable;
            }
        }
    }

    impl ForegroundWindowPort for MacCommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            if !self.is_main_thread() {
                // 新捕获必须先清除旧挂起与缓存状态，非主线程仅清理纯 Rust 字段
                self.pending_restore = None;
                self.application = None;
                self.application_pid = None;
                self.window = WindowCaptureState::Unavailable;
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "macOS 前台窗口捕获必须在主线程执行",
                ));
            }
            #[cfg(test)]
            if self.test_hooks.is_some() {
                return self.remember_current_for_test();
            }
            let own_pid = match current_process_pid() {
                Ok(pid) => pid,
                Err(error) => {
                    self.reset_foreground_state();
                    return Err(error);
                }
            };
            let captured = current_frontmost_application().map(|application| {
                let pid = application.processIdentifier();
                CapturedFrontmostApplication {
                    application: Some(application),
                    pid,
                }
            });
            self.remember_captured_application(own_pid, captured, |pid| {
                let outcome = lumaclip_macos_accessibility::capture_focused_window(pid);
                window_capture_state_from_outcome(outcome)
            })
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            // 同步兼容入口也不驱动 RunLoop，只推进一次当前可观察状态
            self.begin_restore_previous()?;
            match self.poll_restore_previous()? {
                ForegroundRestoreProgress::Completed => Ok(()),
                ForegroundRestoreProgress::Pending => {
                    self.pending_restore = None;
                    Err(PortError::new(
                        "foreground_restore_failed",
                        "原前台应用尚未在后续事件循环回合激活",
                    ))
                }
            }
        }

        fn begin_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            if !self.is_main_thread() {
                return Err(PortError::new(
                    "foreground_restore_failed",
                    "macOS 前台窗口恢复必须在主线程执行",
                ));
            }
            self.pending_restore = None;
            let application = self.application.as_ref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 macOS 前台应用")
            })?;
            let application_pid = self
                .application_pid
                .unwrap_or_else(|| application.processIdentifier());
            let mut activation = AppKitActivation { application };
            let pending = begin_mac_foreground_restore(
                &mut activation,
                application_pid,
                self.window,
                MAC_ACTIVATION_TIMEOUT,
            )?;
            self.pending_restore = Some(pending);
            Ok(ForegroundRestoreProgress::Pending)
        }

        fn poll_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            if !self.is_main_thread() {
                return Err(PortError::new(
                    "foreground_restore_failed",
                    "macOS 前台窗口恢复必须在主线程执行",
                ));
            }
            let Some(pending) = self.pending_restore else {
                return Ok(ForegroundRestoreProgress::Completed);
            };
            let Some(application) = self.application.as_ref() else {
                self.pending_restore = None;
                return Err(PortError::new(
                    "foreground_restore_failed",
                    "没有可恢复的 macOS 前台应用",
                ));
            };
            let progress = {
                let mut activation = AppKitActivation { application };
                poll_mac_foreground_restore(&mut activation, pending)
            };
            if progress != Ok(ForegroundRestoreProgress::Pending) {
                self.pending_restore = None;
            }
            progress
        }

        fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
            self.pending_restore?;
            let main_thread = self.is_main_thread();
            Some(ForegroundRestoreDriver::new(move || {
                if !main_thread {
                    return Err(PortError::new(
                        "foreground_restore_failed",
                        "macOS 前台窗口恢复必须在主线程执行",
                    ));
                }
                lumaclip_macos_accessibility::drive_main_run_loop_once(MAC_ACTIVATION_POLL_INTERVAL)
                    .map_err(|_| {
                        PortError::new("foreground_restore_failed", "无法驱动 macOS 主运行循环")
                    })
            }))
        }

        fn cancel_restore_previous(&mut self) {
            self.pending_restore = None;
        }
    }

    #[cfg(test)]
    mod foreground_tests {
        use super::*;
        use lumaclip_macos_accessibility::AxUnavailableReason;
        use std::sync::{Arc, Mutex};

        /// 创建隔离线程判断并记录令牌释放的测试钩子
        ///
        /// @param main_thread 测试模拟的当前线程是否为主线程
        /// @return 测试钩子与共享释放记录
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn test_hooks(
            main_thread: bool,
        ) -> (MacForegroundTestHooks, Arc<Mutex<Vec<AxWindowToken>>>) {
            let released = Arc::new(Mutex::new(Vec::new()));
            let captured_window_pids = Arc::new(Mutex::new(Vec::new()));
            (
                MacForegroundTestHooks {
                    main_thread,
                    current_process_pid: 4321,
                    frontmost_captures: Arc::new(Mutex::new(std::collections::VecDeque::new())),
                    captured_window_pids,
                    released: Arc::clone(&released),
                },
                released,
            )
        }

        /// 构造指定 PID、窗口状态与测试钩子的 macOS 前台端口
        ///
        /// 类型实现了 Drop 无法使用结构体更新语法，测试统一通过此入口组装
        ///
        /// @param application_pid 原前台应用进程标识
        /// @param window 捕获阶段得到的窗口状态
        /// @param hooks 测试线程判断与令牌释放钩子
        /// @return 可直接用于测试的 macOS 前台端口
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn test_foreground(
            application_pid: Option<i32>,
            window: WindowCaptureState,
            hooks: Option<MacForegroundTestHooks>,
        ) -> MacCommandForeground {
            MacCommandForeground {
                application: None,
                application_pid,
                window,
                pending_restore: None,
                test_hooks: hooks,
            }
        }

        /// 构造仅用于测试的挂起恢复状态
        ///
        /// @return 带有未来截止时间的挂起状态
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn pending_restore_for_test() -> PendingMacForegroundRestore {
            PendingMacForegroundRestore {
                application_pid: 4321,
                window_state: WindowCaptureState::Unavailable,
                deadline: Instant::now() + MAC_ACTIVATION_TIMEOUT,
            }
        }

        /// 带确定性前台捕获队列的测试端口与观测记录
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-24
        struct TestCaptureForeground {
            /// 被测的 macOS 前台端口
            foreground: MacCommandForeground,
            /// 测试期间按调用顺序记录的令牌释放
            released: Arc<Mutex<Vec<AxWindowToken>>>,
            /// 测试期间记录调用 AX 窗口捕获的前台进程标识
            captured_window_pids: Arc<Mutex<Vec<i32>>>,
        }

        /// 构造带确定性前台捕获队列的测试端口
        ///
        /// @param own_pid 测试模拟的当前 LumaClip 进程标识
        /// @param application_pid 初始保存的前台应用标识
        /// @param window 初始保存的窗口状态
        /// @param captures 按调用顺序注入的前台捕获结果
        /// @return 测试端口、令牌释放记录与 AX 窗口捕获记录
        /// @author LumaClip Contributors
        /// @since 2026-12-24
        fn test_capture_foreground(
            own_pid: i32,
            application_pid: Option<i32>,
            window: WindowCaptureState,
            captures: Vec<MacForegroundTestCapture>,
        ) -> TestCaptureForeground {
            let (mut hooks, released) = test_hooks(true);
            hooks.current_process_pid = own_pid;
            hooks.frontmost_captures =
                Arc::new(Mutex::new(std::collections::VecDeque::from(captures)));
            let captured_window_pids = Arc::clone(&hooks.captured_window_pids);
            TestCaptureForeground {
                foreground: test_foreground(application_pid, window, Some(hooks)),
                released,
                captured_window_pids,
            }
        }

        /// 可确定性推进激活状态与虚拟时间的测试实现
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct FakeActivation {
            terminated: bool,
            hidden: bool,
            active: bool,
            unhide_result: bool,
            unhide_clears_hidden: bool,
            activate_result: bool,
            window_restore_result: Result<(), AxError>,
            is_active_calls: usize,
            now: Instant,
            log: Vec<&'static str>,
        }

        impl FakeActivation {
            /// 创建默认激活状态
            ///
            /// @return 初始未激活、未隐藏且操作成功的假实现
            /// @author LumaClip Contributors
            /// @since 2026-12-26
            fn new() -> Self {
                Self {
                    terminated: false,
                    hidden: false,
                    active: false,
                    unhide_result: true,
                    unhide_clears_hidden: true,
                    activate_result: true,
                    window_restore_result: Ok(()),
                    is_active_calls: 0,
                    now: Instant::now(),
                    log: Vec::new(),
                }
            }

            /// 推进虚拟单调时钟
            ///
            /// @param duration 推进的时间长度
            /// @author LumaClip Contributors
            /// @since 2026-12-26
            fn advance(&mut self, duration: Duration) {
                self.now += duration;
            }
        }

        impl MacForegroundActivation for FakeActivation {
            fn is_terminated(&mut self) -> bool {
                self.terminated
            }

            fn is_hidden(&mut self) -> bool {
                self.hidden
            }

            fn is_active(&mut self) -> bool {
                self.is_active_calls += 1;
                self.active
            }

            fn unhide(&mut self) -> bool {
                self.log.push("unhide");
                if self.unhide_result {
                    if self.unhide_clears_hidden {
                        self.hidden = false;
                    }
                    true
                } else {
                    false
                }
            }

            fn activate(&mut self) -> bool {
                self.log.push("activate");
                self.activate_result
            }

            fn restore_window(&mut self, _token: &AxWindowToken) -> Result<(), AxError> {
                self.log.push("restore_window");
                self.window_restore_result
            }

            fn now(&mut self) -> Instant {
                self.now
            }
        }

        /// 验证激活请求后必须实际观察到 isActive 才执行精确窗口恢复
        #[test]
        fn activation_request_waits_for_is_active_before_exact_window_restore() {
            let token = AxWindowToken::simulated_for_tests(4242, 7);
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(token),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");

            assert_eq!(activation.log, vec!["activate"]);
            assert_eq!(activation.is_active_calls, 0);
            assert_eq!(
                poll_mac_foreground_restore(&mut activation, pending),
                Ok(ForegroundRestoreProgress::Pending)
            );
            assert_eq!(activation.log, vec!["activate"]);
            assert_eq!(activation.is_active_calls, 1);

            activation.active = true;
            assert_eq!(
                poll_mac_foreground_restore(&mut activation, pending),
                Ok(ForegroundRestoreProgress::Completed)
            );
            assert_eq!(activation.log, vec!["activate", "restore_window"]);
        }

        /// 验证 activateWithOptions 请求被接受但始终未观察到激活时限时失败关闭且不恢复窗口
        #[test]
        fn activation_without_observed_is_active_times_out_and_skips_window_restore() {
            let token = AxWindowToken::simulated_for_tests(4242, 7);
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(token),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.advance(MAC_ACTIVATION_TIMEOUT);

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("未观察到激活时限后不得恢复成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台应用未在限定时间内激活");
            assert!(!activation.log.contains(&"restore_window"));
            assert_eq!(activation.log.first(), Some(&"activate"));
        }

        /// 验证应用级降级路径也必须观察到真实激活状态，不能只凭激活请求成功
        #[test]
        fn application_level_fallback_requires_observed_activation() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Unavailable,
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交应用级恢复请求应返回挂起状态");
            activation.advance(MAC_ACTIVATION_TIMEOUT);

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("应用级降级同样不得在未激活时返回成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert!(!activation.log.contains(&"restore_window"));
        }

        /// 验证 AX 明确不可用时保留应用级恢复降级，并在观察到激活后成功
        #[test]
        fn accessibility_unavailable_uses_application_level_fallback_after_activation() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Unavailable,
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交应用级恢复请求应返回挂起状态");
            activation.active = true;

            assert_eq!(
                poll_mac_foreground_restore(&mut activation, pending),
                Ok(ForegroundRestoreProgress::Completed)
            );
            assert_eq!(activation.log, vec!["activate"]);
        }

        /// 验证 isActive 为 true 但仍隐藏或无法保持未隐藏时绝不返回成功
        #[test]
        fn active_but_hidden_application_never_succeeds() {
            let mut activation = FakeActivation::new();
            activation.active = true;
            activation.hidden = true;
            activation.unhide_clears_hidden = false;
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 8)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交隐藏应用激活请求应返回挂起状态");
            activation.advance(MAC_ACTIVATION_TIMEOUT);

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("隐藏应用即使 isActive 也不得恢复成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台应用未在限定时间内激活");
            assert!(!activation.log.contains(&"restore_window"));
        }

        /// 验证提交激活请求后目标退出会在后续轮询失败关闭且不恢复窗口
        #[test]
        fn terminated_application_after_submit_fails_closed_without_window_restore() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 9)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.terminated = true;

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("目标退出不得恢复成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台应用已退出，无法恢复窗口");
            assert!(!activation.log.contains(&"restore_window"));
        }

        /// 验证目标在等待期间隐藏且取消失败时绝不继续粘贴路径
        #[test]
        fn hidden_during_wait_with_failed_unhide_fails_closed() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 91)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.hidden = true;
            activation.unhide_result = false;

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("等待期间无法取消隐藏必须失败关闭");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "无法取消隐藏原前台应用");
            assert!(!activation.log.contains(&"restore_window"));
        }

        /// 验证已捕获窗口恢复失败时不会退回应用级成功
        #[test]
        fn invalid_ax_window_fails_without_application_level_fallback() {
            let mut activation = FakeActivation::new();
            activation.window_restore_result = Err(AxError::WindowClosed);
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 10)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.active = true;

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("窗口恢复失败时不得返回成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台窗口已关闭或无法恢复");
            assert_eq!(activation.log, vec!["activate", "restore_window"]);
        }

        /// 验证令牌 PID 与目标应用不符时在动作前失败关闭
        #[test]
        fn mismatched_window_token_pid_fails_closed_before_window_restore() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(9999, 11)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.active = true;

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("PID 不匹配不得恢复窗口");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台窗口已关闭或无法恢复");
            assert_eq!(activation.log, vec!["activate"]);
        }

        /// 验证捕获阶段运行时 AX 错误在应用激活后仍保持失败关闭
        #[test]
        fn capture_phase_runtime_failure_fails_closed_even_after_activation() {
            let mut activation = FakeActivation::new();
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Failed,
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交激活请求应返回挂起状态");
            activation.active = true;

            let error = poll_mac_foreground_restore(&mut activation, pending)
                .expect_err("捕获阶段运行时失败不得走应用级降级");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "无法确认原前台窗口状态");
            assert_eq!(activation.log, vec!["activate"]);
        }

        /// 验证目标应用已退出时不会尝试隐藏恢复、激活或窗口恢复
        #[test]
        fn terminated_application_fails_before_any_restore_action() {
            let mut activation = FakeActivation::new();
            activation.terminated = true;

            let error = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 12)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect_err("退出应用不得恢复成功");

            assert!(activation.log.is_empty());
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "原前台应用已退出，无法恢复窗口");
        }

        /// 验证隐藏应用取消失败时不会继续激活应用
        #[test]
        fn hidden_application_unhide_failure_prevents_activation() {
            let mut activation = FakeActivation::new();
            activation.hidden = true;
            activation.unhide_result = false;

            let error = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 13)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect_err("取消失败时不得恢复成功");

            assert_eq!(activation.log, vec!["unhide"]);
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "无法取消隐藏原前台应用");
        }

        /// 验证隐藏应用成功取消隐藏后可继续观察激活并执行精确窗口恢复
        #[test]
        fn hidden_application_unhide_success_restores_exact_window() {
            let mut activation = FakeActivation::new();
            activation.hidden = true;
            let pending = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 14)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect("提交隐藏应用恢复请求应返回挂起状态");
            activation.active = true;

            assert_eq!(
                poll_mac_foreground_restore(&mut activation, pending),
                Ok(ForegroundRestoreProgress::Completed)
            );
            assert_eq!(activation.log, vec!["unhide", "activate", "restore_window"]);
        }

        /// 验证应用激活请求失败时不会返回挂起状态或尝试窗口恢复
        #[test]
        fn activation_failure_prevents_wait_and_window_restore() {
            let mut activation = FakeActivation::new();
            activation.activate_result = false;

            let error = begin_mac_foreground_restore(
                &mut activation,
                4242,
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4242, 15)),
                MAC_ACTIVATION_TIMEOUT,
            )
            .expect_err("激活失败时不得恢复成功");

            assert_eq!(activation.log, vec!["activate"]);
            assert_eq!(activation.is_active_calls, 0);
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "无法激活原前台应用");
        }

        /// 验证捕获结果映射只对明确不可用保留降级，所有运行时失败保持关闭
        #[test]
        fn window_capture_state_preserves_unavailable_and_failed_classification() {
            let token = AxWindowToken::simulated_for_tests(42, 21);
            assert_eq!(
                window_capture_state_from_outcome(AxCaptureOutcome::Captured(token)),
                WindowCaptureState::Captured(token)
            );
            for reason in [
                AxUnavailableReason::PermissionDenied,
                AxUnavailableReason::ApiDisabled,
                AxUnavailableReason::NoWindow,
                AxUnavailableReason::PlatformUnsupported,
            ] {
                assert_eq!(
                    window_capture_state_from_outcome(AxCaptureOutcome::Unavailable(reason)),
                    WindowCaptureState::Unavailable
                );
            }
            for error in [
                AxError::InvalidPid,
                AxError::WrongThread,
                AxError::Runtime(-25204),
                AxError::WindowClosed,
            ] {
                assert_eq!(
                    window_capture_state_from_outcome(AxCaptureOutcome::Failed(error)),
                    WindowCaptureState::Failed
                );
            }
        }

        /// 验证 MacCommandForeground 的 Debug 只含 PID 与令牌存在性等非敏感信息
        #[test]
        fn foreground_debug_reports_only_pid_and_token_presence() {
            let captured = test_foreground(
                Some(4321),
                WindowCaptureState::Captured(AxWindowToken::simulated_for_tests(4321, 9)),
                None,
            );
            let debug = format!("{captured:?}");
            assert!(debug.contains("pid: Some(4321)"));
            assert!(debug.contains("has_window_token: true"));
            assert!(debug.contains("restore_pending: false"));
            for forbidden in [
                "NSRunningApplication",
                "AXWindow",
                "/Users/",
                "Title",
                "secret",
                "com.apple",
            ] {
                assert!(
                    !debug.contains(forbidden),
                    "Debug 输出不得包含敏感描述：{debug}"
                );
            }

            let unavailable = test_foreground(Some(4321), WindowCaptureState::Unavailable, None);
            let unavailable_debug = format!("{unavailable:?}");
            assert!(unavailable_debug.contains("has_window_token: false"));
            assert!(!unavailable_debug.contains("NSRunningApplication"));

            let failed = test_foreground(None, WindowCaptureState::Failed, None);
            let failed_debug = format!("{failed:?}");
            assert!(failed_debug.contains("pid: None"));
            assert!(failed_debug.contains("has_window_token: false"));
        }

        /// 验证没有可恢复应用时返回稳定错误
        #[test]
        fn restore_without_captured_application_fails_with_stable_error() {
            let (hooks, _released) = test_hooks(true);
            let mut foreground =
                test_foreground(None, WindowCaptureState::Unavailable, Some(hooks));
            let error = foreground
                .restore_previous()
                .expect_err("没有原前台应用时不得返回成功");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "没有可恢复的 macOS 前台应用");
        }

        /// 验证非主线程调用前台捕获或恢复时会在进入 AppKit/Accessibility 前失败关闭
        #[test]
        fn foreground_operations_reject_non_main_thread_before_appkit() {
            let (capture_error, restore_error) = std::thread::spawn(|| {
                let mut foreground = MacCommandForeground::default();
                let capture_error = foreground
                    .remember_current()
                    .expect_err("非主线程捕获必须失败");
                let restore_error = foreground
                    .restore_previous()
                    .expect_err("非主线程恢复必须失败");
                (capture_error, restore_error)
            })
            .join()
            .expect("工作线程不应 panic");

            assert_eq!(capture_error.code, "foreground_capture_failed");
            assert_eq!(restore_error.code, "foreground_restore_failed");
            assert_eq!(capture_error.message, "macOS 前台窗口捕获必须在主线程执行");
            assert_eq!(restore_error.message, "macOS 前台窗口恢复必须在主线程执行");
        }

        /// 验证主线程替换窗口令牌时立即释放旧令牌且销毁时释放最后令牌
        #[test]
        fn main_thread_replacement_and_drop_release_ax_window_tokens() {
            let (hooks, released) = test_hooks(true);
            let first = AxWindowToken::simulated_for_tests(4321, 101);
            let second = AxWindowToken::simulated_for_tests(4321, 102);
            let mut foreground =
                test_foreground(Some(4321), WindowCaptureState::Captured(first), Some(hooks));
            foreground.pending_restore = Some(pending_restore_for_test());

            foreground.replace_window_state(WindowCaptureState::Captured(second));
            assert_eq!(foreground.window, WindowCaptureState::Captured(second));
            assert_eq!(
                released.lock().expect("释放记录锁不应失败").as_slice(),
                &[first]
            );

            foreground.pending_restore = Some(pending_restore_for_test());
            drop(foreground);
            assert_eq!(
                released.lock().expect("释放记录锁不应失败").as_slice(),
                &[first, second]
            );
        }

        /// 验证非主线程销毁只清理纯 Rust 状态而绝不跨线程触碰 AX 注册表
        #[test]
        fn non_main_thread_drop_skips_ax_token_release() {
            let (hooks, released) = test_hooks(false);
            let token = AxWindowToken::simulated_for_tests(4321, 103);
            let mut foreground =
                test_foreground(Some(4321), WindowCaptureState::Captured(token), Some(hooks));
            foreground.pending_restore = Some(pending_restore_for_test());

            drop(foreground);
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());
        }

        /// 验证重新捕获前的主线程状态重置会清除旧挂起并释放当前令牌
        #[test]
        fn main_thread_capture_reset_clears_pending_and_releases_current_token() {
            let (hooks, released) = test_hooks(true);
            let token = AxWindowToken::simulated_for_tests(4321, 104);
            let mut foreground =
                test_foreground(Some(4321), WindowCaptureState::Captured(token), Some(hooks));
            foreground.pending_restore = Some(pending_restore_for_test());

            foreground.reset_foreground_state();

            assert!(foreground.pending_restore.is_none());
            assert_eq!(foreground.application_pid, None);
            assert_eq!(foreground.window, WindowCaptureState::Unavailable);
            assert_eq!(
                released.lock().expect("释放记录锁不应失败").as_slice(),
                &[token]
            );
        }

        /// 验证非主线程重新捕获会清除旧挂起但不会跨线程释放令牌
        #[test]
        fn non_main_thread_capture_clears_pending_without_ax_release() {
            let (hooks, released) = test_hooks(false);
            let token = AxWindowToken::simulated_for_tests(4321, 105);
            let mut foreground =
                test_foreground(Some(4321), WindowCaptureState::Captured(token), Some(hooks));
            foreground.pending_restore = Some(pending_restore_for_test());

            let error = foreground
                .capture_current()
                .expect_err("非主线程捕获必须失败");

            assert_eq!(error.code, "foreground_capture_failed");
            assert!(foreground.pending_restore.is_none());
            assert_eq!(foreground.window, WindowCaptureState::Unavailable);
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());
        }

        /// 验证首次前台即 LumaClip 自身时失败且绝不保存自身
        #[test]
        fn first_self_foreground_capture_fails_without_saving_self() {
            let self_token = AxWindowToken::simulated_for_tests(4321, 201);
            let TestCaptureForeground {
                mut foreground,
                released,
                captured_window_pids,
            } = test_capture_foreground(
                4321,
                None,
                WindowCaptureState::Unavailable,
                vec![MacForegroundTestCapture::Application {
                    pid: 4321,
                    window: WindowCaptureState::Captured(self_token),
                }],
            );

            let error = foreground
                .remember_current()
                .expect_err("首次前台即自身时不得保存自身");

            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(
                error.message,
                "当前前台应用是 LumaClip 自身，且没有可保留的外部目标"
            );
            assert_eq!(foreground.application_pid, None);
            assert!(foreground.application.is_none());
            assert_eq!(foreground.window, WindowCaptureState::Unavailable);
            assert!(foreground.pending_restore.is_none());
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());
            assert!(captured_window_pids
                .lock()
                .expect("窗口捕获记录锁不应失败")
                .is_empty());
        }

        /// 验证先捕获外部目标后再次遇到自身前台时保留原目标、窗口令牌与挂起状态
        #[test]
        fn external_then_self_foreground_preserves_target_token_and_pending_state() {
            let external_token = AxWindowToken::simulated_for_tests(5100, 202);
            let self_token = AxWindowToken::simulated_for_tests(4321, 203);
            let TestCaptureForeground {
                mut foreground,
                released,
                captured_window_pids,
            } = test_capture_foreground(
                4321,
                None,
                WindowCaptureState::Unavailable,
                vec![
                    MacForegroundTestCapture::Application {
                        pid: 5100,
                        window: WindowCaptureState::Captured(external_token),
                    },
                    MacForegroundTestCapture::Application {
                        pid: 4321,
                        window: WindowCaptureState::Captured(self_token),
                    },
                ],
            );

            foreground
                .remember_current()
                .expect("外部前台应用应成功捕获");
            assert_eq!(foreground.application_pid, Some(5100));
            assert_eq!(
                foreground.window,
                WindowCaptureState::Captured(external_token)
            );
            assert_eq!(
                captured_window_pids
                    .lock()
                    .expect("窗口捕获记录锁不应失败")
                    .as_slice(),
                &[5100]
            );
            foreground.pending_restore = Some(pending_restore_for_test());

            foreground
                .remember_current()
                .expect("已有外部目标时再次遇到自身前台应保留旧目标并成功");

            assert_eq!(foreground.application_pid, Some(5100));
            assert_eq!(
                foreground.window,
                WindowCaptureState::Captured(external_token)
            );
            assert!(foreground.pending_restore.is_some());
            assert_eq!(
                captured_window_pids
                    .lock()
                    .expect("窗口捕获记录锁不应失败")
                    .as_slice(),
                &[5100]
            );
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());
        }

        /// 验证首次捕获未发生后再遇到自身前台仍失败且不保存自身
        #[test]
        fn self_foreground_after_missing_capture_still_fails_without_saving_self() {
            let self_token = AxWindowToken::simulated_for_tests(4321, 204);
            let TestCaptureForeground {
                mut foreground,
                released,
                captured_window_pids,
            } = test_capture_foreground(
                4321,
                None,
                WindowCaptureState::Unavailable,
                vec![
                    MacForegroundTestCapture::Unavailable,
                    MacForegroundTestCapture::Application {
                        pid: 4321,
                        window: WindowCaptureState::Captured(self_token),
                    },
                ],
            );

            let first_error = foreground
                .remember_current()
                .expect_err("首次没有前台应用时应返回失败");
            assert_eq!(first_error.code, "foreground_capture_failed");
            assert_eq!(foreground.application_pid, None);

            let second_error = foreground
                .remember_current()
                .expect_err("没有外部目标时再次遇到自身前台必须失败");
            assert_eq!(second_error.code, "foreground_capture_failed");
            assert_eq!(foreground.application_pid, None);
            assert_eq!(foreground.window, WindowCaptureState::Unavailable);
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());
            assert!(captured_window_pids
                .lock()
                .expect("窗口捕获记录锁不应失败")
                .is_empty());
        }

        /// 验证 NSWorkspace 缺失前台应用时失败关闭并清除旧目标与窗口令牌
        #[test]
        fn missing_frontmost_application_fails_closed_and_releases_previous_token() {
            let token = AxWindowToken::simulated_for_tests(5100, 205);
            let TestCaptureForeground {
                mut foreground,
                released,
                captured_window_pids,
            } = test_capture_foreground(
                4321,
                Some(5100),
                WindowCaptureState::Captured(token),
                vec![MacForegroundTestCapture::Unavailable],
            );
            foreground.pending_restore = Some(pending_restore_for_test());

            let error = foreground
                .remember_current()
                .expect_err("NSWorkspace 未返回前台应用时必须失败关闭");

            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(error.message, "NSWorkspace 未返回当前前台应用");
            assert_eq!(foreground.application_pid, None);
            assert_eq!(foreground.window, WindowCaptureState::Unavailable);
            assert!(foreground.pending_restore.is_none());
            assert_eq!(
                released.lock().expect("释放记录锁不应失败").as_slice(),
                &[token]
            );
            assert!(captured_window_pids
                .lock()
                .expect("窗口捕获记录锁不应失败")
                .is_empty());
        }

        /// 验证确认外部前台应用时刷新目标并释放旧 AX 窗口令牌
        #[test]
        fn external_foreground_capture_refreshes_target_and_releases_previous_token() {
            let old_token = AxWindowToken::simulated_for_tests(5100, 206);
            let new_token = AxWindowToken::simulated_for_tests(6200, 207);
            let TestCaptureForeground {
                mut foreground,
                released,
                captured_window_pids,
            } = test_capture_foreground(
                4321,
                Some(5100),
                WindowCaptureState::Captured(old_token),
                vec![MacForegroundTestCapture::Application {
                    pid: 6200,
                    window: WindowCaptureState::Captured(new_token),
                }],
            );
            foreground.pending_restore = Some(pending_restore_for_test());

            foreground
                .remember_current()
                .expect("外部前台应用应刷新捕获目标");

            assert_eq!(foreground.application_pid, Some(6200));
            assert_eq!(foreground.window, WindowCaptureState::Captured(new_token));
            assert!(foreground.pending_restore.is_none());
            assert_eq!(
                released.lock().expect("释放记录锁不应失败").as_slice(),
                &[old_token]
            );
            assert_eq!(
                captured_window_pids
                    .lock()
                    .expect("窗口捕获记录锁不应失败")
                    .as_slice(),
                &[6200]
            );
        }

        /// 验证无符号进程标识转换拒绝零值与溢出值
        #[test]
        fn process_pid_conversion_rejects_non_positive_and_overflowing_ids() {
            assert_eq!(process_pid_from_u32(4321), Some(4321));
            assert_eq!(process_pid_from_u32(i32::MAX as u32), Some(i32::MAX));
            assert_eq!(process_pid_from_u32(0), None);
            assert_eq!(process_pid_from_u32(u32::MAX), None);
        }

        /// 验证只有存在挂起恢复时才提供独立驱动句柄，非主线程驱动失败不触碰令牌
        #[test]
        fn pending_restore_driver_requires_pending_state_and_main_thread() {
            let (hooks, released) = test_hooks(false);
            let mut foreground =
                test_foreground(Some(4321), WindowCaptureState::Unavailable, Some(hooks));
            assert!(foreground.restore_driver().is_none());

            foreground.pending_restore = Some(pending_restore_for_test());
            let driver = foreground
                .restore_driver()
                .expect("挂起恢复应返回可独立调用的驱动句柄");
            let error = driver.drive().expect_err("非主线程驱动必须失败");
            assert_eq!(error.code, "foreground_restore_failed");
            assert_eq!(error.message, "macOS 前台窗口恢复必须在主线程执行");
            assert!(released.lock().expect("释放记录锁不应失败").is_empty());

            foreground.cancel_restore_previous();
            assert!(foreground.restore_driver().is_none());
        }

        /// 验证前台端口与整数令牌无需 unsafe Send 即可满足既有端口边界
        #[test]
        fn mac_foreground_port_satisfies_send_with_integer_token() {
            /// 在编译期确认类型满足 `Send`
            fn assert_send<T: Send>() {}
            /// 在编译期确认类型同时满足 `Send` 与 `Sync`
            fn assert_send_sync<T: Send + Sync>() {}
            assert_send::<AxWindowToken>();
            assert_send::<WindowCaptureState>();
            assert_send::<MacCommandForeground>();
            assert_send_sync::<ForegroundRestoreDriver>();
            assert_send_sync::<crate::PendingForegroundRestoreDrive>();
        }

        /// 后台采集经主线程边界发出的请求只能在应用所有者线程触碰原生后端
        #[test]
        fn main_thread_clipboard_bridge_keeps_native_backend_on_owner_thread() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex};
            use std::thread::{self, ThreadId};

            /// 记录主线程后端调用与线程标识的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct RecordingBackend {
                calls: Arc<Mutex<Vec<(String, ThreadId)>>>,
                change_count: Arc<AtomicUsize>,
            }

            impl RecordingBackend {
                /// 记录一次后端操作及其执行线程
                ///
                /// @param operation 后端操作名称
                fn record(&self, operation: &str) {
                    self.calls
                        .lock()
                        .expect("后端线程记录锁不应中毒")
                        .push((operation.to_owned(), thread::current().id()));
                }
            }

            impl MacPasteboardMainThreadBackend for RecordingBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.record("poll_change");
                    let count = self.change_count.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(Some(MacClipboardSnapshot::text(
                        count as u64,
                        format!("owned-{count}"),
                        None,
                        count as i64,
                    )))
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    self.record("write_text");
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    self.record("write_representations");
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    self.record("capabilities");
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let calls = Arc::new(Mutex::new(Vec::new()));
            let change_count = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RecordingBackend {
                    calls: Arc::clone(&calls),
                    change_count: Arc::clone(&change_count),
                })
                .expect("所有者线程应能构造主线程边界");
            let owner_thread = thread::current().id();
            let client = server.client();
            let worker = thread::spawn(move || {
                assert_ne!(thread::current().id(), owner_thread);
                let snapshot = client
                    .poll_change()
                    .expect("后台轮询应返回 owned 快照")
                    .expect("假后端应产生一次变化");
                client.write_text("owned-text").expect("写回应成功");
                client
                    .write_representations(
                        &snapshot.representations,
                        clipboard_domain::PasteMode::Default,
                    )
                    .expect("多表示写回应成功");
                let capabilities = client.request_capabilities().expect("能力请求应成功");
                assert_eq!(
                    capabilities,
                    crate::macos::MacClipboardCapabilities::available()
                );
                snapshot.plain_text().map(str::to_owned)
            });

            while !worker.is_finished() {
                server.service_pending();
                thread::sleep(Duration::from_millis(1));
            }
            let observed = worker.join().expect("后台客户端线程不应 panic");
            assert_eq!(observed.as_deref(), Some("owned-1"));
            let calls = calls.lock().expect("后端线程记录锁不应中毒");
            assert_eq!(
                calls
                    .iter()
                    .map(|(operation, _)| operation.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    "poll_change",
                    "write_text",
                    "write_representations",
                    "capabilities"
                ]
            );
            assert!(
                calls.iter().all(|(_, thread)| *thread == owner_thread),
                "原生后端调用发生在错误线程：{calls:?}"
            );

            let blocked_client = server.client();
            let waiting = thread::spawn(move || blocked_client.poll_change());
            thread::sleep(Duration::from_millis(30));
            let started = Instant::now();
            drop(server);
            let error = waiting
                .join()
                .expect("等待中的客户端应被关闭唤醒")
                .expect_err("服务关闭后不能继续响应请求");
            assert_eq!(error.code, MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE);
            assert!(started.elapsed() < Duration::from_millis(200));
        }

        /// 在非所有者线程服务请求必须失败关闭且不能调用原生后端
        #[test]
        fn main_thread_clipboard_bridge_rejects_requests_serviced_on_wrong_thread() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 统计主线程后端调用次数的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct CountingBackend {
                calls: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for CountingBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let calls = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(CountingBackend {
                    calls: Arc::clone(&calls),
                })
                .expect("所有者线程应能构造主线程边界");
            let queue = std::sync::Arc::clone(&server.queue);
            let client = server.client();
            let waiting = thread::spawn(move || client.poll_change());
            let deadline = Instant::now() + Duration::from_secs(5);
            while queue.pending_len() == 0 && !waiting.is_finished() {
                thread::sleep(Duration::from_millis(5));
                assert!(
                    Instant::now() < deadline,
                    "后台客户端未能在限定时间内提交主线程请求"
                );
            }

            let wrong_thread = thread::spawn(move || {
                // 通过通道把服务端交给错误线程服务，证明它不会触碰原生后端
                server.service_pending();
            });
            wrong_thread.join().expect("错误线程服务不应 panic");
            let error = waiting
                .join()
                .expect("错误线程服务后客户端应收到稳定错误")
                .expect_err("错误线程服务必须失败关闭");
            assert_eq!(error.code, MAIN_THREAD_REQUIRED_ERROR_CODE);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }

        /// 原生后端异常时主线程桥接必须返回稳定错误并保持可继续服务
        #[test]
        fn main_thread_clipboard_bridge_catches_backend_panic_as_stable_failure() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 轮询时触发 panic 以验证桥接降级的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct PanickingBackend {
                calls: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for PanickingBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    panic!("模拟原生后端异常")
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let calls = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(PanickingBackend {
                    calls: Arc::clone(&calls),
                })
                .expect("所有者线程应能构造主线程边界");
            let client = server.client();
            let waiting = thread::spawn(move || client.poll_change());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !waiting.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "主线程桥接在原生后端异常后阻塞了后台客户端"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let error = waiting
                .join()
                .expect("后台客户端线程不应 panic")
                .expect_err("原生后端异常必须转换为稳定错误");
            assert_eq!(error.code, MAIN_THREAD_CLIPBOARD_FAILED_ERROR_CODE);
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            server.service_pending();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "空闲主线程 tick 不应再次进入原生后端"
            );
        }

        /// 非 macOS 主线程入口与桥接初始化必须在进入原生 API 前失败关闭
        #[test]
        fn macos_clipboard_entry_points_reject_off_process_main_thread_calls() {
            let errors = std::thread::spawn(|| {
                vec![
                    MacPasteboardMainThread::new()
                        .err()
                        .expect("非主线程构造真实主线程服务必须失败"),
                    MacPasteboardChangeListener::new()
                        .expect_err("非主线程初始化原生监听器必须失败"),
                    MacCommandClipboard
                        .next_change()
                        .expect_err("非主线程同步读取必须失败"),
                    MacCommandClipboard
                        .write_text("owned-text")
                        .expect_err("非主线程文本写回必须失败"),
                    MacCommandClipboard
                        .write_representations(
                            &ClipboardRepresentations::default(),
                            clipboard_domain::PasteMode::Default,
                        )
                        .expect_err("非主线程表示写回必须失败"),
                ]
            })
            .join()
            .expect("非主线程入口失败关闭不应 panic");

            assert_eq!(errors.len(), 5);
            for error in errors {
                assert_eq!(
                    error.code, MAIN_THREAD_REQUIRED_ERROR_CODE,
                    "非主线程入口应返回稳定主线程错误：{error:?}"
                );
            }
        }

        /// 主线程写回经 owned 客户端读取后只抑制一次历史采集
        #[test]
        fn self_writeback_is_suppressed_once_through_main_thread_clipboard_bridge() {
            use crate::fakes::{FakeAutoPaste, FakeCapabilities, FakeForeground, FakeHistory};
            use crate::macos::MacTextCapture;
            use crate::ApplicationService;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex};

            /// 主线程桥接测试共享的剪贴板状态
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct SharedClipboardState {
                change_count: u64,
                representations: ClipboardRepresentations,
                native_polls: Vec<std::thread::ThreadId>,
                write_count: usize,
            }

            /// 使用共享状态模拟主线程剪贴板后端的测试实现
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct SharedBridgeBackend {
                state: Arc<Mutex<SharedClipboardState>>,
                last_change_count: u64,
            }

            impl MacPasteboardMainThreadBackend for SharedBridgeBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.native_polls.push(std::thread::current().id());
                    if state.change_count == self.last_change_count {
                        return Ok(None);
                    }
                    self.last_change_count = state.change_count;
                    Ok(Some(MacClipboardSnapshot::with_representations(
                        state.change_count,
                        state.representations.clone(),
                        None,
                        100 + state.change_count as i64,
                        SensitiveState::Normal,
                    )))
                }

                fn write_text(&mut self, text: &str) -> Result<(), PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.change_count = state.change_count.saturating_add(1);
                    state.representations =
                        ClipboardRepresentations::from_plain_text(text.to_owned());
                    state.write_count += 1;
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.change_count = state.change_count.saturating_add(1);
                    state.representations = representations.clone();
                    state.write_count += 1;
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            /// 记录写回并委托给共享桥接后端的测试剪贴板端口
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct SharedBridgeClipboard {
                state: Arc<Mutex<SharedClipboardState>>,
                writes: Arc<AtomicUsize>,
            }

            impl crate::ClipboardPort for SharedBridgeClipboard {
                fn write(
                    &mut self,
                    record: &clipboard_domain::ClipRecord,
                    mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    self.write_representations(
                        record,
                        &ClipboardRepresentations::from_plain_text(
                            record.plain_text.clone().unwrap_or_default(),
                        ),
                        mode,
                    )
                }

                fn write_representations(
                    &mut self,
                    _record: &clipboard_domain::ClipRecord,
                    representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.change_count = state.change_count.saturating_add(1);
                    state.representations = representations.clone();
                    state.write_count += 1;
                    self.writes.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }

            let record = clipboard_domain::ClipRecord {
                id: 3,
                kind: clipboard_domain::ClipKind::Text,
                preview: "item-3".into(),
                plain_text: Some("item-3".into()),
                source_app: None,
                created_at_ms: 0,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            };
            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("item-3".into()),
                ClipboardRepresentation::Html("<strong>item-3</strong>".into()),
            ]);
            let state = Arc::new(Mutex::new(SharedClipboardState {
                change_count: 1,
                representations: ClipboardRepresentations::default(),
                native_polls: Vec::new(),
                write_count: 0,
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(SharedBridgeBackend {
                    state: Arc::clone(&state),
                    last_change_count: 1,
                })
                .expect("所有者线程应能构造测试主线程边界");
            let owner_thread = std::thread::current().id();
            let writes = Arc::new(AtomicUsize::new(0));
            let mut service = ApplicationService::new(
                FakeHistory::with_stored_entries([(record.clone(), representations.clone())]),
                SharedBridgeClipboard {
                    state: Arc::clone(&state),
                    writes: Arc::clone(&writes),
                },
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );

            let events = service.handle(crate::UiCommand::Select {
                id: record.id,
                mode: clipboard_domain::PasteMode::Default,
            });
            assert!(
                events.iter().any(
                    |event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
                ),
                "选择条目应在主线程完成写回：{events:?}"
            );
            assert_eq!(writes.load(Ordering::SeqCst), 1);

            let capture_observation =
                |server: &mut MacPasteboardMainThread<SharedBridgeBackend>| {
                    let capture = MacTextCapture::new(server.client());
                    let worker = std::thread::spawn(move || {
                        let mut capture = capture;
                        capture.next_observation()
                    });
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !worker.is_finished() {
                        server.service_pending();
                        assert!(
                            Instant::now() < deadline,
                            "后台 owned 客户端未在限定时间内收到主线程快照"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    worker
                        .join()
                        .expect("后台采集线程不应 panic")
                        .expect("主线程桥接读取不应失败")
                        .expect("写回后的变化应产生观察值")
                };

            let written = capture_observation(&mut server);
            assert_eq!(written.representations, representations);
            assert!(
                service.capture(written).is_empty(),
                "自身写回的变化必须只被抑制一次"
            );

            {
                let mut state = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.change_count = state.change_count.saturating_add(1);
                state.representations = representations.clone();
            }
            let copied_again = capture_observation(&mut server);
            let events = service.capture(copied_again);
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    clipboard_domain::UiEvent::ClipboardUpdated(record) if record.id == 3
                )),
                "抑制只应覆盖下一次变化，后续相同内容仍应进入历史：{events:?}"
            );

            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.write_count, 1);
            assert!(
                state
                    .native_polls
                    .iter()
                    .all(|thread| *thread == owner_thread),
                "owned 客户端不得在后台线程直接调用原生后端：{:?}",
                state.native_polls
            );
        }

        /// 主线程轮询在粘贴板令牌未变化时必须立即返回，不能通过休眠阻塞界面
        #[test]
        fn unchanged_poll_change_returns_without_sleeping_the_caller_thread() {
            /// 固定变化计数且禁止读取正文的测试快照来源
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct StaticPasteboardSource {
                change_count: u64,
            }

            impl PasteboardSnapshotSource for StaticPasteboardSource {
                fn change_count(&mut self) -> Result<u64, PortError> {
                    Ok(self.change_count)
                }

                fn read_snapshot_content(&mut self) -> Result<SnapshotContentRead, PortError> {
                    panic!("令牌未变化时不应读取粘贴板正文或敏感状态")
                }

                fn read_source_app(&mut self) -> Option<SourceApp> {
                    panic!("令牌未变化时不应读取来源应用")
                }
            }

            let mut source = StaticPasteboardSource { change_count: 7 };
            let mut last_change_count = 7;
            let started = Instant::now();
            let snapshot = poll_change_with_source(
                &mut source,
                &mut last_change_count,
                Duration::from_millis(250),
            )
            .expect("无变化轮询不应返回错误");

            assert!(snapshot.is_none());
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "无变化轮询阻塞了 {:?}",
                started.elapsed()
            );
        }

        /// 单次主线程 tick 只推进一个昂贵请求，剩余请求留待后续 tick
        #[test]
        fn main_thread_tick_services_at_most_one_expensive_request_per_call() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 写回时短暂休眠以验证主线程调度的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct SlowWriteBackend {
                writes: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for SlowWriteBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    Ok(None)
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(5));
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let writes = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(SlowWriteBackend {
                    writes: Arc::clone(&writes),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let workers = (0..3)
                .map(|index| {
                    let client = client.clone();
                    thread::spawn(move || client.write_text(&format!("owned-{index}")))
                })
                .collect::<Vec<_>>();
            let deadline = Instant::now() + Duration::from_secs(5);
            while server.queue.pending_len() < 3 {
                assert!(
                    Instant::now() < deadline,
                    "后台客户端未能在限定时间内提交全部请求"
                );
                thread::sleep(Duration::from_millis(1));
            }

            server.service_pending();
            assert_eq!(
                writes.load(Ordering::SeqCst),
                1,
                "单次主线程 tick 只能推进一个昂贵请求"
            );
            assert_eq!(
                server.queue.pending_len(),
                2,
                "剩余请求必须留在队列中等待后续 tick"
            );
            server.service_pending();
            server.service_pending();
            assert_eq!(writes.load(Ordering::SeqCst), 3);
            for worker in workers {
                worker
                    .join()
                    .expect("后台写回线程不应 panic")
                    .expect("写回应成功");
            }
        }

        /// 重复 PollChange 应合并为一次后端读取，并记录检测变化时的主线程耗时
        #[test]
        fn duplicate_poll_change_requests_merge_into_one_backend_read() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 轮询时短暂休眠并递增变化计数的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct SlowPollBackend {
                polls: Arc<AtomicUsize>,
                change_count: u64,
            }

            impl MacPasteboardMainThreadBackend for SlowPollBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.polls.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(10));
                    self.change_count = self.change_count.saturating_add(1);
                    Ok(Some(MacClipboardSnapshot::text(
                        self.change_count,
                        "shared-change",
                        None,
                        10,
                    )))
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let polls = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(SlowPollBackend {
                    polls: Arc::clone(&polls),
                    change_count: 0,
                })
                .expect("所有者线程应能构造测试主线程边界");
            let first_client = server.client();
            let second_client = server.client();
            let first = thread::spawn(move || first_client.poll_change());
            let deadline = Instant::now() + Duration::from_secs(5);
            while server.queue.pending_len() < 1 {
                assert!(
                    Instant::now() < deadline,
                    "首个 PollChange 未在限定时间内入队"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let second = thread::spawn(move || second_client.poll_change());
            while server.metrics().merged_poll_requests == 0 {
                assert!(
                    Instant::now() < deadline,
                    "重复 PollChange 未在限定时间内合并"
                );
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                server.queue.pending_len(),
                1,
                "合并后的重复轮询不应占用额外队列槽位"
            );

            server.service_pending();
            let first_snapshot = first
                .join()
                .expect("首个后台轮询线程不应 panic")
                .expect("首个轮询应成功")
                .expect("首个轮询应收到共享快照");
            let second_snapshot = second
                .join()
                .expect("第二个后台轮询线程不应 panic")
                .expect("第二个轮询应成功")
                .expect("第二个轮询应收到共享快照");
            assert_eq!(first_snapshot, second_snapshot);
            assert_eq!(
                polls.load(Ordering::SeqCst),
                1,
                "重复 PollChange 只能触发一次后端读取"
            );
            let metrics = server.metrics();
            assert_eq!(metrics.merged_poll_requests, 1);
            assert_eq!(metrics.detected_changes, 1);
            let duration = metrics
                .last_change_duration
                .expect("检测到变化时必须记录主线程耗时");
            assert!(
                duration >= Duration::from_millis(5),
                "耗时记录应覆盖后端读取：{duration:?}"
            );
            let dispatch_duration = metrics
                .last_reply_dispatch_duration
                .expect("向等待方发送回复时必须记录分发耗时");
            assert!(
                metrics.max_reply_dispatch_duration >= dispatch_duration,
                "最大回复分发耗时应覆盖最近一次分发"
            );
        }

        /// 合并轮询的等待方必须有上限，并记录一次多回复分发耗时
        #[test]
        fn merged_poll_waiters_are_bounded_and_dispatch_cost_is_measured() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 统计合并轮询读取次数的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct CountingPollBackend {
                polls: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for CountingPollBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.polls.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(MacClipboardSnapshot::text(1, "shared", None, 1)))
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let polls = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(CountingPollBackend {
                    polls: Arc::clone(&polls),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let workers = (0..MAX_MERGED_POLL_WAITERS)
                .map(|_| {
                    let client = client.clone();
                    thread::spawn(move || client.poll_change_outcome())
                })
                .collect::<Vec<_>>();
            let deadline = Instant::now() + Duration::from_secs(5);
            let expected_merges = (MAX_MERGED_POLL_WAITERS - 1) as u64;
            while server.metrics().merged_poll_requests < expected_merges {
                assert!(
                    Instant::now() < deadline,
                    "合并轮询等待方未在限定时间内达到上限"
                );
                thread::sleep(Duration::from_millis(1));
            }

            let overflow_client = server.client();
            let overflow_error = thread::spawn(move || overflow_client.poll_change_outcome())
                .join()
                .expect("溢出轮询线程不应 panic")
                .expect_err("合并等待方达到上限后必须立即返回忙碌错误");
            assert_eq!(overflow_error.code, MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE);

            server.service_pending();
            for worker in workers {
                let outcome = worker
                    .join()
                    .expect("等待中的轮询线程不应 panic")
                    .expect("合并轮询应收到共享结果");
                assert!(matches!(outcome, MacClipboardPoll::Observed(_)));
            }
            assert_eq!(polls.load(Ordering::SeqCst), 1);
            let metrics = server.metrics();
            assert_eq!(metrics.merged_poll_requests, expected_merges);
            assert_eq!(metrics.detected_changes, 1);
            let dispatch = metrics
                .last_reply_dispatch_duration
                .expect("多等待方回复必须记录分发耗时");
            assert!(metrics.max_reply_dispatch_duration >= dispatch);
        }

        /// 失败轮询应记录后端与回复耗时，但不得计为检测到内容变化
        #[test]
        fn failed_poll_records_duration_without_detected_change() {
            use std::thread;

            /// 返回结构化轮询失败结果的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct FailedPollBackend;

            impl MacPasteboardMainThreadBackend for FailedPollBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    panic!("失败路径测试应覆盖结构化轮询入口")
                }

                fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
                    Ok(MacClipboardPoll::Failed {
                        error: native_size_limit_error(),
                        change_observed: true,
                        change_count: None,
                    })
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(FailedPollBackend)
                    .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || client.poll_change_outcome());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(Instant::now() < deadline, "失败轮询未在限定时间内返回");
                thread::sleep(Duration::from_millis(1));
            }
            let outcome = worker
                .join()
                .expect("失败轮询线程不应 panic")
                .expect("结构化失败应通过轮询结果返回");
            assert!(matches!(
                outcome,
                MacClipboardPoll::Failed {
                    error,
                    change_observed: true,
                    ..
                }
                    if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE
            ));
            let metrics = server.metrics();
            assert_eq!(metrics.detected_changes, 0);
            assert!(metrics.last_change_duration.is_some());
            assert_eq!(
                metrics.max_change_duration,
                metrics.last_change_duration.unwrap()
            );
            assert!(metrics.last_reply_dispatch_duration.is_some());
            assert!(
                metrics.max_reply_dispatch_duration
                    >= metrics.last_reply_dispatch_duration.unwrap()
            );
        }

        /// 轮询指标必须区分观察成功、丢弃、超限和普通失败
        #[test]
        fn poll_metrics_distinguish_observed_changes_from_failures_and_discards() {
            let queue = MainThreadClipboardQueue::new(
                8,
                MainThreadClipboardOwner::Specific(thread::current().id()),
            );
            queue.record_poll_change(
                Duration::from_millis(2),
                &Ok(MacClipboardPoll::Unsupported { change_count: 1 }),
            );
            queue.record_poll_change(
                Duration::from_millis(5),
                &Ok(MacClipboardPoll::Failed {
                    error: native_size_limit_error(),
                    change_observed: true,
                    change_count: None,
                }),
            );
            queue.record_poll_change(Duration::from_millis(9), &Err(native_bridge_failed()));
            queue.record_reply_dispatch(Duration::from_micros(12));
            let metrics = queue.metrics();
            assert_eq!(metrics.detected_changes, 0);
            assert_eq!(metrics.last_change_duration, Some(Duration::from_millis(9)));
            assert_eq!(metrics.max_change_duration, Duration::from_millis(9));
            assert_eq!(
                metrics.last_reply_dispatch_duration,
                Some(Duration::from_micros(12))
            );
            assert_eq!(
                metrics.max_reply_dispatch_duration,
                Duration::from_micros(12)
            );

            queue.record_poll_change(
                Duration::from_millis(1),
                &Ok(MacClipboardPoll::Observed(MacClipboardSnapshot::text(
                    2, "ok", None, 2,
                ))),
            );
            let metrics = queue.metrics();
            assert_eq!(metrics.detected_changes, 1);
            assert_eq!(metrics.last_change_duration, Some(Duration::from_millis(1)));
            assert_eq!(metrics.max_change_duration, Duration::from_millis(9));
        }

        /// 脱敏诊断行只能包含固定字段、计数和耗时，不得包含正文或路径
        #[test]
        fn redacted_metrics_line_contains_only_fixed_numeric_fields() {
            let metrics = MainThreadClipboardMetrics {
                serviced_requests: 7,
                merged_poll_requests: 3,
                detected_changes: 2,
                idle_ticks: 5,
                last_change_duration: Some(Duration::from_micros(123)),
                max_change_duration: Duration::from_micros(456),
                last_reply_dispatch_duration: Some(Duration::from_micros(78)),
                max_reply_dispatch_duration: Duration::from_micros(90),
            };

            let line = metrics.redacted_diagnostic_line();
            assert_eq!(
                line,
                "macos_clipboard_metrics serviced_requests=7 merged_poll_requests=3 detected_changes=2 idle_ticks=5 last_change_us=123 max_change_us=456 last_reply_dispatch_us=78 max_reply_dispatch_us=90"
            );
            assert!(!line.contains('/'));
        }

        /// 读取预算必须在物化 owned 字符串或字节前累计检查并在超限时失败关闭
        #[test]
        fn native_read_budget_rejects_values_over_total_limit_before_materializing() {
            let mut budget = NativeReadBudget::new(8);
            let text = NSString::from_str("abcd");
            assert_eq!(
                read_bounded_nsstring(&text, &mut budget).as_deref(),
                Some("abcd")
            );
            assert_eq!(budget.used_bytes(), 4);
            let data = NSData::with_bytes(&[1, 2, 3, 4, 5]);
            assert!(read_bounded_nsdata(&data, &mut budget).is_none());
            assert!(budget.exceeded());
            assert_eq!(budget.used_bytes(), 4, "超限值不得计入或进入 owned 内存");

            let mut string_budget = NativeReadBudget::new(4);
            let oversized_text = NSString::from_str("12345");
            assert!(read_bounded_nsstring(&oversized_text, &mut string_budget).is_none());
            assert!(string_budget.exceeded());
            assert_eq!(string_budget.used_bytes(), 0);
        }

        /// 类型名元数据预算必须按 String 容器尺寸计费并拒绝超过条目上限的数组
        #[test]
        fn metadata_budget_charges_string_containers_and_caps_entry_count() {
            let names = ["public.utf8-plain-text", "public.png"];
            let retained = names
                .iter()
                .map(|name| NSString::from_str(name))
                .collect::<Vec<_>>();
            let array = NSArray::from_retained_slice(&retained);
            let container_bytes = names.len() * std::mem::size_of::<String>();
            let content_bytes = names.iter().map(|name| name.len()).sum::<usize>();
            let mut exact = NativeReadBudget::new(container_bytes + content_bytes);
            assert_eq!(
                read_type_names_with_budget(&array, &mut exact).unwrap(),
                vec!["public.utf8-plain-text".to_owned(), "public.png".to_owned(),]
            );
            assert_eq!(exact.used_bytes(), container_bytes + content_bytes);

            let mut short = NativeReadBudget::new(container_bytes + content_bytes - 1);
            assert!(read_type_names_with_budget(&array, &mut short).is_none());
            assert!(short.exceeded());

            let too_many = (0..=MAX_PASTEBOARD_TYPE_ENTRIES)
                .map(|_| NSString::from_str(""))
                .collect::<Vec<_>>();
            let too_many = NSArray::from_retained_slice(&too_many);
            let mut capped = NativeReadBudget::new(MAX_PASTEBOARD_METADATA_BYTES);
            assert!(read_type_names_with_budget(&too_many, &mut capped).is_none());
            assert!(capped.exceeded());
            assert_eq!(
                capped.used_bytes(),
                0,
                "超过条目上限时不得先为容器计费或分配"
            );
        }

        /// 超限稳定快照必须返回大小上限错误并推进令牌，避免重复读取同一超限对象
        #[test]
        fn oversize_snapshot_surfaces_size_limit_once_and_advances_token() {
            /// 每次读取都返回超限错误的测试快照来源
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct OversizeSource {
                reads: usize,
                change_count: u64,
            }

            impl PasteboardSnapshotSource for OversizeSource {
                fn change_count(&mut self) -> Result<u64, PortError> {
                    Ok(self.change_count)
                }

                fn read_snapshot_content(&mut self) -> Result<SnapshotContentRead, PortError> {
                    self.reads += 1;
                    Err(native_size_limit_error())
                }

                fn read_source_app(&mut self) -> Option<SourceApp> {
                    panic!("超限读取不应继续读取来源应用")
                }
            }

            let mut source = OversizeSource {
                reads: 0,
                change_count: 2,
            };
            let mut last_change_count = 1;
            let error = poll_change_with_source(
                &mut source,
                &mut last_change_count,
                Duration::from_millis(50),
            )
            .expect_err("超限快照必须返回稳定错误");
            assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
            assert_eq!(last_change_count, 2);
            assert!(poll_change_with_source(
                &mut source,
                &mut last_change_count,
                Duration::from_millis(50),
            )
            .expect("已推进令牌的后续轮询不应报错")
            .is_none());
            assert_eq!(source.reads, 1, "同一超限对象不得被重复读取");
        }

        /// 队列达到容量上限时拒绝新请求，但重复 PollChange 仍可合并到已有请求
        #[test]
        fn full_queue_rejects_new_request_but_still_merges_poll_change() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use std::thread;

            /// 统计轮询次数并返回固定变化的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct CountingBackend {
                polls: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for CountingBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.polls.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(MacClipboardSnapshot::text(1, "merged", None, 1)))
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let polls = Arc::new(AtomicUsize::new(0));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(CountingBackend {
                    polls: Arc::clone(&polls),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let first_poll = {
                let client = client.clone();
                thread::spawn(move || client.poll_change())
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while server.queue.pending_len() < 1 {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            let writers = (0..server.queue.capacity.saturating_sub(1))
                .map(|index| {
                    let client = client.clone();
                    thread::spawn(move || client.write_text(&format!("queued-{index}")))
                })
                .collect::<Vec<_>>();
            while server.queue.pending_len() < server.queue.capacity {
                assert!(Instant::now() < deadline, "写回请求未在限定时间内填满队列");
                thread::sleep(Duration::from_millis(1));
            }

            let overflow_client = client.clone();
            let busy_error = thread::spawn(move || overflow_client.write_text("overflow"))
                .join()
                .expect("溢出请求线程不应 panic")
                .expect_err("队列已满时新请求必须立即返回忙碌错误");
            assert_eq!(busy_error.code, MAIN_THREAD_CLIPBOARD_BUSY_ERROR_CODE);

            let second_poll = {
                let client = client.clone();
                thread::spawn(move || client.poll_change())
            };
            while server.metrics().merged_poll_requests == 0 {
                assert!(Instant::now() < deadline, "队列满时 PollChange 仍应合并");
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(server.queue.pending_len(), server.queue.capacity);

            for _ in 0..server.queue.capacity {
                server.service_pending();
            }
            let first = first_poll
                .join()
                .expect("首个轮询线程不应 panic")
                .expect("首个轮询应成功");
            let second = second_poll
                .join()
                .expect("第二个轮询线程不应 panic")
                .expect("第二个轮询应成功");
            assert_eq!(first, second);
            assert_eq!(polls.load(Ordering::SeqCst), 1);
            for writer in writers {
                writer
                    .join()
                    .expect("写回线程不应 panic")
                    .expect("队列中的写回应成功");
            }
        }

        /// 旧式文件列表必须通过 AppKit 属性列表读取并受同一总预算约束
        #[test]
        fn legacy_filenames_property_list_is_extracted_with_budget() {
            use objc2::runtime::AnyObject;

            let first = NSString::from_str("/tmp/one.txt");
            let second = NSString::from_str("/tmp/two.png");
            let array = NSArray::from_retained_slice(&[
                Retained::<AnyObject>::from(first),
                Retained::<AnyObject>::from(second),
            ]);
            let mut budget = NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES);
            let paths =
                extract_legacy_file_paths(&array, &mut budget).expect("旧式文件列表读取不应失败");
            assert_eq!(
                paths,
                vec!["/tmp/one.txt".to_owned(), "/tmp/two.png".to_owned()]
            );

            let mut small_budget = NativeReadBudget::new(4);
            let error = extract_legacy_file_paths(&array, &mut small_budget)
                .expect_err("超预算路径列表必须失败关闭");
            assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
            assert!(small_budget.exceeded());
        }

        /// 旧式文件路径转换必须保留特殊字符，并把派生字段计入同一内容预算
        #[test]
        fn legacy_filenames_preserve_special_paths_and_charge_derived_fields() {
            use objc2::runtime::AnyObject;

            let raw_paths = [
                "/tmp/line\nbreak.txt",
                "/tmp/ leading.txt",
                "/tmp/trailing.txt ",
                "/tmp/back\\slash.txt",
            ];
            let objects = raw_paths
                .iter()
                .map(|path| Retained::<AnyObject>::from(NSString::from_str(path)))
                .collect::<Vec<_>>();
            let array = NSArray::from_retained_slice(&objects);
            let mut budget = NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES);
            let paths =
                extract_legacy_file_paths(&array, &mut budget).expect("旧式文件列表读取不应失败");
            assert_eq!(
                paths,
                raw_paths
                    .iter()
                    .map(|path| (*path).to_owned())
                    .collect::<Vec<_>>()
            );

            let mut representation_budget = NativeReadBudget::new(MAX_NATIVE_SNAPSHOT_BYTES);
            let representations = paths
                .iter()
                .map(|path| {
                    legacy_file_representation_with_budget(path, &mut representation_budget)
                })
                .collect::<Result<Vec<_>, _>>()
                .expect("特殊路径表示转换不应失败");
            assert_eq!(representations.len(), raw_paths.len());
            for (representation, raw_path) in representations.iter().zip(raw_paths) {
                let ClipboardRepresentation::File { name, uri, .. } = representation else {
                    panic!("旧式文件路径必须转换为文件表示");
                };
                assert_eq!(name, macos_legacy_file_name(raw_path));
                assert_eq!(uri, &macos_legacy_file_uri(raw_path));
                assert!(!uri.contains('\n'));
                assert!(!uri.contains('\\'));
            }

            let path = "/tmp/back\\slash.txt";
            let name = macos_legacy_file_name(path);
            let expected_bytes = name
                .len()
                .saturating_add(mime_type_for_name(name).unwrap().len())
                .saturating_add(macos_legacy_file_uri_len(path));
            let mut exact = NativeReadBudget::new(expected_bytes);
            let representation = legacy_file_representation_with_budget(path, &mut exact)
                .expect("精确预算应允许派生字段物化");
            assert_eq!(exact.used_bytes(), expected_bytes);
            assert!(matches!(
                representation,
                ClipboardRepresentation::File { name: ref value, mime_type: Some(ref mime), ref uri }
                    if value == "back\\slash.txt"
                        && mime == "text/plain"
                        && uri == "file:///tmp/back%5Cslash.txt"
            ));

            let mut too_small = NativeReadBudget::new(expected_bytes - 1);
            let error = legacy_file_representation_with_budget(path, &mut too_small)
                .expect_err("派生字段超过预算时必须失败关闭");
            assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
            assert!(too_small.exceeded());
        }

        /// public.file-url 的派生名称与 MIME 必须计入同一预算并在分配前失败关闭
        #[test]
        fn pasteboard_file_url_derived_fields_respect_small_budget() {
            let uri = "file:///tmp/Release%20Notes.pdf".to_owned();
            let raw_len = uri.len();
            let name_len = "Release Notes.pdf".len();
            let mime_len = "application/pdf".len();
            let expected = raw_len + name_len + mime_len;

            let budget = RefCell::new(NativeReadBudget::new(expected));
            assert!(budget.borrow_mut().charge(raw_len));
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.file-url".into()],
                |name| (name == "public.file-url").then(|| uri.clone()),
                |_| None,
                &mut values,
                &mut has_file,
                &budget,
            );
            assert!(has_file);
            assert_eq!(
                values,
                vec![ClipboardRepresentation::File {
                    name: "Release Notes.pdf".into(),
                    mime_type: Some("application/pdf".into()),
                    uri: uri.clone(),
                }]
            );
            assert_eq!(
                budget.borrow().used_bytes(),
                expected,
                "无需规范化的 file URL 不应为 URI 副本额外计费"
            );

            let too_small = RefCell::new(NativeReadBudget::new(expected - 1));
            assert!(too_small.borrow_mut().charge(raw_len));
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.file-url".into()],
                |name| (name == "public.file-url").then(|| uri.clone()),
                |_| None,
                &mut values,
                &mut has_file,
                &too_small,
            );
            assert!(values.is_empty(), "派生字段超预算时不得先分配表示");
            assert!(too_small.borrow().exceeded());
            assert_eq!(
                too_small.borrow().used_bytes(),
                raw_len + name_len,
                "超限的 MIME 不得计入已用预算，已分配的名称仍按实际占用计入"
            );
        }

        /// HTML 字节回退的 UTF-8 lossy 输出必须在分配前计入预算
        #[test]
        fn html_bytes_fallback_charges_lossy_output_before_allocation() {
            let raw = vec![0xFF_u8; 4];
            let lossy = "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}";
            assert_eq!(lossy.len(), 12);
            let expected = raw.len() + lossy.len();

            let budget = RefCell::new(NativeReadBudget::new(expected));
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.html".into()],
                |_| None,
                |name| {
                    if name != "public.html" || !budget.borrow_mut().charge(raw.len()) {
                        return None;
                    }
                    Some(raw.clone())
                },
                &mut values,
                &mut has_file,
                &budget,
            );
            assert_eq!(
                values,
                vec![ClipboardRepresentation::Html(lossy.to_owned())]
            );
            assert_eq!(budget.borrow().used_bytes(), expected);

            let too_small = RefCell::new(NativeReadBudget::new(expected - 1));
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.html".into()],
                |_| None,
                |name| {
                    if name != "public.html" || !too_small.borrow_mut().charge(raw.len()) {
                        return None;
                    }
                    Some(raw.clone())
                },
                &mut values,
                &mut has_file,
                &too_small,
            );
            assert!(values.is_empty(), "lossy 输出超预算时不得先分配字符串");
            assert!(too_small.borrow().exceeded());
            assert_eq!(
                too_small.borrow().used_bytes(),
                raw.len(),
                "超限 lossy 输出不得计入已用预算"
            );
        }

        /// 有效 UTF-8 的 HTML 字节回退必须复用读取缓冲区，不得重复计费或复制
        #[test]
        fn html_bytes_fallback_reuses_valid_utf8_buffer() {
            let raw = b"<p>ok</p>".to_vec();
            let budget = RefCell::new(NativeReadBudget::new(raw.len()));
            let mut values = Vec::new();
            let mut has_file = false;
            append_representations_from_pasteboard_item(
                &["public.html".into()],
                |_| None,
                |name| {
                    if name != "public.html" || !budget.borrow_mut().charge(raw.len()) {
                        return None;
                    }
                    Some(raw.clone())
                },
                &mut values,
                &mut has_file,
                &budget,
            );
            assert_eq!(
                values,
                vec![ClipboardRepresentation::Html("<p>ok</p>".into())]
            );
            assert_eq!(budget.borrow().used_bytes(), raw.len());
        }

        /// 旧式文件名扩展名比较不得为小写转换额外占用预算
        #[test]
        fn legacy_filename_uppercase_extension_fits_exact_derived_budget() {
            let path = "/tmp/REPORT.PDF";
            let name = macos_legacy_file_name(path);
            let expected_bytes = name
                .len()
                .saturating_add(mime_type_for_name(name).unwrap().len())
                .saturating_add(macos_legacy_file_uri_len(path));
            let mut exact = NativeReadBudget::new(expected_bytes);
            let representation = legacy_file_representation_with_budget(path, &mut exact)
                .expect("扩展名比较不应需要额外预算");
            assert!(matches!(
                representation,
                ClipboardRepresentation::File { mime_type: Some(mime), .. }
                    if mime == "application/pdf"
            ));
            assert_eq!(exact.used_bytes(), expected_bytes);
        }

        /// 所有者在自身线程同步调用 worker client 必须立即返回稳定错误而不是自死锁
        #[test]
        fn worker_client_rejects_owner_thread_synchronous_calls() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;

            /// 统计调用次数以验证线程归属的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct CountingBackend {
                calls: Arc<AtomicUsize>,
            }

            impl MacPasteboardMainThreadBackend for CountingBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let calls = Arc::new(AtomicUsize::new(0));
            let server = MacPasteboardMainThread::with_backend_on_current_thread(CountingBackend {
                calls: Arc::clone(&calls),
            })
            .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let started = Instant::now();
            let poll_error = client
                .poll_change()
                .expect_err("所有者线程同步轮询必须立即失败");
            let write_error = client
                .write_text("owned-text")
                .expect_err("所有者线程同步写回必须立即失败");
            let representations_error = client
                .write_representations(
                    &ClipboardRepresentations::default(),
                    clipboard_domain::PasteMode::Default,
                )
                .expect_err("所有者线程同步表示写回必须立即失败");
            let capabilities_error = client
                .request_capabilities()
                .expect_err("所有者线程能力请求必须立即失败");
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "所有者线程调用不得阻塞等待自身服务"
            );
            for error in [
                poll_error,
                write_error,
                representations_error,
                capabilities_error,
            ] {
                assert_eq!(error.code, MAIN_THREAD_CLIPBOARD_REENTRANT_ERROR_CODE);
            }
            let capabilities =
                <MacPasteboardWorkerClient as MacClipboardApi>::capabilities(&client);
            assert_eq!(
                capabilities,
                crate::macos::MacClipboardCapabilities::pending_probe()
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "所有者线程拒绝调用时不得触碰原生后端"
            );
        }

        /// 显式主线程命令必须在硬超时后终止子进程并返回稳定错误
        #[test]
        fn explicit_command_timeout_kills_child_and_returns_stable_error() {
            let started = Instant::now();
            let error = run_command_with_timeout("/bin/sleep", &["5"], Duration::from_millis(50))
                .expect_err("超时命令必须失败关闭");
            assert_eq!(error.code, "platform_command_timeout");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "超时命令未被及时终止：{:?}",
                started.elapsed()
            );
        }

        /// 记录写回事务与外部覆盖的测试后端状态
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        struct RevisionBridgeState {
            /// 当前粘贴板变化计数
            change_count: u64,
            /// 仍允许成功的写回次数
            successful_writes_remaining: usize,
            /// 已执行的文本写回次数
            text_writes: usize,
            /// 已执行的表示写回次数
            representation_writes: usize,
            /// 模拟写回完成后立即发生的外部覆盖计数
            overwrite_after_write: Option<u64>,
        }

        /// 在写回回复中返回事务后精确计数的主线程测试后端
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        struct RevisionBridgeBackend {
            /// 后端共享状态
            state: Arc<Mutex<RevisionBridgeState>>,
        }

        impl RevisionBridgeBackend {
            /// 执行一次模拟写回并在同一事务内返回写回后的精确计数
            ///
            /// @param representation 是否写回内容表示
            /// @return 写回完成后的精确变化计数
            /// @throws PortError 剩余成功写回次数耗尽时返回
            fn perform_write(&mut self, representation: bool) -> Result<Option<u64>, PortError> {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.successful_writes_remaining == 0 {
                    return Err(PortError::new(
                        "clipboard_write_failed",
                        "模拟主线程写回失败",
                    ));
                }
                state.successful_writes_remaining -= 1;
                if representation {
                    state.representation_writes += 1;
                } else {
                    state.text_writes += 1;
                }
                state.change_count = state.change_count.saturating_add(1);
                let after_count = state.change_count;
                if let Some(overwrite) = state.overwrite_after_write {
                    state.change_count = overwrite;
                }
                Ok(Some(after_count))
            }
        }

        impl MacPasteboardMainThreadBackend for RevisionBridgeBackend {
            fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                Ok(None)
            }

            fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                self.perform_write(false).map(|_| ())
            }

            fn write_text_with_revision(&mut self, _text: &str) -> Result<Option<u64>, PortError> {
                self.perform_write(false)
            }

            fn write_representations(
                &mut self,
                _representations: &ClipboardRepresentations,
                _mode: clipboard_domain::PasteMode,
            ) -> Result<(), PortError> {
                self.perform_write(true).map(|_| ())
            }

            fn write_representations_with_revision(
                &mut self,
                _representations: &ClipboardRepresentations,
                _mode: clipboard_domain::PasteMode,
            ) -> Result<Option<u64>, PortError> {
                self.perform_write(true)
            }

            fn current_change_count(&mut self) -> Option<u64> {
                Some(
                    self.state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .change_count,
                )
            }

            fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                crate::macos::MacClipboardCapabilities::available()
            }
        }

        /// 经主线程桥接的文本写回应在写回回复中返回精确变化计数
        #[test]
        fn worker_client_text_write_reports_exact_change_count_through_adapter() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 7,
                successful_writes_remaining: 1,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: Some(42),
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RevisionBridgeBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let record = clipboard_domain::ClipRecord {
                    id: 1,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "owned-text".into(),
                    plain_text: Some("owned-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                adapter
                    .write(&record, clipboard_domain::PasteMode::Default)
                    .expect("文本写回应成功");
                adapter.last_write_revision()
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "主线程桥接写回未在限定时间内完成"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let revision = worker.join().expect("后台写回线程不应 panic");
            assert_eq!(
                revision,
                Some(8),
                "文本写回必须记录主线程事务返回的精确 changeCount"
            );
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.change_count, 42);
            assert_eq!(state.text_writes, 1);
            assert_eq!(state.representation_writes, 0);
        }

        /// 经主线程桥接的表示写回应返回写回事务内的精确变化计数
        #[test]
        fn worker_client_representation_write_reports_exact_change_count_through_adapter() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 10,
                successful_writes_remaining: 1,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: Some(77),
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RevisionBridgeBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let record = clipboard_domain::ClipRecord {
                    id: 2,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "rich-text".into(),
                    plain_text: Some("rich-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                let representations = ClipboardRepresentations::new([
                    ClipboardRepresentation::PlainText("rich-text".into()),
                    ClipboardRepresentation::Html("<strong>rich-text</strong>".into()),
                ]);
                adapter
                    .write_representations(
                        &record,
                        &representations,
                        clipboard_domain::PasteMode::Default,
                    )
                    .expect("表示写回应成功");
                adapter.last_write_revision()
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "主线程桥接表示写回未在限定时间内完成"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let revision = worker.join().expect("后台表示写回线程不应 panic");
            assert_eq!(
                revision,
                Some(11),
                "表示写回必须记录写回事务返回的精确 changeCount"
            );
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.change_count, 77);
            assert_eq!(state.text_writes, 0);
            assert_eq!(state.representation_writes, 1);
        }

        /// 写回失败必须返回稳定错误并清除此前记录的成功 revision
        #[test]
        fn worker_client_failed_write_clears_revision_and_does_not_fabricate_count() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 20,
                successful_writes_remaining: 1,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: Some(55),
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RevisionBridgeBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let record = clipboard_domain::ClipRecord {
                    id: 3,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "retry-text".into(),
                    plain_text: Some("retry-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                adapter
                    .write(&record, clipboard_domain::PasteMode::Default)
                    .expect("第一次文本写回应成功");
                let first_revision = adapter.last_write_revision();
                let error = adapter
                    .write(&record, clipboard_domain::PasteMode::Default)
                    .expect_err("第二次文本写回应失败");
                (first_revision, error.code, adapter.last_write_revision())
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "主线程桥接失败写回未在限定时间内完成"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let (first_revision, error_code, revision_after_failure) =
                worker.join().expect("后台失败写回线程不应 panic");
            assert_eq!(first_revision, Some(21));
            assert_eq!(error_code, "clipboard_write_failed");
            assert_eq!(
                revision_after_failure, None,
                "写回失败后不得保留旧 revision 或伪造新计数"
            );
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.change_count, 55);
            assert_eq!(state.text_writes, 1);
            assert_eq!(state.representation_writes, 0);
        }

        /// 空表示写回必须保持回退纯文本语义并返回该次文本写回的精确计数
        #[test]
        fn worker_client_empty_representations_fall_back_to_text_revision() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 30,
                successful_writes_remaining: 1,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: Some(88),
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RevisionBridgeBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let record = clipboard_domain::ClipRecord {
                    id: 4,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "fallback-text".into(),
                    plain_text: Some("fallback-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                adapter
                    .write_representations(
                        &record,
                        &ClipboardRepresentations::default(),
                        clipboard_domain::PasteMode::Default,
                    )
                    .expect("空表示写回应回退纯文本并成功");
                adapter.last_write_revision()
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "空表示回退写回未在限定时间内完成"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let revision = worker.join().expect("后台空表示写回线程不应 panic");
            assert_eq!(revision, Some(31));
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.change_count, 88);
            assert_eq!(state.text_writes, 1);
            assert_eq!(state.representation_writes, 0);
        }

        /// 缺少纯文本表示时必须保持稳定错误语义且清除此前成功 revision
        #[test]
        fn worker_client_missing_plain_text_clears_revision_without_backend_write() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 40,
                successful_writes_remaining: 1,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: None,
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(RevisionBridgeBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let valid_record = clipboard_domain::ClipRecord {
                    id: 5,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "valid-text".into(),
                    plain_text: Some("valid-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                adapter
                    .write(&valid_record, clipboard_domain::PasteMode::Default)
                    .expect("有效文本写回应成功");
                let first_revision = adapter.last_write_revision();
                let mut unsupported_record = valid_record;
                unsupported_record.plain_text = None;
                let error = adapter
                    .write(&unsupported_record, clipboard_domain::PasteMode::Default)
                    .expect_err("缺少纯文本表示时写回必须失败");
                (first_revision, error.code, adapter.last_write_revision())
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(
                    Instant::now() < deadline,
                    "缺少纯文本表示的写回未在限定时间内结束"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let (first_revision, error_code, revision_after_failure) =
                worker.join().expect("后台不支持写回线程不应 panic");
            assert_eq!(first_revision, Some(41));
            assert_eq!(error_code, "plain_text_unavailable");
            assert_eq!(revision_after_failure, None);
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.change_count, 41);
            assert_eq!(state.text_writes, 1);
            assert_eq!(state.representation_writes, 0);
        }

        /// 未覆盖新入口的后端仍应通过计数查询兼容真实监听器写回语义
        #[test]
        fn worker_client_uses_backend_current_count_when_write_revision_is_not_overridden() {
            use crate::macos::MacTextClipboardAdapter;
            use crate::ClipboardPort;
            use std::thread;

            /// 仅通过计数查询提供写回版本的测试后端
            ///
            /// @author LumaClip Contributors
            /// @since 2026-12-28
            struct CountingOnlyBackend {
                state: Arc<Mutex<RevisionBridgeState>>,
            }

            impl MacPasteboardMainThreadBackend for CountingOnlyBackend {
                fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
                    Ok(None)
                }

                fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.text_writes += 1;
                    state.change_count = state.change_count.saturating_add(1);
                    Ok(())
                }

                fn write_representations(
                    &mut self,
                    _representations: &ClipboardRepresentations,
                    _mode: clipboard_domain::PasteMode,
                ) -> Result<(), PortError> {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.representation_writes += 1;
                    state.change_count = state.change_count.saturating_add(1);
                    Ok(())
                }

                fn current_change_count(&mut self) -> Option<u64> {
                    Some(
                        self.state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .change_count,
                    )
                }

                fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
                    crate::macos::MacClipboardCapabilities::available()
                }
            }

            let state = Arc::new(Mutex::new(RevisionBridgeState {
                change_count: 1,
                successful_writes_remaining: 2,
                text_writes: 0,
                representation_writes: 0,
                overwrite_after_write: None,
            }));
            let mut server =
                MacPasteboardMainThread::with_backend_on_current_thread(CountingOnlyBackend {
                    state: Arc::clone(&state),
                })
                .expect("所有者线程应能构造测试主线程边界");
            let client = server.client();
            let worker = thread::spawn(move || {
                let mut adapter = MacTextClipboardAdapter::new(client);
                let record = clipboard_domain::ClipRecord {
                    id: 6,
                    kind: clipboard_domain::ClipKind::Text,
                    preview: "compat-text".into(),
                    plain_text: Some("compat-text".into()),
                    source_app: None,
                    created_at_ms: 0,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                };
                adapter
                    .write(&record, clipboard_domain::PasteMode::Default)
                    .expect("兼容文本写回应成功");
                let text_revision = adapter.last_write_revision();
                let representations =
                    ClipboardRepresentations::new([ClipboardRepresentation::PlainText(
                        "compat-text".into(),
                    )]);
                adapter
                    .write_representations(
                        &record,
                        &representations,
                        clipboard_domain::PasteMode::Default,
                    )
                    .expect("兼容表示写回应成功");
                (text_revision, adapter.last_write_revision())
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() {
                server.service_pending();
                assert!(Instant::now() < deadline, "兼容后端写回未在限定时间内完成");
                thread::sleep(Duration::from_millis(1));
            }
            let (text_revision, representation_revision) =
                worker.join().expect("后台兼容写回线程不应 panic");
            assert_eq!(text_revision, Some(2));
            assert_eq!(representation_revision, Some(3));
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(state.text_writes, 1);
            assert_eq!(state.representation_writes, 1);
        }
    }

    /// 通过 AppleScript 向恢复的 macOS 应用发送 Command+V
    ///
    /// 通过 System Events 注入按键，失败时返回系统错误消息
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandAutoPaste;

    impl AutoPastePort for MacCommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run_command_with_timeout(
                "osascript",
                &[
                    "-e",
                    "tell application \"System Events\" to keystroke \"v\" using command down",
                ],
                Duration::from_secs(5),
            )
            .map_err(|error| PortError::new("auto_paste_failed", error.message))
        }
    }

    /// macOS 原生剪切板边界的兼容别名
    pub type MacNativeBoundary = MacCommandClipboard;

    /// macOS 原生全局快捷键边界
    ///
    /// 当前宿主没有系统消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandGlobalHotkey;

    impl GlobalHotkeyPort for MacCommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = command_available("osascript");
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "macOS 原生热键端口等待宿主消息循环接入",
            ))
        }
    }
}

/// 非 macOS 构建的适配器边界
///
/// 本机测试使用 fake API，不链接任何 AppKit 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(target_os = "macos"))]
pub mod native {
    /// 非 macOS 平台边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct MacNativeBoundary;
}
