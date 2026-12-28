#![forbid(unsafe_code)]

#[derive(Clone, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipKind {
    Text,
    Html,
    Image,
    FileUri,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensitiveState {
    Normal,
    Excluded,
    PendingReview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceApp {
    pub process_name: String,
    pub display_name: Option<String>,
}

/// 历史检索时的固定状态筛选条件
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PinnedFilter {
    /// 同时包含固定与非固定条目
    #[default]
    All,
    /// 仅包含固定条目
    PinnedOnly,
    /// 仅包含非固定条目
    UnpinnedOnly,
}

impl PinnedFilter {
    /// 判断指定固定状态是否满足当前筛选条件
    ///
    /// @param pinned 条目是否已固定
    /// @return 满足筛选条件时返回 `true`
    pub fn matches(self, pinned: bool) -> bool {
        match self {
            Self::All => true,
            Self::PinnedOnly => pinned,
            Self::UnpinnedOnly => !pinned,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub text: String,
    pub offset: u32,
    pub limit: u32,
    pub kind: Option<ClipKind>,
    pub pinned_filter: PinnedFilter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPage {
    pub items: Vec<ClipRecord>,
    pub total: u32,
    pub next_offset: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiCommand {
    Search(SearchQuery),
    Select {
        id: i64,
        mode: PasteMode,
    },
    TogglePinned {
        id: i64,
    },
    Delete {
        id: i64,
    },
    DeleteMany {
        ids: Vec<i64>,
    },
    /// 撤销最近一次单条或批量删除
    UndoDelete,
    ClearHistory,
    /// 请求显示清空全部历史的确认状态
    ClearAll,
    /// 在确认状态下清除全部历史
    ConfirmClearAll,
    /// 取消清空全部历史的确认状态
    CancelClearAll,
    PauseCapture {
        paused: bool,
    },
    /// 设置来源应用的持久忽略状态
    SetSourceAppIgnored {
        process_name: String,
        ignored: bool,
    },
    ClosePicker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteMode {
    Default,
    PlainText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

impl ErrorCode {
    /// 全部领域错误码变体列表，供穷举本地化与契约测试使用
    pub const ALL: &'static [Self] = &[
        Self::AutoPasteFailed,
        Self::AutoPasteUnavailable,
        Self::BlockingPathForbidden,
        Self::CaptureActorCaptureQueueFull,
        Self::CaptureActorInputChannelClosed,
        Self::CaptureUnsupported,
        Self::ClearAllConfirmationRequired,
        Self::ClipNotFound,
        Self::ClipboardChangeMonitorUnavailable,
        Self::ClipboardChangedDuringRead,
        Self::ClipboardIdle,
        Self::ClipboardReadFailed,
        Self::ClipboardSizeLimitExceeded,
        Self::ClipboardUnavailable,
        Self::ClipboardWriteFailed,
        Self::ClipboardWriteProtocolViolation,
        Self::ClipboardWriteUnavailable,
        Self::ForegroundCaptureFailed,
        Self::ForegroundRestoreFailed,
        Self::ForegroundUnavailable,
        Self::HistoryDecodeFailed,
        Self::HistoryDeleteFailed,
        Self::HistoryMirrorAborted,
        Self::HistoryOpenFailed,
        Self::HistoryReadFailed,
        Self::HistoryRecovered,
        Self::HistorySearchFailed,
        Self::HistoryUnavailable,
        Self::HistoryWriteFailed,
        Self::HotkeyConflict,
        Self::HotkeyInvalid,
        Self::HotkeyRegistrationFailed,
        Self::HotkeyUnavailable,
        Self::MacosClipboardReadFailed,
        Self::MarkUsedFailed,
        Self::NativeClipboardUnavailable,
        Self::NativePasteboardUnavailable,
        Self::PlatformCommandFailed,
        Self::PlatformCommandTimeout,
        Self::PlainTextUnavailable,
        Self::RichRejected,
        Self::SettingsCorrupt,
        Self::SettingsReadFailed,
        Self::SettingsVersionUnsupported,
        Self::SettingsWriteFailed,
        Self::SourceAppInvalid,
        Self::SourceIgnoreUnsupported,
        Self::StartupDegraded,
        Self::ThumbnailDegraded,
        Self::ThumbnailGenerationUnavailable,
        Self::ThumbnailQueueFull,
        Self::ThumbnailScheduleFailed,
        Self::Unsupported,
        Self::WaylandPortalEventStream,
        Self::WindowGone,
        Self::Unknown,
    ];

    /// 返回对应的稳定小写蛇形错误码
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AutoPasteFailed => "auto_paste_failed",
            Self::AutoPasteUnavailable => "auto_paste_unavailable",
            Self::BlockingPathForbidden => "blocking_path_forbidden",
            Self::CaptureActorCaptureQueueFull => "capture_actor_capture_queue_full",
            Self::CaptureActorInputChannelClosed => "capture_actor_input_channel_closed",
            Self::CaptureUnsupported => "capture_unsupported",
            Self::ClearAllConfirmationRequired => "clear_all_confirmation_required",
            Self::ClipNotFound => "clip_not_found",
            Self::ClipboardChangeMonitorUnavailable => "clipboard_change_monitor_unavailable",
            Self::ClipboardChangedDuringRead => "clipboard_changed_during_read",
            Self::ClipboardIdle => "clipboard_idle",
            Self::ClipboardReadFailed => "clipboard_read_failed",
            Self::ClipboardSizeLimitExceeded => "clipboard_size_limit_exceeded",
            Self::ClipboardUnavailable => "clipboard_unavailable",
            Self::ClipboardWriteFailed => "clipboard_write_failed",
            Self::ClipboardWriteProtocolViolation => "clipboard_write_protocol_violation",
            Self::ClipboardWriteUnavailable => "clipboard_write_unavailable",
            Self::ForegroundCaptureFailed => "foreground_capture_failed",
            Self::ForegroundRestoreFailed => "foreground_restore_failed",
            Self::ForegroundUnavailable => "foreground_unavailable",
            Self::HistoryDecodeFailed => "history_decode_failed",
            Self::HistoryDeleteFailed => "history_delete_failed",
            Self::HistoryMirrorAborted => "history_mirror_aborted",
            Self::HistoryOpenFailed => "history_open_failed",
            Self::HistoryReadFailed => "history_read_failed",
            Self::HistoryRecovered => "history_recovered",
            Self::HistorySearchFailed => "history_search_failed",
            Self::HistoryUnavailable => "history_unavailable",
            Self::HistoryWriteFailed => "history_write_failed",
            Self::HotkeyConflict => "hotkey_conflict",
            Self::HotkeyInvalid => "hotkey_invalid",
            Self::HotkeyRegistrationFailed => "hotkey_registration_failed",
            Self::HotkeyUnavailable => "hotkey_unavailable",
            Self::MacosClipboardReadFailed => "macos_clipboard_read_failed",
            Self::MarkUsedFailed => "mark_used_failed",
            Self::NativeClipboardUnavailable => "native_clipboard_unavailable",
            Self::NativePasteboardUnavailable => "native_pasteboard_unavailable",
            Self::PlatformCommandFailed => "platform_command_failed",
            Self::PlatformCommandTimeout => "platform_command_timeout",
            Self::PlainTextUnavailable => "plain_text_unavailable",
            Self::RichRejected => "rich_rejected",
            Self::SettingsCorrupt => "settings_corrupt",
            Self::SettingsReadFailed => "settings_read_failed",
            Self::SettingsVersionUnsupported => "settings_version_unsupported",
            Self::SettingsWriteFailed => "settings_write_failed",
            Self::SourceAppInvalid => "source_app_invalid",
            Self::SourceIgnoreUnsupported => "source_ignore_unsupported",
            Self::StartupDegraded => "startup_degraded",
            Self::ThumbnailDegraded => "thumbnail_degraded",
            Self::ThumbnailGenerationUnavailable => "thumbnail_generation_unavailable",
            Self::ThumbnailQueueFull => "thumbnail_queue_full",
            Self::ThumbnailScheduleFailed => "thumbnail_schedule_failed",
            Self::Unsupported => "unsupported",
            Self::WaylandPortalEventStream => "wayland_portal_event_stream",
            Self::WindowGone => "window_gone",
            Self::Unknown => "unknown_error",
        }
    }

    /// 仅识别已知稳定错误码，未匹配时返回 `None`
    pub fn from_known_code(code: &str) -> Option<Self> {
        match code.trim() {
            "auto_paste_failed" => Some(Self::AutoPasteFailed),
            "auto_paste_unavailable" => Some(Self::AutoPasteUnavailable),
            "blocking_path_forbidden" => Some(Self::BlockingPathForbidden),
            "capture_actor_capture_queue_full" => Some(Self::CaptureActorCaptureQueueFull),
            "capture_actor_input_channel_closed" => Some(Self::CaptureActorInputChannelClosed),
            "capture_unsupported" => Some(Self::CaptureUnsupported),
            "clear_all_confirmation_required" => Some(Self::ClearAllConfirmationRequired),
            "clip_not_found" => Some(Self::ClipNotFound),
            "clipboard_change_monitor_unavailable" => Some(Self::ClipboardChangeMonitorUnavailable),
            "clipboard_changed_during_read" => Some(Self::ClipboardChangedDuringRead),
            "clipboard_idle" => Some(Self::ClipboardIdle),
            "clipboard_read_failed" => Some(Self::ClipboardReadFailed),
            "clipboard_size_limit_exceeded" => Some(Self::ClipboardSizeLimitExceeded),
            "clipboard_unavailable" => Some(Self::ClipboardUnavailable),
            "clipboard_write_failed" => Some(Self::ClipboardWriteFailed),
            "clipboard_write_protocol_violation" => Some(Self::ClipboardWriteProtocolViolation),
            "clipboard_write_unavailable" => Some(Self::ClipboardWriteUnavailable),
            "foreground_capture_failed" => Some(Self::ForegroundCaptureFailed),
            "foreground_restore_failed" => Some(Self::ForegroundRestoreFailed),
            "foreground_unavailable" => Some(Self::ForegroundUnavailable),
            "history_decode_failed" => Some(Self::HistoryDecodeFailed),
            "history_delete_failed" => Some(Self::HistoryDeleteFailed),
            "history_mirror_aborted" => Some(Self::HistoryMirrorAborted),
            "history_open_failed" => Some(Self::HistoryOpenFailed),
            "history_read_failed" => Some(Self::HistoryReadFailed),
            "history_recovered" => Some(Self::HistoryRecovered),
            "history_search_failed" => Some(Self::HistorySearchFailed),
            "history_unavailable" => Some(Self::HistoryUnavailable),
            "history_write_failed" => Some(Self::HistoryWriteFailed),
            "hotkey_conflict" => Some(Self::HotkeyConflict),
            "hotkey_invalid" => Some(Self::HotkeyInvalid),
            "hotkey_registration_failed" => Some(Self::HotkeyRegistrationFailed),
            "hotkey_unavailable" => Some(Self::HotkeyUnavailable),
            "macos_clipboard_read_failed" => Some(Self::MacosClipboardReadFailed),
            "mark_used_failed" => Some(Self::MarkUsedFailed),
            "native_clipboard_unavailable" => Some(Self::NativeClipboardUnavailable),
            "native_pasteboard_unavailable" => Some(Self::NativePasteboardUnavailable),
            "platform_command_failed" => Some(Self::PlatformCommandFailed),
            "platform_command_timeout" => Some(Self::PlatformCommandTimeout),
            "plain_text_unavailable" => Some(Self::PlainTextUnavailable),
            "rich_rejected" => Some(Self::RichRejected),
            "settings_corrupt" => Some(Self::SettingsCorrupt),
            "settings_read_failed" => Some(Self::SettingsReadFailed),
            "settings_version_unsupported" => Some(Self::SettingsVersionUnsupported),
            "settings_write_failed" => Some(Self::SettingsWriteFailed),
            "source_app_invalid" => Some(Self::SourceAppInvalid),
            "source_ignore_unsupported" => Some(Self::SourceIgnoreUnsupported),
            "startup_degraded" => Some(Self::StartupDegraded),
            "thumbnail_degraded" => Some(Self::ThumbnailDegraded),
            "thumbnail_generation_unavailable" => Some(Self::ThumbnailGenerationUnavailable),
            "thumbnail_queue_full" => Some(Self::ThumbnailQueueFull),
            "thumbnail_schedule_failed" => Some(Self::ThumbnailScheduleFailed),
            "unsupported" => Some(Self::Unsupported),
            "wayland_portal_event_stream" => Some(Self::WaylandPortalEventStream),
            "window_gone" => Some(Self::WindowGone),
            "unknown_error" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// 将外部稳定错误码字符串收敛为强类型枚举，未知或不可信输入映射为 `ErrorCode::Unknown`
    pub fn from_code(code: &str) -> Self {
        Self::from_known_code(code).unwrap_or(Self::Unknown)
    }
}

impl core::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PasteFailureReason {
    /// 需要 macOS Accessibility 辅助功能授权
    AccessibilityRequired,
    /// 权限不足
    PermissionDenied,
    /// 自动化命令或 System Events 不可用
    AutomationUnavailable,
    /// 未捕获可恢复的原前台目标
    ForegroundTargetMissing,
    /// 原前台窗口或应用已关闭/退出
    ForegroundWindowGone,
    /// 无法恢复或激活原前台窗口
    ForegroundRestoreFailed,
    /// 当前平台不提供可靠的前台窗口恢复能力
    ForegroundUnavailable,
    /// Wayland 安全策略不保证自动粘贴
    WaylandUnsupported,
    /// 当前平台未接入或无法使用自动粘贴后端
    AutoPasteUnavailable,
    /// 自动粘贴命令执行失败
    AutoPasteFailed,
    /// 未知或未分类的粘贴失败原因
    Unknown,
}

impl PasteFailureReason {
    /// 全部自动粘贴失败原因变体列表，供穷举本地化与契约测试使用
    pub const ALL: &'static [Self] = &[
        Self::AccessibilityRequired,
        Self::PermissionDenied,
        Self::AutomationUnavailable,
        Self::ForegroundTargetMissing,
        Self::ForegroundWindowGone,
        Self::ForegroundRestoreFailed,
        Self::ForegroundUnavailable,
        Self::WaylandUnsupported,
        Self::AutoPasteUnavailable,
        Self::AutoPasteFailed,
        Self::Unknown,
    ];

    /// 返回对应的稳定小写蛇形原因码
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AccessibilityRequired => "accessibility_required",
            Self::PermissionDenied => "permission_denied",
            Self::AutomationUnavailable => "automation_unavailable",
            Self::ForegroundTargetMissing => "foreground_target_missing",
            Self::ForegroundWindowGone => "foreground_window_gone",
            Self::ForegroundRestoreFailed => "foreground_restore_failed",
            Self::ForegroundUnavailable => "foreground_unavailable",
            Self::WaylandUnsupported => "wayland_unsupported",
            Self::AutoPasteUnavailable => "auto_paste_unavailable",
            Self::AutoPasteFailed => "auto_paste_failed",
            Self::Unknown => "unknown_paste_failure",
        }
    }

    /// 将稳定原因码映射为强类型枚举，未知输入映射为 `PasteFailureReason::Unknown`
    pub fn from_code(code: &str) -> Self {
        match code.trim() {
            "accessibility_required" => Self::AccessibilityRequired,
            "permission_denied" => Self::PermissionDenied,
            "automation_unavailable" => Self::AutomationUnavailable,
            "foreground_target_missing" => Self::ForegroundTargetMissing,
            "foreground_window_gone" | "window_gone" => Self::ForegroundWindowGone,
            "foreground_restore_failed" => Self::ForegroundRestoreFailed,
            "foreground_unavailable" => Self::ForegroundUnavailable,
            "wayland_unsupported" => Self::WaylandUnsupported,
            "auto_paste_unavailable" => Self::AutoPasteUnavailable,
            "auto_paste_failed" => Self::AutoPasteFailed,
            "unknown_paste_failure" => Self::Unknown,
            _ => Self::Unknown,
        }
    }
}

impl core::fmt::Display for PasteFailureReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiEvent {
    SearchPage(SearchPage),
    ClipboardAdded(ClipRecord),
    ClipboardUpdated(ClipRecord),
    ClipboardDeleted {
        id: i64,
    },
    /// 已从删除快照恢复的历史条目
    ClipboardRestored(ClipRecord),
    /// 最近一次删除可撤销及其条目数量
    DeleteUndoAvailable {
        count: usize,
    },
    /// 当前不存在可用的删除撤销
    DeleteUndoUnavailable,
    /// 最近一次删除撤销已完成及其恢复数量
    DeleteUndoCompleted {
        count: usize,
    },
    ClipboardWriteCompleted {
        id: i64,
    },
    /// 要求界面明确确认清空全部历史
    ClearAllConfirmationRequired,
    /// 清空全部历史的确认状态已取消
    ClearAllConfirmationCancelled,
    PasteCompleted {
        id: i64,
    },
    PasteFailed {
        id: i64,
        reason: PasteFailureReason,
    },
    CaptureStateChanged {
        paused: bool,
    },
    /// 来源应用忽略状态已更新
    SourceAppIgnoreChanged {
        process_name: String,
        ignored: bool,
    },
    /// 已忽略来源应用的完整规范化列表已更新（确定性升序）
    IgnoredSourceAppsChanged {
        apps: Vec<String>,
    },
    Error {
        code: ErrorCode,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_command_keeps_pagination_and_filter_contract() {
        let query = SearchQuery {
            text: "rust".into(),
            offset: 20,
            limit: 50,
            kind: Some(ClipKind::Html),
            pinned_filter: PinnedFilter::PinnedOnly,
        };
        let command = UiCommand::Search(query.clone());

        assert_eq!(command, UiCommand::Search(query));
        assert_eq!(PinnedFilter::default(), PinnedFilter::All);
        assert!(PinnedFilter::All.matches(true));
        assert!(PinnedFilter::All.matches(false));
        assert!(PinnedFilter::PinnedOnly.matches(true));
        assert!(!PinnedFilter::PinnedOnly.matches(false));
        assert!(!PinnedFilter::UnpinnedOnly.matches(true));
        assert!(PinnedFilter::UnpinnedOnly.matches(false));
    }

    #[test]
    fn sensitive_state_is_explicit() {
        let record = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "password".into(),
            plain_text: Some("password".into()),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Excluded,
        };

        assert_eq!(record.sensitive, SensitiveState::Excluded);
    }

    #[test]
    fn error_code_round_trips_and_rejects_untrusted_strings() {
        let mut seen = std::collections::HashSet::new();
        for &code in ErrorCode::ALL {
            assert!(
                seen.insert(code.as_str()),
                "duplicate ErrorCode string: {}",
                code.as_str()
            );
            assert_eq!(ErrorCode::from_code(code.as_str()), code);
            assert_eq!(ErrorCode::from_known_code(code.as_str()), Some(code));
            assert_eq!(code.to_string(), code.as_str());
        }
        assert_eq!(
            ErrorCode::from_known_code("/Users/secret clipboard-body"),
            None
        );
        assert_eq!(
            ErrorCode::from_code("/Users/secret clipboard-body"),
            ErrorCode::Unknown
        );
        assert_eq!(
            ErrorCode::from_code("dependency_failure"),
            ErrorCode::Unknown
        );
    }

    #[test]
    fn paste_failure_reason_round_trips_and_rejects_untrusted_strings() {
        let mut seen = std::collections::HashSet::new();
        for &reason in PasteFailureReason::ALL {
            assert!(
                seen.insert(reason.as_str()),
                "duplicate PasteFailureReason string: {}",
                reason.as_str()
            );
            assert_eq!(PasteFailureReason::from_code(reason.as_str()), reason);
            assert_eq!(reason.to_string(), reason.as_str());
        }
        assert_eq!(
            PasteFailureReason::from_code("window_gone"),
            PasteFailureReason::ForegroundWindowGone
        );
        assert_eq!(
            PasteFailureReason::from_code("权限不足"),
            PasteFailureReason::Unknown
        );
        assert_eq!(
            PasteFailureReason::from_code("/Users/secret"),
            PasteFailureReason::Unknown
        );
    }
}

pub mod fixtures {
    use super::{ClipKind, ClipRecord, SensitiveState, SourceApp};

    /// Generates deterministic records for framework comparison and performance tests.
    pub fn generate_records(count: usize) -> Vec<ClipRecord> {
        (0..count)
            .map(|index| {
                let kind = match index % 20 {
                    0..=13 => ClipKind::Text,
                    14..=15 => ClipKind::Html,
                    16 => ClipKind::Image,
                    _ => ClipKind::FileUri,
                };
                let sensitive = if index % 97 == 0 {
                    SensitiveState::Excluded
                } else if index % 53 == 0 {
                    SensitiveState::PendingReview
                } else {
                    SensitiveState::Normal
                };
                let process_name = match index % 5 {
                    0 => "code",
                    1 => "browser",
                    2 => "terminal",
                    3 => "design-tool",
                    _ => "notes",
                };
                let preview = match kind {
                    ClipKind::Text => {
                        format!("Clipboard item {index} — Rust and TypeScript preview")
                    }
                    ClipKind::Html => format!("<p>Clipboard HTML item {index}</p>"),
                    ClipKind::Image => format!("image://clipboard/{index}"),
                    ClipKind::FileUri => format!("file:///tmp/clipboard-item-{index}"),
                };

                ClipRecord {
                    id: index as i64 + 1,
                    kind,
                    plain_text: matches!(kind, ClipKind::Text | ClipKind::Html)
                        .then(|| preview.clone()),
                    preview,
                    source_app: Some(SourceApp {
                        process_name: process_name.into(),
                        display_name: None,
                    }),
                    created_at_ms: index as i64 * 1_000,
                    last_used_at_ms: (index % 3 == 0).then_some(index as i64 * 1_000),
                    pinned: index % 47 == 0,
                    sensitive,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::{fixtures::generate_records, ClipKind, SensitiveState};

    #[test]
    fn fixture_count_and_distribution_are_deterministic() {
        let records = generate_records(10_000);
        assert_eq!(records.len(), 10_000);
        assert_eq!(records[0].kind, ClipKind::Text);
        assert_eq!(records[16].kind, ClipKind::Image);
        assert!(records
            .iter()
            .any(|record| record.sensitive == SensitiveState::Excluded));
        assert!(records.iter().any(|record| record.pinned));
    }
}
