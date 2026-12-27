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
        reason: String,
    },
    CaptureStateChanged {
        paused: bool,
    },
    /// 来源应用忽略状态已更新
    SourceAppIgnoreChanged {
        process_name: String,
        ignored: bool,
    },
    Error {
        code: String,
        message: String,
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
