use crate::clipboard_worker::{
    ClipboardDiscardReason, ClipboardPauseGate, ClipboardPollResult, ClipboardWorkerEvent,
    WritebackSuppression, WritebackSuppressionDecision, WritebackSuppressionToken,
};
use crate::history_core::{
    CommittedBatch, HistoryCore, HistoryCoreClock, HistoryCoreResult, ThumbnailKeyUpdate,
};
use crate::{
    ClipboardObservation, ClipboardRepresentations, HistoryPort, PortError, ThumbnailPort, UiEvent,
    CLIPBOARD_SIZE_LIMIT_ERROR_CODE, MAX_CLIPBOARD_OBJECT_BYTES,
};
use clipboard_domain::{ClipRecord, ErrorCode, PasteMode, SearchPage, SearchQuery, SensitiveState};
use std::collections::VecDeque;
use std::fmt;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 线程级 actor 输出通道的默认容量
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY: usize = 64;

/// actor 捕获输入队列的默认字节预算
///
/// 按观察载荷计费，默认至少可容纳两个单项上限对象
///
/// @author LumaClip Contributors
/// @since 2026-12-25
pub const CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES: usize = 2 * MAX_CLIPBOARD_OBJECT_BYTES;

/// actor 进入关闭状态后拒绝新命令的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_ERROR_SHUTTING_DOWN: &str = "capture_actor_shutting_down";

/// actor 捕获输入队列达到字节预算时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-25
pub const CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL: &str = "capture_actor_capture_queue_full";

/// actor 输入通道关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_ERROR_INPUT_CHANNEL_CLOSED: &str =
    "capture_actor_input_channel_closed";

/// actor 输出通道关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_ERROR_OUTPUT_CHANNEL_CLOSED: &str =
    "capture_actor_output_channel_closed";

/// actor 工作线程无法启动时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_ERROR_THREAD_SPAWN: &str = "capture_actor_thread_spawn";

/// actor 工作线程异常退出时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const CAPTURE_STORAGE_ACTOR_ERROR_THREAD_PANIC: &str = "capture_actor_thread_panic";

/// actor 线程名称
///
/// @author LumaClip Contributors
/// @since 2026-12-28
const CAPTURE_STORAGE_ACTOR_THREAD_NAME: &str = "lumaclip-capture-storage";

/// 历史条目的完整详情
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordDetails {
    /// 已提交的历史记录元数据
    pub record: ClipRecord,
    /// 该记录可用的全部内容表示
    pub representations: ClipboardRepresentations,
}

/// 进入 actor 的控制命令
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStorageCommand {
    /// 执行一页历史搜索
    Search {
        /// 调用方分配的查询标识
        query_id: u64,
        /// 搜索条件与分页参数
        query: SearchQuery,
    },
    /// 读取一条历史记录及其内容表示
    GetRecordDetails {
        /// 历史条目标识
        id: i64,
    },
    /// 选择一条历史记录并启动写回流程
    Select {
        /// 历史条目标识
        id: i64,
        /// 平台写回模式
        mode: PasteMode,
    },
    /// 切换历史条目的固定状态
    TogglePinned {
        /// 历史条目标识
        id: i64,
    },
    /// 删除一条历史记录
    Delete {
        /// 历史条目标识
        id: i64,
    },
    /// 批量删除历史记录
    DeleteMany {
        /// 待删除的历史条目标识
        ids: Vec<i64>,
    },
    /// 恢复最近一次删除
    UndoDelete,
    /// 清除普通历史并保留固定条目
    ClearHistory,
    /// 请求进入清空全部历史的确认状态
    ClearAll,
    /// 在确认状态下清除全部历史
    ConfirmClearAll,
    /// 取消清空全部历史的确认状态
    CancelClearAll,
    /// 设置来源应用的持久忽略规则
    SetSourceAppIgnored {
        /// 来源应用进程标识
        process_name: String,
        /// 是否忽略该来源应用
        ignored: bool,
    },
    /// 更新采集暂停状态
    PauseCapture {
        /// 是否暂停采集
        paused: bool,
    },
    /// 执行一次自动保留清理
    RunRetentionCleanup,
    /// 取消当前挂起的选择流程
    CancelSelection,
    /// 更新后续选择使用的自动粘贴意图
    SetAutoPasteEnabled {
        /// 是否启用自动粘贴
        enabled: bool,
    },
    /// 启动并推进一轮有界缩略图恢复
    ResumeThumbnailGeneration,
    /// 继续推进一轮有界缩略图恢复
    AdvanceThumbnailRecovery,
}

/// actor 接收的剪贴板控制命令
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureClipboardCommand {
    /// 请求剪贴板 worker 建立写回栅栏
    BeginWriteFence {
        /// 本次写回栅栏的请求标识
        request_id: u64,
    },
    /// 在当前写回栅栏内执行平台写回
    WriteWithinFence {
        /// 与当前写回栅栏匹配的请求标识
        request_id: u64,
        /// 待写回的历史条目
        record: Box<ClipRecord>,
        /// 待写回的内容表示
        representations: ClipboardRepresentations,
        /// 平台写回模式
        mode: PasteMode,
    },
    /// 取消当前写回栅栏
    CancelWriteFence {
        /// 与当前写回栅栏匹配的请求标识
        request_id: u64,
    },
}

/// actor 向主线程或效果线程发出的平台效果请求
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEffectRequest {
    /// 恢复选择前的原前台窗口
    RestoreForeground {
        /// 已写回的历史条目标识
        id: i64,
        /// 本次选择开始时保存的自动粘贴意图
        auto_paste: bool,
    },
    /// 在原前台窗口恢复后执行自动粘贴
    AutoPaste {
        /// 已写回的历史条目标识
        id: i64,
    },
}

/// 平台效果完成后返回 actor 的终态结果
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEffectCompletion {
    /// 原前台窗口恢复完成
    ForegroundRestore {
        /// 对应的选择请求标识
        request_id: u64,
        /// 对应的选择代次
        generation: u64,
        /// 前台恢复结果
        result: Result<(), PortError>,
    },
    /// 自动粘贴完成
    AutoPaste {
        /// 对应的选择请求标识
        request_id: u64,
        /// 对应的选择代次
        generation: u64,
        /// 自动粘贴结果
        result: Result<(), PortError>,
    },
}

/// 可确定性驱动的 actor 输入
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStorageInput {
    /// 调用方提交的控制命令
    Command {
        /// 调用方分配的请求标识
        request_id: u64,
        /// 待执行命令
        command: CaptureStorageCommand,
    },
    /// 剪贴板 worker 完成事件
    Clipboard(ClipboardWorkerEvent),
    /// 平台效果完成事件
    Effect(CaptureEffectCompletion),
    /// 请求关闭 actor
    Shutdown,
}

/// actor 对外发布的稳定输出
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStorageOutput {
    /// actor 工作线程成功构建核心后的初始状态
    Ready {
        /// 构建完成时的历史修订号
        revision: u64,
        /// 构建完成时的采集暂停状态
        paused: bool,
        /// 构建完成时的自动粘贴开关
        auto_paste_enabled: bool,
        /// 构建完成时已持久化的规范化已忽略来源应用列表（升序）
        ignored_source_apps: Vec<String>,
    },
    /// actor 工作线程无法构建核心时的启动错误
    StartupFailed {
        /// 核心构建失败原因
        error: PortError,
    },
    /// 一次历史提交成功后发布的提交批次
    Committed(CommittedBatch),
    /// 未形成历史提交的命令确认事件
    CommandEvents {
        /// 对应命令的请求标识
        request_id: u64,
        /// 输出时仍保持不变的已提交历史修订号
        revision: u64,
        /// 按顺序产生的界面事件
        events: Vec<UiEvent>,
    },
    /// 带请求标识、查询标识与历史修订号的搜索响应
    SearchResult {
        /// 对应命令的请求标识
        request_id: u64,
        /// 调用方分配的查询标识
        query_id: u64,
        /// 生成结果时的历史修订号
        revision: u64,
        /// 搜索页或稳定存储错误
        result: Result<SearchPage, PortError>,
    },
    /// 带请求标识与历史修订号的记录详情响应
    RecordDetails {
        /// 对应命令的请求标识
        request_id: u64,
        /// 查询的条目标识
        id: i64,
        /// 读取详情时的历史修订号
        revision: u64,
        /// 条目详情、条目不存在或稳定存储错误
        result: Result<Option<RecordDetails>, PortError>,
    },
    /// 已确认的采集暂停状态变化
    StateChanged {
        /// 对应命令的请求标识
        request_id: u64,
        /// 当前暂停状态
        paused: bool,
        /// 确认时的历史修订号
        revision: u64,
        /// 可投影到界面的状态变化事件
        event: UiEvent,
    },
    /// 与命令、捕获或 worker 关联的稳定错误
    Error {
        /// 可关联到具体命令时返回请求标识
        request_id: Option<u64>,
        /// 发生错误时的历史修订号
        revision: u64,
        /// 脱敏后的稳定错误
        error: PortError,
    },
    /// 需要投递给剪贴板 worker 的控制命令
    ClipboardCommand(CaptureClipboardCommand),
    /// 需要主线程或效果线程执行的效果请求
    EffectRequest {
        /// 对应的选择请求标识
        request_id: u64,
        /// 对应的选择代次
        generation: u64,
        /// 待执行效果
        effect: CaptureEffectRequest,
    },
    /// 请求取消指定代次的平台效果
    EffectCancel {
        /// 被取消的选择代次
        generation: u64,
    },
    /// 已取消旧选择并释放其栅栏或效果
    SelectionCancelled {
        /// 被取消选择的请求标识
        request_id: u64,
        /// 被取消选择的代次
        generation: u64,
        /// 取消时的历史修订号
        revision: u64,
    },
    /// 一次选择流程已经完成或失败收尾
    SelectionSettled {
        /// 对应选择请求标识
        request_id: u64,
        /// 对应历史条目标识
        id: i64,
        /// 收尾时的历史修订号
        revision: u64,
        /// 最终界面事件
        events: Vec<UiEvent>,
    },
    /// 一轮缩略图恢复的投影结果
    ThumbnailRecovery {
        /// 对应命令的请求标识
        request_id: u64,
        /// 推进结束后的历史修订号
        revision: u64,
        /// 本轮已调度恢复的条目标识与缩略图缓存键
        resumed: Vec<(i64, String)>,
        /// 本轮登记的缩略图缓存键变化
        thumbnail_keys: Vec<ThumbnailKeyUpdate>,
        /// 本轮缩略图调度降级错误
        errors: Vec<PortError>,
        /// 推进结束后是否仍有待恢复任务
        has_pending: bool,
    },
    /// actor 已完成关闭收尾
    ShutdownComplete,
}

/// 选择流程当前等待的外部阶段
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionStage {
    /// 已请求建立写回栅栏，等待 worker 确认
    AwaitingWriteFence,
    /// 已发送栅栏内写回命令，等待写回结果
    Writing,
    /// 已确认写回并提交最近使用时间，等待原前台恢复
    AwaitingForegroundRestore,
    /// 已请求自动粘贴，等待效果线程返回
    AwaitingAutoPaste,
}

/// 当前挂起的选择流程状态
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSelection {
    /// 本次选择请求标识
    request_id: u64,
    /// 本次选择所属的单调代次
    generation: u64,
    /// 被选择的历史条目标识
    id: i64,
    /// 写回使用的平台模式
    mode: PasteMode,
    /// 选择开始时捕获的自动粘贴意图
    auto_paste_requested: bool,
    /// 当前等待阶段
    stage: SelectionStage,
}

/// 已提交给剪贴板 worker 的写回在新选择到来后的处置方式
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlightWriteOutcome {
    /// 当前仍由挂起选择持有
    Current,
    /// 已被新的待启动选择取代，成功后仍需提交最近使用时间
    Superseded,
    /// 已被显式取消，成功后只登记写回抑制
    Cancelled,
}

/// 正在剪贴板 worker 内执行的写回状态
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightWrite {
    /// 对应写回栅栏的请求标识
    request_id: u64,
    /// 已写回的历史条目标识
    id: i64,
    /// 本次选择所属的单调代次
    generation: u64,
    /// 选择开始时捕获的自动粘贴意图
    auto_paste_requested: bool,
    /// 当前写回的后续处置方式
    outcome: InFlightWriteOutcome,
}

/// 等待当前平台写回结束后再建立栅栏的最新选择
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedSelection {
    /// 新选择的请求标识
    request_id: u64,
    /// 新选择已分配的单调代次
    generation: u64,
    /// 新选择的历史条目标识
    id: i64,
    /// 新选择使用的平台写回模式
    mode: PasteMode,
    /// 新选择开始时捕获的自动粘贴意图
    auto_paste_requested: bool,
}

/// 选择屏障期间排队等待执行的控制命令
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedCommand {
    /// 调用方分配的请求标识
    request_id: u64,
    /// 等待执行的控制命令
    command: CaptureStorageCommand,
}

/// 历史与策略状态的单线程 actor 核心
///
/// 核心持有唯一权威的 `HistoryCore`，通过 `step` 顺序处理命令、剪贴板完成与效果完成
/// 线程级 actor 在提交入口按观察载荷字节限制排队中的捕获事件，控制命令与效果完成不受该预算约束，
/// 裁剪与大小限制仍由上游预检和历史提交边界负责
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct CaptureStorageCore {
    /// 历史、策略、撤销与缩略图状态的唯一权威核心
    history: HistoryCore,
    /// 与剪贴板 worker 共享的暂停门
    pause_gate: Option<ClipboardPauseGate>,
    /// 后续选择开始时使用的自动粘贴开关
    auto_paste_enabled: bool,
    /// 当前选择流程的单调代次
    selection_generation: u64,
    /// 当前挂起的选择流程
    pending_selection: Option<PendingSelection>,
    /// 已经提交给剪贴板 worker 且尚未返回的写回
    in_flight_write: Option<InFlightWrite>,
    /// 等待当前平台写回结束后启动的最新选择
    queued_selection: Option<QueuedSelection>,
    /// 选择屏障期间排队的历史治理命令
    queued_commands: VecDeque<QueuedCommand>,
    /// 基于剪贴板操作序号的写回抑制状态机
    writeback_suppression: WritebackSuppression,
    /// 是否已经进入关闭状态
    shutting_down: bool,
}

impl CaptureStorageCore {
    /// 使用历史端口组装单线程 actor 核心
    ///
    /// @param history 历史存储端口
    /// @return 可确定性驱动的 actor 核心
    pub fn new<H>(history: H) -> Self
    where
        H: HistoryPort + 'static,
    {
        Self::from_history_core(HistoryCore::new(history))
    }

    /// 使用已经配置完成的历史核心组装 actor 核心
    ///
    /// @param history 已配置的历史核心
    /// @return 可确定性驱动的 actor 核心
    pub fn from_history_core(history: HistoryCore) -> Self {
        Self {
            history,
            pause_gate: None,
            auto_paste_enabled: true,
            selection_generation: 0,
            pending_selection: None,
            in_flight_write: None,
            queued_selection: None,
            queued_commands: VecDeque::new(),
            writeback_suppression: WritebackSuppression::new(),
            shutting_down: false,
        }
    }

    /// 注入与剪贴板 worker 共享的暂停门
    ///
    /// @param pause_gate 共享暂停门
    /// @return 使用指定暂停门的 actor 核心
    pub fn with_pause_gate(mut self, pause_gate: ClipboardPauseGate) -> Self {
        self.pause_gate = Some(pause_gate);
        self
    }

    /// 配置后续选择开始时使用的自动粘贴开关
    ///
    /// @param enabled 是否启用自动粘贴
    /// @return 使用指定自动粘贴开关的 actor 核心
    pub fn with_auto_paste_enabled(mut self, enabled: bool) -> Self {
        self.auto_paste_enabled = enabled;
        self
    }

    /// 注入删除撤销窗口使用的单调时间源
    ///
    /// @param clock 单调时间源
    /// @return 使用指定时间源的 actor 核心
    pub fn with_clock<C>(mut self, clock: C) -> Self
    where
        C: HistoryCoreClock + 'static,
    {
        self.history = self.history.with_clock(clock);
        self
    }

    /// 配置删除撤销在内存中保留的时间窗口
    ///
    /// @param window 删除后可撤销的时间窗口
    /// @return 使用指定撤销窗口的 actor 核心
    pub fn with_delete_undo_window(mut self, window: Duration) -> Self {
        self.history = self.history.with_delete_undo_window(window);
        self
    }

    /// 注入缩略图生成与失效端口
    ///
    /// @param thumbnail 缩略图端口
    /// @return 使用指定缩略图端口的 actor 核心
    pub fn with_thumbnail<T>(mut self, thumbnail: T) -> Self
    where
        T: ThumbnailPort + 'static,
    {
        self.history = self.history.with_thumbnail(thumbnail);
        self
    }

    /// 配置单次缩略图恢复推进的条目数和字节预算
    ///
    /// @param max_entries 单次推进最多调度的任务数量
    /// @param max_bytes 单次推进最多读取的观察字节数
    /// @return 使用指定恢复推进预算的 actor 核心
    pub fn with_thumbnail_recovery_budget(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.history = self
            .history
            .with_thumbnail_recovery_budget(max_entries, max_bytes);
        self
    }

    /// 返回最近一次成功提交后的历史修订号
    ///
    /// @return 当前历史修订号
    pub fn history_revision(&self) -> u64 {
        self.history.history_revision()
    }

    /// 返回当前已确认的采集暂停状态
    ///
    /// @return `true` 表示暂停采集
    pub fn capture_paused(&self) -> bool {
        self.history.capture_paused()
    }

    /// 返回后续选择当前使用的自动粘贴开关
    ///
    /// @return `true` 表示后续选择将尝试自动粘贴
    pub fn auto_paste_enabled(&self) -> bool {
        self.auto_paste_enabled
    }

    /// 返回当前已忽略来源应用的确定性升序规范化列表
    ///
    /// @return 按字典序升序排列的规范化来源应用标识
    pub fn ignored_source_apps(&self) -> Vec<String> {
        self.history.ignored_source_apps()
    }

    /// 判断历史核心是否仍有待推进的缩略图恢复任务
    ///
    /// @return 存在待扫描或待调度恢复任务时返回 `true`
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        self.history.has_pending_thumbnail_recovery()
    }

    /// 判断当前是否存在挂起的选择流程
    ///
    /// @return 存在挂起选择时返回 `true`
    pub fn has_pending_selection(&self) -> bool {
        self.pending_selection.is_some() || self.queued_selection.is_some()
    }

    /// 返回当前挂起选择的条目标识
    ///
    /// @return 存在挂起选择时返回条目标识
    pub fn pending_selection_id(&self) -> Option<i64> {
        self.pending_selection
            .as_ref()
            .map(|selection| selection.id)
            .or_else(|| self.queued_selection.as_ref().map(|selection| selection.id))
    }

    /// 返回当前排队等待选择屏障结束的命令数量
    ///
    /// @return 排队命令数量
    pub fn queued_command_len(&self) -> usize {
        self.queued_commands.len()
    }

    /// 判断 actor 是否已经进入关闭状态
    ///
    /// @return 已进入关闭状态时返回 `true`
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// 判断当前选择是否仍处于写回屏障内
    ///
    /// @return 尚未完成写回与最近使用时间提交时返回 `true`
    fn selection_blocks_governance(&self) -> bool {
        self.in_flight_write.is_some()
            || self.queued_selection.is_some()
            || self.pending_selection.as_ref().is_some_and(|selection| {
                matches!(
                    selection.stage,
                    SelectionStage::AwaitingWriteFence | SelectionStage::Writing
                )
            })
    }

    /// 更新后续选择使用的自动粘贴开关
    ///
    /// 已经挂起的选择保留其开始时捕获的意图，但最终仍会检查当前开关
    ///
    /// @param enabled 是否启用自动粘贴
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) {
        self.auto_paste_enabled = enabled;
    }

    /// 确定性处理一条 actor 输入并返回本次产生的全部输出
    ///
    /// @param input 命令、剪贴板完成、效果完成或关闭输入
    /// @return 按产生顺序排列的输出列表
    pub fn step(&mut self, input: CaptureStorageInput) -> Vec<CaptureStorageOutput> {
        if self.shutting_down {
            return self.handle_after_shutdown(input);
        }
        match input {
            CaptureStorageInput::Command {
                request_id,
                command,
            } => self.handle_command(request_id, command),
            CaptureStorageInput::Clipboard(event) => self.handle_clipboard_event(event),
            CaptureStorageInput::Effect(completion) => self.handle_effect_completion(completion),
            CaptureStorageInput::Shutdown => self.begin_shutdown(),
        }
    }

    /// 在关闭后处理迟到输入
    ///
    /// @param input 关闭后收到的输入
    /// @return 仅保留关闭确认或拒绝新命令的错误
    fn handle_after_shutdown(&self, input: CaptureStorageInput) -> Vec<CaptureStorageOutput> {
        match input {
            CaptureStorageInput::Shutdown => vec![CaptureStorageOutput::ShutdownComplete],
            CaptureStorageInput::Command { request_id, .. } => {
                vec![CaptureStorageOutput::Error {
                    request_id: Some(request_id),
                    revision: self.history.history_revision(),
                    error: PortError::new(
                        CAPTURE_STORAGE_ACTOR_ERROR_SHUTTING_DOWN,
                        "捕获存储 actor 已停止接收命令",
                    ),
                }]
            }
            CaptureStorageInput::Clipboard(_) | CaptureStorageInput::Effect(_) => Vec::new(),
        }
    }

    /// 处理一条控制命令
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param command 待执行命令
    /// @return 本次命令直接产生的输出
    fn handle_command(
        &mut self,
        request_id: u64,
        command: CaptureStorageCommand,
    ) -> Vec<CaptureStorageOutput> {
        if self.selection_blocks_governance() && command_waits_for_selection(&command) {
            self.queued_commands.push_back(QueuedCommand {
                request_id,
                command,
            });
            return Vec::new();
        }
        self.execute_command(request_id, command)
    }

    /// 立即执行一条控制命令
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param command 待执行命令
    /// @return 本次命令直接产生的输出
    fn execute_command(
        &mut self,
        request_id: u64,
        command: CaptureStorageCommand,
    ) -> Vec<CaptureStorageOutput> {
        match command {
            CaptureStorageCommand::Search { query_id, query } => {
                let output = match self.history.search(&query) {
                    Ok(result) => CaptureStorageOutput::SearchResult {
                        request_id,
                        query_id,
                        revision: result.revision,
                        result: Ok(result.page),
                    },
                    Err(error) => CaptureStorageOutput::SearchResult {
                        request_id,
                        query_id,
                        revision: self.history.history_revision(),
                        result: Err(error),
                    },
                };
                vec![output]
            }
            CaptureStorageCommand::GetRecordDetails { id } => {
                let result = match self.history.get(id) {
                    Ok(Some(record)) => match self.history.representations(id) {
                        Ok(representations) => Ok(Some(RecordDetails {
                            record,
                            representations: representations.unwrap_or_default(),
                        })),
                        Err(error) => Err(error),
                    },
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                };
                vec![CaptureStorageOutput::RecordDetails {
                    request_id,
                    id,
                    revision: self.history.history_revision(),
                    result,
                }]
            }
            CaptureStorageCommand::Select { id, mode } => {
                self.start_selection(request_id, id, mode)
            }
            CaptureStorageCommand::CancelSelection => self.cancel_selection_and_flush(request_id),
            CaptureStorageCommand::PauseCapture { paused } => {
                self.set_pause_state(request_id, paused)
            }
            CaptureStorageCommand::SetAutoPasteEnabled { enabled } => {
                self.set_auto_paste_enabled(enabled);
                vec![CaptureStorageOutput::CommandEvents {
                    request_id,
                    revision: self.history.history_revision(),
                    events: Vec::new(),
                }]
            }
            CaptureStorageCommand::ResumeThumbnailGeneration => {
                self.execute_thumbnail_recovery(request_id, true)
            }
            CaptureStorageCommand::AdvanceThumbnailRecovery => {
                self.execute_thumbnail_recovery(request_id, false)
            }
            command => self.execute_governance_command(request_id, command),
        }
    }

    /// 推进一轮缩略图恢复并投影剩余任务状态
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param resume 是否启动新一轮恢复扫描
    /// @return 携带修订号、调度结果、错误与剩余状态的项目输出
    fn execute_thumbnail_recovery(
        &mut self,
        request_id: u64,
        resume: bool,
    ) -> Vec<CaptureStorageOutput> {
        let advance = if resume {
            self.history.resume_thumbnail_generation()
        } else {
            self.history.advance_thumbnail_recovery()
        };
        vec![CaptureStorageOutput::ThumbnailRecovery {
            request_id,
            revision: self.history.history_revision(),
            resumed: advance.resumed,
            thumbnail_keys: advance.updates,
            errors: advance.errors,
            has_pending: self.history.has_pending_thumbnail_recovery(),
        }]
    }

    /// 执行历史治理命令并转换提交结果
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param command 历史治理命令
    /// @return 提交批次、命令事件或稳定错误
    fn execute_governance_command(
        &mut self,
        request_id: u64,
        command: CaptureStorageCommand,
    ) -> Vec<CaptureStorageOutput> {
        match command {
            CaptureStorageCommand::TogglePinned { id } => {
                match self.history.toggle_pinned(id, Some(request_id)) {
                    Ok(batch) => vec![CaptureStorageOutput::Committed(batch)],
                    Err(error) => vec![self.command_error(request_id, error)],
                }
            }
            CaptureStorageCommand::Delete { id } => {
                let result = self.history.delete(id, Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::DeleteMany { ids } => {
                let result = self.history.delete_many(&ids, Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::UndoDelete => {
                if self.history.expire_delete_undo_if_needed() {
                    return vec![CaptureStorageOutput::CommandEvents {
                        request_id,
                        revision: self.history.history_revision(),
                        events: vec![UiEvent::DeleteUndoUnavailable],
                    }];
                }
                let result = self.history.undo_delete(Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::ClearHistory => {
                let result = self.history.clear_history(Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::ClearAll => {
                let events = self.history.request_clear_all();
                vec![CaptureStorageOutput::CommandEvents {
                    request_id,
                    revision: self.history.history_revision(),
                    events,
                }]
            }
            CaptureStorageCommand::ConfirmClearAll => {
                let result = self.history.confirm_clear_all(Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::CancelClearAll => {
                let events = self.history.cancel_clear_all();
                vec![CaptureStorageOutput::CommandEvents {
                    request_id,
                    revision: self.history.history_revision(),
                    events,
                }]
            }
            CaptureStorageCommand::SetSourceAppIgnored {
                process_name,
                ignored,
            } => {
                let result =
                    self.history
                        .set_source_app_ignored(&process_name, ignored, Some(request_id));
                self.finish_history_result(request_id, result)
            }
            CaptureStorageCommand::RunRetentionCleanup => self.run_retention_cleanup(request_id),
            CaptureStorageCommand::Search { .. }
            | CaptureStorageCommand::GetRecordDetails { .. }
            | CaptureStorageCommand::Select { .. }
            | CaptureStorageCommand::CancelSelection
            | CaptureStorageCommand::PauseCapture { .. }
            | CaptureStorageCommand::SetAutoPasteEnabled { .. }
            | CaptureStorageCommand::ResumeThumbnailGeneration
            | CaptureStorageCommand::AdvanceThumbnailRecovery => Vec::new(),
        }
    }

    /// 将历史核心命令结果转换为稳定输出
    ///
    /// @param request_id 对应命令的请求标识
    /// @param result 历史核心返回结果
    /// @return 提交批次、命令事件或稳定错误
    fn finish_history_result(
        &self,
        request_id: u64,
        result: Result<HistoryCoreResult, PortError>,
    ) -> Vec<CaptureStorageOutput> {
        match result {
            Ok(result) => match result.batch {
                Some(batch) => vec![CaptureStorageOutput::Committed(batch)],
                None => vec![CaptureStorageOutput::CommandEvents {
                    request_id,
                    revision: self.history.history_revision(),
                    events: result.events,
                }],
            },
            Err(error) => vec![self.command_error(request_id, error)],
        }
    }

    /// 执行保留清理并保留撤销槽过期事件
    ///
    /// @param request_id 对应命令的请求标识
    /// @return 提交批次、命令事件或脱敏错误
    fn run_retention_cleanup(&mut self, request_id: u64) -> Vec<CaptureStorageOutput> {
        let undo_expired = self.history.expire_delete_undo_if_needed();
        let result = self.history.run_retention_cleanup(Some(request_id));
        match result {
            Ok(mut result) => {
                if undo_expired {
                    if let Some(batch) = result.batch.as_mut() {
                        batch.events.insert(0, UiEvent::DeleteUndoUnavailable);
                    } else {
                        result.events.insert(0, UiEvent::DeleteUndoUnavailable);
                    }
                }
                self.finish_history_result(request_id, Ok(result))
            }
            Err(error) => {
                let mut outputs = Vec::new();
                if undo_expired {
                    outputs.push(CaptureStorageOutput::CommandEvents {
                        request_id,
                        revision: self.history.history_revision(),
                        events: vec![UiEvent::DeleteUndoUnavailable],
                    });
                }
                outputs.push(self.command_error(
                    request_id,
                    PortError::new(error.code, "历史自动保留清理暂时失败，请稍后重试"),
                ));
                outputs
            }
        }
    }

    /// 构造带请求标识的稳定命令错误输出
    ///
    /// @param request_id 对应命令的请求标识
    /// @param error 脱敏后的端口错误
    /// @return actor 错误输出
    fn command_error(&self, request_id: u64, error: PortError) -> CaptureStorageOutput {
        CaptureStorageOutput::Error {
            request_id: Some(request_id),
            revision: self.history.history_revision(),
            error,
        }
    }

    /// 更新采集暂停状态并清理旧写回抑制
    ///
    /// @param request_id 对应命令的请求标识
    /// @param paused 是否暂停采集
    /// @return 暂停确认输出
    fn set_pause_state(&mut self, request_id: u64, paused: bool) -> Vec<CaptureStorageOutput> {
        if let Some(pause_gate) = &self.pause_gate {
            pause_gate.set_paused(paused);
        }
        let events = self.history.set_capture_paused(paused);
        self.writeback_suppression.clear();
        let event = events
            .into_iter()
            .next()
            .unwrap_or(UiEvent::CaptureStateChanged { paused });
        vec![CaptureStorageOutput::StateChanged {
            request_id,
            paused,
            revision: self.history.history_revision(),
            event,
        }]
    }

    /// 启动一次新的选择流程
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param id 被选择的历史条目标识
    /// @param mode 平台写回模式
    /// @return 旧选择取消输出，并在无在途写回时请求新写回栅栏
    fn start_selection(
        &mut self,
        request_id: u64,
        id: i64,
        mode: PasteMode,
    ) -> Vec<CaptureStorageOutput> {
        let mut outputs = Vec::new();
        if self.in_flight_write.is_some() {
            if let Some(in_flight_write) = self.in_flight_write.as_mut() {
                if in_flight_write.outcome == InFlightWriteOutcome::Current {
                    in_flight_write.outcome = InFlightWriteOutcome::Superseded;
                }
            }
            if let Some(previous) = self.pending_selection.take() {
                self.append_cancel_outputs(previous, &mut outputs);
            }
            if let Some(previous_queued) = self.queued_selection.take() {
                outputs.push(CaptureStorageOutput::SelectionCancelled {
                    request_id: previous_queued.request_id,
                    generation: previous_queued.generation,
                    revision: self.history.history_revision(),
                });
            }
            self.selection_generation = self.selection_generation.wrapping_add(1);
            let generation = self.selection_generation;
            self.queued_selection = Some(QueuedSelection {
                request_id,
                generation,
                id,
                mode,
                auto_paste_requested: self.auto_paste_enabled,
            });
            return outputs;
        }

        if let Some(previous) = self.pending_selection.take() {
            self.append_cancel_outputs(previous, &mut outputs);
        }
        if let Some(previous_queued) = self.queued_selection.take() {
            outputs.push(CaptureStorageOutput::SelectionCancelled {
                request_id: previous_queued.request_id,
                generation: previous_queued.generation,
                revision: self.history.history_revision(),
            });
        }
        self.selection_generation = self.selection_generation.wrapping_add(1);
        let generation = self.selection_generation;
        let auto_paste_requested = self.auto_paste_enabled;
        self.pending_selection = Some(PendingSelection {
            request_id,
            generation,
            id,
            mode,
            auto_paste_requested,
            stage: SelectionStage::AwaitingWriteFence,
        });
        outputs.push(CaptureStorageOutput::ClipboardCommand(
            CaptureClipboardCommand::BeginWriteFence { request_id },
        ));
        outputs
    }

    /// 在当前平台写回收尾后启动最新的待启动选择
    ///
    /// @param outputs 输出收集列表
    /// @return 已启动待启动选择时返回 `true`
    fn start_queued_selection(&mut self, outputs: &mut Vec<CaptureStorageOutput>) -> bool {
        let Some(queued) = self.queued_selection.take() else {
            return false;
        };
        self.pending_selection = Some(PendingSelection {
            request_id: queued.request_id,
            generation: queued.generation,
            id: queued.id,
            mode: queued.mode,
            auto_paste_requested: queued.auto_paste_requested,
            stage: SelectionStage::AwaitingWriteFence,
        });
        outputs.push(CaptureStorageOutput::ClipboardCommand(
            CaptureClipboardCommand::BeginWriteFence {
                request_id: queued.request_id,
            },
        ));
        true
    }

    /// 推进写回屏障结束后的选择或排队治理命令
    ///
    /// @param outputs 输出收集列表
    fn advance_after_write_barrier(&mut self, outputs: &mut Vec<CaptureStorageOutput>) {
        if !self.start_queued_selection(outputs) {
            self.flush_queued_commands(outputs);
        }
    }

    /// 取出与指定请求匹配的在途写回
    ///
    /// @param request_id 对应写回的请求标识
    /// @return 匹配时返回在途写回状态
    fn take_in_flight_write(&mut self, request_id: u64) -> Option<InFlightWrite> {
        if self
            .in_flight_write
            .as_ref()
            .is_some_and(|write| write.request_id == request_id)
        {
            self.in_flight_write.take()
        } else {
            None
        }
    }

    /// 写回成功后提交最近使用时间并确认写回完成
    ///
    /// @param request_id 对应写回的请求标识
    /// @param id 已写回的历史条目标识
    /// @return 最近使用时间提交或带写回确认与错误的命令事件
    fn confirm_writeback(&mut self, request_id: u64, id: i64) -> CaptureStorageOutput {
        match self.history.mark_used(id, Some(request_id)) {
            Ok(mut batch) => {
                batch
                    .events
                    .insert(0, UiEvent::ClipboardWriteCompleted { id });
                CaptureStorageOutput::Committed(batch)
            }
            Err(error) => CaptureStorageOutput::CommandEvents {
                request_id,
                revision: self.history.history_revision(),
                events: vec![
                    UiEvent::ClipboardWriteCompleted { id },
                    UiEvent::Error {
                        code: ErrorCode::from_code(&error.code),
                    },
                ],
            },
        }
    }

    /// 取消当前选择，并在没有在途写回时继续执行排队的治理命令
    ///
    /// @param _request_id 取消命令的请求标识
    /// @return 取消输出与随后执行的排队命令输出
    fn cancel_selection_and_flush(&mut self, _request_id: u64) -> Vec<CaptureStorageOutput> {
        let mut outputs = Vec::new();
        if let Some(previous) = self.pending_selection.take() {
            if previous.stage == SelectionStage::Writing {
                if let Some(in_flight_write) = self.in_flight_write.as_mut() {
                    in_flight_write.outcome = InFlightWriteOutcome::Cancelled;
                }
            }
            self.append_cancel_outputs(previous, &mut outputs);
        }
        if let Some(queued) = self.queued_selection.take() {
            outputs.push(CaptureStorageOutput::SelectionCancelled {
                request_id: queued.request_id,
                generation: queued.generation,
                revision: self.history.history_revision(),
            });
        }
        if self.in_flight_write.is_none() {
            self.flush_queued_commands(&mut outputs);
        }
        outputs
    }

    /// 追加一次选择取消所需的界面通知与资源释放命令
    ///
    /// @param previous 被取消的选择状态
    /// @param outputs 输出收集列表
    fn append_cancel_outputs(
        &self,
        previous: PendingSelection,
        outputs: &mut Vec<CaptureStorageOutput>,
    ) {
        outputs.push(CaptureStorageOutput::SelectionCancelled {
            request_id: previous.request_id,
            generation: previous.generation,
            revision: self.history.history_revision(),
        });
        match previous.stage {
            SelectionStage::AwaitingWriteFence => {
                outputs.push(CaptureStorageOutput::ClipboardCommand(
                    CaptureClipboardCommand::CancelWriteFence {
                        request_id: previous.request_id,
                    },
                ));
            }
            SelectionStage::AwaitingForegroundRestore | SelectionStage::AwaitingAutoPaste => {
                outputs.push(CaptureStorageOutput::EffectCancel {
                    generation: previous.generation,
                });
            }
            SelectionStage::Writing => {}
        }
    }

    /// 按提交顺序执行选择期间排队的治理命令
    ///
    /// @param outputs 输出收集列表
    fn flush_queued_commands(&mut self, outputs: &mut Vec<CaptureStorageOutput>) {
        while let Some(queued) = self.queued_commands.pop_front() {
            let mut produced = self.execute_command(queued.request_id, queued.command);
            outputs.append(&mut produced);
        }
    }

    /// 处理剪贴板 worker 完成事件
    ///
    /// @param event 剪贴板 worker 完成事件
    /// @return 捕获提交、写回命令、效果请求或错误输出
    fn handle_clipboard_event(&mut self, event: ClipboardWorkerEvent) -> Vec<CaptureStorageOutput> {
        match event {
            ClipboardWorkerEvent::PollCompleted {
                op_id,
                generation,
                platform_revision,
                result,
            } => self.handle_poll_completed(op_id, generation, platform_revision, result),
            ClipboardWorkerEvent::WriteFenceReady { request_id } => {
                self.handle_write_fence_ready(request_id)
            }
            ClipboardWorkerEvent::WriteCompleted { request_id, token } => {
                self.handle_write_completed(request_id, token)
            }
            ClipboardWorkerEvent::WriteFailed {
                request_id, error, ..
            } => self.handle_write_failed(request_id, error),
            ClipboardWorkerEvent::WriteFenceCancelled { request_id } => {
                self.handle_write_fence_cancelled(request_id)
            }
            ClipboardWorkerEvent::ShutdownCompleted => Vec::new(),
            ClipboardWorkerEvent::ProtocolRejected { request_id, code } => {
                self.handle_protocol_rejected(request_id, code)
            }
        }
    }

    /// 处理一次平台轮询完成事件
    ///
    /// @param op_id 平台操作序号
    /// @param generation 轮询对齐的暂停门代次
    /// @param platform_revision 平台变化版本
    /// @param result 平台轮询结果
    /// @return 捕获提交或稳定错误
    fn handle_poll_completed(
        &mut self,
        op_id: u64,
        generation: u64,
        platform_revision: Option<u64>,
        result: Result<ClipboardPollResult, crate::ClipboardObservationPollError>,
    ) -> Vec<CaptureStorageOutput> {
        match result {
            Ok(ClipboardPollResult::Idle) => Vec::new(),
            Ok(ClipboardPollResult::Discarded { reason }) => {
                self.discard_writeback_for_event(op_id, platform_revision);
                // 仅在代次仍有效时向界面暴露大小限制错误，其余丢弃保持静默
                if reason == ClipboardDiscardReason::SizeLimit
                    && self.poll_generation_is_current(generation)
                {
                    vec![CaptureStorageOutput::Error {
                        request_id: None,
                        revision: self.history.history_revision(),
                        error: PortError::new(
                            CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                            "剪切板对象超过单项大小限制",
                        ),
                    }]
                } else {
                    Vec::new()
                }
            }
            Err(error) => {
                if error.change_observed {
                    self.discard_writeback_for_event(op_id, platform_revision);
                }
                if self.poll_generation_is_current(generation) {
                    vec![CaptureStorageOutput::Error {
                        request_id: None,
                        revision: self.history.history_revision(),
                        error: error.error,
                    }]
                } else {
                    Vec::new()
                }
            }
            Ok(ClipboardPollResult::Observed {
                observation,
                prepared,
            }) => self.handle_observed(op_id, generation, platform_revision, observation, prepared),
        }
    }

    /// 处理一次已通过采集侧预检的观察
    ///
    /// @param op_id 平台操作序号
    /// @param generation 轮询对齐的暂停门代次
    /// @param platform_revision 平台变化版本
    /// @param observation 平台观察结果
    /// @param prepared 采集侧预检结果
    /// @return 成功提交批次、大小限制错误或空结果
    fn handle_observed(
        &mut self,
        op_id: u64,
        generation: u64,
        platform_revision: Option<u64>,
        mut observation: ClipboardObservation,
        prepared: crate::PreparedCapture,
    ) -> Vec<CaptureStorageOutput> {
        observation.source_app = prepared.source_app.clone();
        if !self.poll_generation_is_current(generation) {
            self.discard_writeback_for_event(op_id, platform_revision);
            return Vec::new();
        }
        if observation.representations.is_empty() {
            self.discard_writeback_for_event(op_id, platform_revision);
            return Vec::new();
        }
        // 仅复用采集侧预计算结果，避免在 actor 重复扫描正文
        if observation.sensitive != SensitiveState::Normal
            || prepared.contains_sensitive_content
            || self
                .history
                .is_source_ignored(observation.source_app.as_ref())
        {
            self.discard_writeback_for_event(op_id, platform_revision);
            return Vec::new();
        }
        if prepared.exceeds_size_limit {
            self.discard_writeback_for_event(op_id, platform_revision);
            return vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: self.history.history_revision(),
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }];
        }
        if !self.poll_generation_is_current(generation) {
            self.discard_writeback_for_event(op_id, platform_revision);
            return Vec::new();
        }

        let mut next_suppression = self.writeback_suppression.clone();
        let decision =
            next_suppression.observe(op_id, platform_revision, &observation.representations);
        if decision == WritebackSuppressionDecision::Suppressed {
            self.writeback_suppression = next_suppression;
            self.history.clear_suppressed_writeback();
            return Vec::new();
        }

        let result = self.history.capture_prevalidated(
            &observation,
            prepared.representation_digest,
            0,
            None,
            None,
        );
        match result {
            Ok(result) => {
                self.writeback_suppression = next_suppression;
                if decision != WritebackSuppressionDecision::PredatesWrite {
                    self.history.clear_suppressed_writeback();
                }
                result
                    .batch
                    .map(CaptureStorageOutput::Committed)
                    .into_iter()
                    .collect()
            }
            Err(error) => vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: self.history.history_revision(),
                error,
            }],
        }
    }

    /// 判断轮询代次是否仍与当前暂停门一致
    ///
    /// @param generation 轮询完成时携带的代次
    /// @return 未暂停且代次匹配时返回 `true`
    fn poll_generation_is_current(&self, generation: u64) -> bool {
        if self.history.capture_paused() {
            return false;
        }
        match &self.pause_gate {
            Some(pause_gate) => {
                let snapshot = pause_gate.snapshot();
                !snapshot.is_paused() && snapshot.generation() == generation
            }
            None => true,
        }
    }

    /// 根据平台事件清理不早于当前写回的抑制
    ///
    /// @param op_id 平台操作序号
    /// @param platform_revision 平台变化版本
    fn discard_writeback_for_event(&mut self, op_id: u64, platform_revision: Option<u64>) {
        let decision = self.writeback_suppression.discard(op_id, platform_revision);
        if decision != WritebackSuppressionDecision::PredatesWrite {
            self.history.clear_suppressed_writeback();
        }
    }

    /// 处理写回栅栏就绪事件
    ///
    /// @param request_id 已就绪栅栏的请求标识
    /// @return 栅栏内写回命令或条目缺失错误
    fn handle_write_fence_ready(&mut self, request_id: u64) -> Vec<CaptureStorageOutput> {
        let Some((id, generation, mode, auto_paste_requested)) =
            self.pending_selection.as_ref().and_then(|selection| {
                (selection.request_id == request_id
                    && selection.stage == SelectionStage::AwaitingWriteFence)
                    .then_some((
                        selection.id,
                        selection.generation,
                        selection.mode,
                        selection.auto_paste_requested,
                    ))
            })
        else {
            return Vec::new();
        };

        let record = match self.history.get(id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return self.fail_selection_before_write(
                    request_id,
                    id,
                    PortError::new("clip_not_found", format!("未找到剪切板条目 {id}")),
                );
            }
            Err(error) => return self.fail_selection_before_write(request_id, id, error),
        };
        let representations = match self.history.representations(id) {
            Ok(representations) => representations.unwrap_or_default(),
            Err(error) => return self.fail_selection_before_write(request_id, id, error),
        };
        if let Some(selection) = self.pending_selection.as_mut() {
            selection.stage = SelectionStage::Writing;
        }
        self.in_flight_write = Some(InFlightWrite {
            request_id,
            id,
            generation,
            auto_paste_requested,
            outcome: InFlightWriteOutcome::Current,
        });
        vec![CaptureStorageOutput::ClipboardCommand(
            CaptureClipboardCommand::WriteWithinFence {
                request_id,
                record: Box::new(record),
                representations,
                mode,
            },
        )]
    }

    /// 在真正写回前结束失败的选择流程并恢复轮询
    ///
    /// @param request_id 对应选择请求标识
    /// @param id 对应历史条目标识
    /// @param error 读取失败原因
    /// @return 取消栅栏、选择收尾与后续选择或排队命令输出
    fn fail_selection_before_write(
        &mut self,
        request_id: u64,
        id: i64,
        error: PortError,
    ) -> Vec<CaptureStorageOutput> {
        self.pending_selection = None;
        let mut outputs = vec![
            CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::CancelWriteFence {
                request_id,
            }),
            CaptureStorageOutput::SelectionSettled {
                request_id,
                id,
                revision: self.history.history_revision(),
                events: vec![UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                }],
            },
        ];
        self.advance_after_write_barrier(&mut outputs);
        outputs
    }

    /// 处理剪贴板写回成功事件
    ///
    /// @param request_id 对应栅栏请求标识
    /// @param token 写回成功产生的抑制令牌
    /// @return 最近使用时间提交、写回确认、错误或前台恢复请求
    fn handle_write_completed(
        &mut self,
        request_id: u64,
        token: WritebackSuppressionToken,
    ) -> Vec<CaptureStorageOutput> {
        let Some(in_flight_write) = self.take_in_flight_write(request_id) else {
            return Vec::new();
        };
        self.writeback_suppression.arm(token.clone());
        self.history.set_suppressed_writeback(
            token.representations.clone(),
            token.op_id,
            token.write_revision,
        );

        let mut outputs = Vec::new();
        match in_flight_write.outcome {
            InFlightWriteOutcome::Current => {
                outputs.push(self.confirm_writeback(request_id, in_flight_write.id));
                if let Some(selection) = self
                    .pending_selection
                    .as_mut()
                    .filter(|selection| selection.request_id == request_id)
                {
                    selection.stage = SelectionStage::AwaitingForegroundRestore;
                }
                outputs.push(CaptureStorageOutput::EffectRequest {
                    request_id,
                    generation: in_flight_write.generation,
                    effect: CaptureEffectRequest::RestoreForeground {
                        id: in_flight_write.id,
                        auto_paste: in_flight_write.auto_paste_requested,
                    },
                });
            }
            InFlightWriteOutcome::Superseded => {
                outputs.push(self.confirm_writeback(request_id, in_flight_write.id));
            }
            InFlightWriteOutcome::Cancelled => {}
        }
        self.advance_after_write_barrier(&mut outputs);
        outputs
    }

    /// 处理剪贴板写回失败事件
    ///
    /// @param request_id 对应栅栏请求标识
    /// @param error 写回失败原因
    /// @return 选择收尾与随后排队命令输出
    fn handle_write_failed(
        &mut self,
        request_id: u64,
        error: PortError,
    ) -> Vec<CaptureStorageOutput> {
        let Some(in_flight_write) = self.take_in_flight_write(request_id) else {
            return Vec::new();
        };
        let mut outputs = Vec::new();
        if in_flight_write.outcome == InFlightWriteOutcome::Current {
            if self
                .pending_selection
                .as_ref()
                .is_some_and(|selection| selection.request_id == request_id)
            {
                self.pending_selection = None;
            }
            outputs.push(CaptureStorageOutput::SelectionSettled {
                request_id,
                id: in_flight_write.id,
                revision: self.history.history_revision(),
                events: vec![UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                }],
            });
        }
        self.advance_after_write_barrier(&mut outputs);
        outputs
    }

    /// 处理写回栅栏被取消事件
    ///
    /// @param request_id 被取消栅栏的请求标识
    /// @return 若仍对应当前选择则结束该选择并继续排队命令
    fn handle_write_fence_cancelled(&mut self, request_id: u64) -> Vec<CaptureStorageOutput> {
        let Some(selection) = self.pending_selection.take() else {
            return Vec::new();
        };
        if selection.request_id != request_id
            || selection.stage != SelectionStage::AwaitingWriteFence
        {
            self.pending_selection = Some(selection);
            return Vec::new();
        }
        let mut outputs = vec![CaptureStorageOutput::SelectionCancelled {
            request_id: selection.request_id,
            generation: selection.generation,
            revision: self.history.history_revision(),
        }];
        self.advance_after_write_barrier(&mut outputs);
        outputs
    }

    /// 处理剪贴板 worker 协议拒绝事件
    ///
    /// @param request_id 可关联的请求标识
    /// @param code 稳定协议错误代码
    /// @return 选择收尾、最新栅栏命令或独立稳定错误
    fn handle_protocol_rejected(
        &mut self,
        request_id: Option<u64>,
        code: &'static str,
    ) -> Vec<CaptureStorageOutput> {
        let error = PortError::new(code, "剪贴板 worker 拒绝了控制命令");
        if let Some(request_id) = request_id {
            let matches_selection = self.pending_selection.as_ref().is_some_and(|selection| {
                selection.request_id == request_id
                    && matches!(
                        selection.stage,
                        SelectionStage::AwaitingWriteFence | SelectionStage::Writing
                    )
            });
            if matches_selection {
                let selection = self
                    .pending_selection
                    .take()
                    .expect("已确认存在匹配的挂起选择");
                if self
                    .in_flight_write
                    .as_ref()
                    .is_some_and(|write| write.request_id == request_id)
                {
                    self.in_flight_write = None;
                }
                let mut outputs = vec![CaptureStorageOutput::SelectionSettled {
                    request_id,
                    id: selection.id,
                    revision: self.history.history_revision(),
                    events: vec![UiEvent::Error {
                        code: ErrorCode::from_code(&error.code),
                    }],
                }];
                self.advance_after_write_barrier(&mut outputs);
                return outputs;
            }
            if self
                .in_flight_write
                .as_ref()
                .is_some_and(|write| write.request_id == request_id)
            {
                self.in_flight_write = None;
                let mut outputs = vec![CaptureStorageOutput::Error {
                    request_id: Some(request_id),
                    revision: self.history.history_revision(),
                    error,
                }];
                self.advance_after_write_barrier(&mut outputs);
                return outputs;
            }
        }
        vec![CaptureStorageOutput::Error {
            request_id,
            revision: self.history.history_revision(),
            error,
        }]
    }

    /// 处理平台效果完成事件
    ///
    /// @param completion 效果终态结果
    /// @return 自动粘贴请求、选择收尾事件或空结果
    fn handle_effect_completion(
        &mut self,
        completion: CaptureEffectCompletion,
    ) -> Vec<CaptureStorageOutput> {
        match completion {
            CaptureEffectCompletion::ForegroundRestore {
                request_id,
                generation,
                result,
            } => self.handle_foreground_restore_completed(request_id, generation, result),
            CaptureEffectCompletion::AutoPaste {
                request_id,
                generation,
                result,
            } => self.handle_auto_paste_completed(request_id, generation, result),
        }
    }

    /// 处理原前台恢复完成事件
    ///
    /// @param request_id 对应选择请求标识
    /// @param generation 对应选择代次
    /// @param result 前台恢复结果
    /// @return 自动粘贴请求或最终选择收尾
    fn handle_foreground_restore_completed(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<(), PortError>,
    ) -> Vec<CaptureStorageOutput> {
        let Some((id, auto_paste_requested)) =
            self.pending_selection.as_ref().and_then(|selection| {
                (selection.request_id == request_id
                    && selection.generation == generation
                    && selection.stage == SelectionStage::AwaitingForegroundRestore)
                    .then_some((selection.id, selection.auto_paste_requested))
            })
        else {
            return Vec::new();
        };
        match result {
            Ok(()) => {
                if auto_paste_requested && self.auto_paste_enabled {
                    if let Some(selection) = self.pending_selection.as_mut() {
                        selection.stage = SelectionStage::AwaitingAutoPaste;
                    }
                    vec![CaptureStorageOutput::EffectRequest {
                        request_id,
                        generation,
                        effect: CaptureEffectRequest::AutoPaste { id },
                    }]
                } else {
                    self.pending_selection = None;
                    let mut outputs = vec![CaptureStorageOutput::SelectionSettled {
                        request_id,
                        id,
                        revision: self.history.history_revision(),
                        events: Vec::new(),
                    }];
                    self.flush_queued_commands(&mut outputs);
                    outputs
                }
            }
            Err(error) => {
                let mut events = vec![UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                }];
                if auto_paste_requested && self.auto_paste_enabled {
                    events.push(UiEvent::PasteFailed {
                        id,
                        reason: crate::paste_failure_reason_from_error(&error),
                    });
                }
                self.pending_selection = None;
                let mut outputs = vec![CaptureStorageOutput::SelectionSettled {
                    request_id,
                    id,
                    revision: self.history.history_revision(),
                    events,
                }];
                self.flush_queued_commands(&mut outputs);
                outputs
            }
        }
    }

    /// 处理自动粘贴完成事件
    ///
    /// @param request_id 对应选择请求标识
    /// @param generation 对应选择代次
    /// @param result 自动粘贴结果
    /// @return 最终选择收尾与随后排队命令输出
    fn handle_auto_paste_completed(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<(), PortError>,
    ) -> Vec<CaptureStorageOutput> {
        let Some(id) = self.pending_selection.as_ref().and_then(|selection| {
            (selection.request_id == request_id
                && selection.generation == generation
                && selection.stage == SelectionStage::AwaitingAutoPaste)
                .then_some(selection.id)
        }) else {
            return Vec::new();
        };
        let events = match result {
            Ok(()) => vec![UiEvent::PasteCompleted { id }],
            Err(error) => vec![UiEvent::PasteFailed {
                id,
                reason: crate::paste_failure_reason_from_error(&error),
            }],
        };
        self.pending_selection = None;
        let mut outputs = vec![CaptureStorageOutput::SelectionSettled {
            request_id,
            id,
            revision: self.history.history_revision(),
            events,
        }];
        self.flush_queued_commands(&mut outputs);
        outputs
    }

    /// 进入关闭状态、释放选择资源并丢弃未执行状态
    ///
    /// @return 选择取消输出与关闭完成确认
    fn begin_shutdown(&mut self) -> Vec<CaptureStorageOutput> {
        self.shutting_down = true;
        let mut outputs = Vec::new();
        if let Some(previous) = self.pending_selection.take() {
            self.append_cancel_outputs(previous, &mut outputs);
        }
        if let Some(queued) = self.queued_selection.take() {
            outputs.push(CaptureStorageOutput::SelectionCancelled {
                request_id: queued.request_id,
                generation: queued.generation,
                revision: self.history.history_revision(),
            });
        }
        self.in_flight_write = None;
        self.queued_commands.clear();
        self.writeback_suppression.clear();
        self.history.clear_suppressed_writeback();
        self.history.discard_delete_undo();
        if let Some(pause_gate) = &self.pause_gate {
            pause_gate.set_paused(true);
        }
        let _ = self.history.set_capture_paused(true);
        outputs.push(CaptureStorageOutput::ShutdownComplete);
        outputs
    }
}

/// 判断一条命令是否必须等待当前选择屏障结束
///
/// @param command 待判断的控制命令
/// @return 需要排队时返回 `true`
fn command_waits_for_selection(command: &CaptureStorageCommand) -> bool {
    matches!(
        command,
        CaptureStorageCommand::TogglePinned { .. }
            | CaptureStorageCommand::Delete { .. }
            | CaptureStorageCommand::DeleteMany { .. }
            | CaptureStorageCommand::UndoDelete
            | CaptureStorageCommand::ClearHistory
            | CaptureStorageCommand::ClearAll
            | CaptureStorageCommand::ConfirmClearAll
            | CaptureStorageCommand::CancelClearAll
            | CaptureStorageCommand::SetSourceAppIgnored { .. }
            | CaptureStorageCommand::RunRetentionCleanup
    )
}

/// actor 线程句柄与通道错误
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureStorageActorError {
    /// 稳定错误代码
    pub code: &'static str,
    /// 面向调用方的错误说明
    pub message: String,
}

impl CaptureStorageActorError {
    /// 创建新的 actor 线程错误
    ///
    /// @param code 稳定错误代码
    /// @param message 错误说明
    /// @return 新的 actor 线程错误
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for CaptureStorageActorError {
    /// 按稳定错误代码和说明格式化错误
    ///
    /// @param formatter 格式化写入目标
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CaptureStorageActorError {}

/// 保留未入队原始输入的 actor 提交失败
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStorageActorSubmitError {
    /// 捕获输入队列已达到字节预算
    QueueFull {
        /// 稳定队列满错误
        error: CaptureStorageActorError,
        /// 盒装的尚未入队原始输入
        input: Box<CaptureStorageInput>,
    },
    /// actor 输入通道已经关闭
    Closed(CaptureStorageActorError),
}

/// 捕获输入队列的当前占用与峰值观测状态
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct CaptureQueueBudgetState {
    /// 当前已入队且尚未被 actor 接收的捕获载荷字节数
    queued_bytes: usize,
    /// 自 actor 启动以来观测到的最大排队捕获载荷字节数
    peak_bytes: usize,
}

/// 跨提交端与 actor 线程共享的捕获输入字节预算
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct CaptureQueueBudget {
    /// 允许同时排队的最大捕获载荷字节数
    limit_bytes: usize,
    /// 互斥保护的当前占用与峰值字节数
    state: Mutex<CaptureQueueBudgetState>,
}

impl CaptureQueueBudget {
    /// 创建指定字节上限的捕获输入预算
    ///
    /// @param limit_bytes 允许同时排队的最大捕获载荷字节数
    /// @return 新的捕获输入字节预算
    fn new(limit_bytes: usize) -> Self {
        Self {
            limit_bytes,
            state: Mutex::new(CaptureQueueBudgetState {
                queued_bytes: 0,
                peak_bytes: 0,
            }),
        }
    }

    /// 尝试为一条捕获输入预留载荷字节
    ///
    /// @param bytes 待预留的捕获载荷字节数
    /// @return 预算足够并已预留时返回 `true`
    fn try_reserve(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(next_bytes) = state.queued_bytes.checked_add(bytes) else {
            return false;
        };
        if next_bytes > self.limit_bytes {
            return false;
        }
        state.queued_bytes = next_bytes;
        state.peak_bytes = state.peak_bytes.max(next_bytes);
        true
    }

    /// 在 actor 接收输入后释放对应载荷字节
    ///
    /// @param bytes 需要释放的捕获载荷字节数
    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        debug_assert!(
            state.queued_bytes >= bytes,
            "捕获队列释放的字节数不应超过当前占用"
        );
        state.queued_bytes = state.queued_bytes.saturating_sub(bytes);
    }

    /// 读取当前排队捕获载荷字节数
    ///
    /// @return 尚未被 actor 接收的捕获载荷字节数
    fn queued_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .queued_bytes
    }

    /// 读取排队捕获载荷的历史峰值字节数
    ///
    /// @return 自 actor 启动以来观测到的最大排队捕获载荷字节数
    fn peak_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .peak_bytes
    }

    /// 读取捕获输入队列的字节上限
    ///
    /// @return 允许同时排队的最大捕获载荷字节数
    fn limit_bytes(&self) -> usize {
        self.limit_bytes
    }
}

/// 计算一条 actor 输入计入捕获预算的载荷字节数
///
/// @param input 待提交的 actor 输入
/// @return 已观察轮询完成事件返回观察载荷字节数，其余输入返回零
fn capture_input_bytes(input: &CaptureStorageInput) -> usize {
    match input {
        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Observed { observation, .. }),
            ..
        }) => observation.size_bytes(),
        _ => 0,
    }
}

/// 拥有独立线程的捕获存储 actor 句柄
///
/// 输入邮箱使用无界通道以保证 `submit` 不等待 actor，其中已观察捕获按载荷字节受有界预算约束；
/// 控制命令、效果完成、空闲或丢弃轮询以及关闭输入不占用捕获预算，输出通道使用可配置容量的有界通道
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct CaptureStorageActor {
    /// 向 actor 线程投递输入及对应捕获载荷字节数的无界发送端
    inputs: mpsc::Sender<(CaptureStorageInput, usize)>,
    /// 接收 actor 输出事件的有界接收端
    outputs: Receiver<CaptureStorageOutput>,
    /// 与 actor 线程共享的捕获输入字节预算
    capture_budget: Arc<CaptureQueueBudget>,
    /// actor 工作线程的加入句柄
    thread: JoinHandle<()>,
}

impl CaptureStorageActor {
    /// 使用默认输出容量启动 actor 工作线程
    ///
    /// @param core 单线程 actor 核心
    /// @return 启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn(core: CaptureStorageCore) -> Result<Self, CaptureStorageActorError> {
        Self::spawn_with_output_capacity(core, CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY)
    }

    /// 使用指定输出容量启动 actor 工作线程
    ///
    /// @param core 单线程 actor 核心
    /// @param output_capacity 有界输出通道容量，最小按一处理
    /// @return 启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn_with_output_capacity(
        core: CaptureStorageCore,
        output_capacity: usize,
    ) -> Result<Self, CaptureStorageActorError> {
        Self::spawn_with_output_capacity_and_capture_queue_budget(
            core,
            output_capacity,
            CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES,
        )
    }

    /// 使用默认输出容量和指定捕获字节预算启动 actor 工作线程
    ///
    /// @param core 单线程 actor 核心
    /// @param capture_queue_bytes 捕获输入队列的最大载荷字节数
    /// @return 启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn_with_capture_queue_budget(
        core: CaptureStorageCore,
        capture_queue_bytes: usize,
    ) -> Result<Self, CaptureStorageActorError> {
        Self::spawn_with_output_capacity_and_capture_queue_budget(
            core,
            CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY,
            capture_queue_bytes,
        )
    }

    /// 使用指定输出容量与捕获字节预算启动 actor 工作线程
    ///
    /// @param core 单线程 actor 核心
    /// @param output_capacity 有界输出通道容量，最小按一处理
    /// @param capture_queue_bytes 捕获输入队列的最大载荷字节数
    /// @return 启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn_with_output_capacity_and_capture_queue_budget(
        core: CaptureStorageCore,
        output_capacity: usize,
        capture_queue_bytes: usize,
    ) -> Result<Self, CaptureStorageActorError> {
        Self::spawn_with_limits(core, output_capacity, capture_queue_bytes)
    }

    /// 使用指定输出容量与捕获预算直接启动 actor 工作线程
    ///
    /// @param core 单线程 actor 核心
    /// @param output_capacity 有界输出通道容量，最小按一处理
    /// @param capture_queue_bytes 捕获输入队列的最大载荷字节数
    /// @return 启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    fn spawn_with_limits(
        core: CaptureStorageCore,
        output_capacity: usize,
        capture_queue_bytes: usize,
    ) -> Result<Self, CaptureStorageActorError> {
        let (input_sender, input_receiver) = mpsc::channel();
        let (output_sender, output_receiver) = mpsc::sync_channel(output_capacity.max(1));
        let capture_budget = Arc::new(CaptureQueueBudget::new(capture_queue_bytes));
        let actor_budget = Arc::clone(&capture_budget);
        let thread = thread::Builder::new()
            .name(CAPTURE_STORAGE_ACTOR_THREAD_NAME.to_owned())
            .spawn(move || {
                run_capture_storage_actor(core, input_receiver, output_sender, actor_budget)
            })
            .map_err(|error| {
                CaptureStorageActorError::new(
                    CAPTURE_STORAGE_ACTOR_ERROR_THREAD_SPAWN,
                    format!("无法启动捕获存储 actor 线程: {error}"),
                )
            })?;
        Ok(Self {
            inputs: input_sender,
            outputs: output_receiver,
            capture_budget,
            thread,
        })
    }

    /// 在 actor 工作线程内构建核心并使用默认输出容量启动
    ///
    /// 构建成功后首条输出为 `Ready`，构建失败后输出 `StartupFailed` 并退出线程
    ///
    /// @param build 在 actor 工作线程执行的构建回调
    /// @return 线程启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn_with<F>(build: F) -> Result<Self, CaptureStorageActorError>
    where
        F: FnOnce() -> Result<CaptureStorageCore, PortError> + Send + 'static,
    {
        Self::spawn_with_output_capacity_and_builder(build, CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY)
    }

    /// 在 actor 工作线程内构建核心并使用指定输出容量启动
    ///
    /// 构建成功后首条输出为 `Ready`，构建失败后输出 `StartupFailed` 并退出线程
    ///
    /// @param build 在 actor 工作线程执行的构建回调
    /// @param output_capacity 有界输出通道容量，最小按一处理
    /// @return 线程启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    pub fn spawn_with_output_capacity_and_builder<F>(
        build: F,
        output_capacity: usize,
    ) -> Result<Self, CaptureStorageActorError>
    where
        F: FnOnce() -> Result<CaptureStorageCore, PortError> + Send + 'static,
    {
        Self::spawn_with_limits_and_builder(
            build,
            output_capacity,
            CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES,
        )
    }

    /// 在 actor 工作线程内构建核心并使用指定输出容量与捕获预算启动
    ///
    /// @param build 在 actor 工作线程执行的构建回调
    /// @param output_capacity 有界输出通道容量，最小按一处理
    /// @param capture_queue_bytes 捕获输入队列的最大载荷字节数
    /// @return 线程启动成功时返回 actor 句柄
    /// @throws CaptureStorageActorError 工作线程无法启动时返回
    fn spawn_with_limits_and_builder<F>(
        build: F,
        output_capacity: usize,
        capture_queue_bytes: usize,
    ) -> Result<Self, CaptureStorageActorError>
    where
        F: FnOnce() -> Result<CaptureStorageCore, PortError> + Send + 'static,
    {
        let (input_sender, input_receiver) = mpsc::channel();
        let (output_sender, output_receiver) = mpsc::sync_channel(output_capacity.max(1));
        let capture_budget = Arc::new(CaptureQueueBudget::new(capture_queue_bytes));
        let actor_budget = Arc::clone(&capture_budget);
        let thread = thread::Builder::new()
            .name(CAPTURE_STORAGE_ACTOR_THREAD_NAME.to_owned())
            .spawn(move || {
                run_capture_storage_actor_with_builder(
                    build,
                    input_receiver,
                    output_sender,
                    actor_budget,
                )
            })
            .map_err(|error| {
                CaptureStorageActorError::new(
                    CAPTURE_STORAGE_ACTOR_ERROR_THREAD_SPAWN,
                    format!("无法启动捕获存储 actor 线程: {error}"),
                )
            })?;
        Ok(Self {
            inputs: input_sender,
            outputs: output_receiver,
            capture_budget,
            thread,
        })
    }

    /// 向 actor 输入邮箱投递一条输入并立即返回
    ///
    /// @param input 命令、剪贴板完成、效果完成或关闭输入
    /// @return 输入成功入队时返回 `Ok(())`
    /// @throws CaptureStorageActorError 捕获队列满或 actor 输入通道关闭时返回
    pub fn submit(&self, input: CaptureStorageInput) -> Result<(), CaptureStorageActorError> {
        match self.try_submit(input) {
            Ok(()) => Ok(()),
            Err(CaptureStorageActorSubmitError::QueueFull { error, .. })
            | Err(CaptureStorageActorSubmitError::Closed(error)) => Err(error),
        }
    }

    /// 尝试投递输入并在捕获队列满时归还原始输入
    ///
    /// @param input 命令、剪贴板完成、效果完成或关闭输入
    /// @return 输入成功入队时返回 `Ok(())`，失败时返回保留原始输入或稳定错误的原因
    /// @throws CaptureStorageActorSubmitError 捕获队列已满或 actor 输入通道关闭时返回
    pub fn try_submit(
        &self,
        input: CaptureStorageInput,
    ) -> Result<(), CaptureStorageActorSubmitError> {
        let capture_bytes = capture_input_bytes(&input);
        if !self.capture_budget.try_reserve(capture_bytes) {
            return Err(CaptureStorageActorSubmitError::QueueFull {
                error: CaptureStorageActorError::new(
                    CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL,
                    "捕获输入队列已达到字节预算上限",
                ),
                input: Box::new(input),
            });
        }
        if self.inputs.send((input, capture_bytes)).is_err() {
            self.capture_budget.release(capture_bytes);
            return Err(CaptureStorageActorSubmitError::Closed(
                CaptureStorageActorError::new(
                    CAPTURE_STORAGE_ACTOR_ERROR_INPUT_CHANNEL_CLOSED,
                    "捕获存储 actor 输入通道已关闭",
                ),
            ));
        }
        Ok(())
    }

    /// 读取当前排队捕获载荷字节数
    ///
    /// @return 已计入预算且尚未被 actor 接收的捕获载荷字节数
    pub fn queued_capture_bytes(&self) -> usize {
        self.capture_budget.queued_bytes()
    }

    /// 读取排队捕获载荷的历史峰值字节数
    ///
    /// @return 自 actor 启动以来观测到的最大排队捕获载荷字节数
    pub fn peak_capture_queue_bytes(&self) -> usize {
        self.capture_budget.peak_bytes()
    }

    /// 读取捕获输入队列的字节上限
    ///
    /// @return 当前 actor 允许同时排队的最大捕获载荷字节数
    pub fn capture_queue_budget_bytes(&self) -> usize {
        self.capture_budget.limit_bytes()
    }

    /// 非阻塞地尝试接收下一条 actor 输出
    ///
    /// @return 暂无输出时返回 `Ok(None)`，有输出时返回 `Ok(Some(output))`
    /// @throws CaptureStorageActorError 输出通道关闭时返回
    pub fn try_recv_output(
        &self,
    ) -> Result<Option<CaptureStorageOutput>, CaptureStorageActorError> {
        match self.outputs.try_recv() {
            Ok(output) => Ok(Some(output)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(CaptureStorageActorError::new(
                CAPTURE_STORAGE_ACTOR_ERROR_OUTPUT_CHANNEL_CLOSED,
                "捕获存储 actor 输出通道已关闭",
            )),
        }
    }

    /// 在给定超时时间内接收下一条 actor 输出
    ///
    /// @param timeout 等待输出的最长时间
    /// @return 超时返回 `Ok(None)`，有输出时返回 `Ok(Some(output))`
    /// @throws CaptureStorageActorError 输出通道关闭时返回
    pub fn recv_output_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<CaptureStorageOutput>, CaptureStorageActorError> {
        match self.outputs.recv_timeout(timeout) {
            Ok(output) => Ok(Some(output)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(CaptureStorageActorError::new(
                CAPTURE_STORAGE_ACTOR_ERROR_OUTPUT_CHANNEL_CLOSED,
                "捕获存储 actor 输出通道已关闭",
            )),
        }
    }

    /// 请求 actor 进入关闭流程
    ///
    /// 关闭输入不占用捕获预算，队列已满时仍可立即投递
    ///
    /// @return 关闭输入成功入队时返回 `Ok(())`
    /// @throws CaptureStorageActorError actor 输入通道关闭时返回
    pub fn request_shutdown(&self) -> Result<(), CaptureStorageActorError> {
        self.submit(CaptureStorageInput::Shutdown)
    }

    /// 请求关闭并等待 actor 工作线程退出
    ///
    /// 本方法持续排空输出通道，避免输出队列已满时工作线程无法处理关闭输入
    ///
    /// @return 工作线程正常退出时返回 `Ok(())`
    /// @throws CaptureStorageActorError 工作线程发生 panic 时返回
    pub fn join(self) -> Result<(), CaptureStorageActorError> {
        let Self {
            inputs,
            outputs,
            thread,
            ..
        } = self;
        let _ = inputs.send((CaptureStorageInput::Shutdown, 0));
        drop(inputs);
        while outputs.recv().is_ok() {}
        thread.join().map_err(|_| {
            CaptureStorageActorError::new(
                CAPTURE_STORAGE_ACTOR_ERROR_THREAD_PANIC,
                "捕获存储 actor 线程异常退出",
            )
        })
    }
}

/// 在后台线程中顺序驱动 actor 核心
///
/// @param core actor 核心
/// @param inputs 输入通道接收端
/// @param outputs 有界输出通道发送端
/// @param capture_budget 与提交端共享的捕获输入字节预算
fn run_capture_storage_actor(
    mut core: CaptureStorageCore,
    inputs: Receiver<(CaptureStorageInput, usize)>,
    outputs: SyncSender<CaptureStorageOutput>,
    capture_budget: Arc<CaptureQueueBudget>,
) {
    while let Ok((input, capture_bytes)) = inputs.recv() {
        capture_budget.release(capture_bytes);
        let outputs_for_step = core.step(input);
        let mut shutdown_complete = false;
        for output in outputs_for_step {
            if matches!(output, CaptureStorageOutput::ShutdownComplete) {
                shutdown_complete = true;
            }
            if outputs.send(output).is_err() {
                return;
            }
        }
        if shutdown_complete {
            return;
        }
    }
}

/// 先在 actor 工作线程内构建核心再驱动输入循环
///
/// @param build 在 actor 工作线程执行的构建回调
/// @param inputs 输入通道接收端
/// @param outputs 有界输出通道发送端
/// @param capture_budget 与提交端共享的捕获输入字节预算
fn run_capture_storage_actor_with_builder<F>(
    build: F,
    inputs: Receiver<(CaptureStorageInput, usize)>,
    outputs: SyncSender<CaptureStorageOutput>,
    capture_budget: Arc<CaptureQueueBudget>,
) where
    F: FnOnce() -> Result<CaptureStorageCore, PortError>,
{
    let core = match build() {
        Ok(core) => {
            let ready = CaptureStorageOutput::Ready {
                revision: core.history_revision(),
                paused: core.capture_paused(),
                auto_paste_enabled: core.auto_paste_enabled(),
                ignored_source_apps: core.ignored_source_apps(),
            };
            if outputs.send(ready).is_err() {
                return;
            }
            core
        }
        Err(error) => {
            let _ = outputs.send(CaptureStorageOutput::StartupFailed { error });
            return;
        }
    };
    run_capture_storage_actor(core, inputs, outputs, capture_budget);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard_worker::{
        ClipboardDiscardReason, ClipboardPauseGate, ClipboardPollResult, ClipboardWorkerCore,
        ClipboardWorkerEvent, WritebackSuppressionToken,
    };
    use crate::fakes::{FakeClipboard, FakeHistory, FakeThumbnail};
    use crate::history_core::ThumbnailKeyUpdate;
    use crate::{
        CaptureOutcome, ClipboardObservation, ClipboardObservationPort, ClipboardRepresentation,
        ClipboardRepresentations, DeletedHistorySnapshot, ThumbnailCache,
    };
    use clipboard_domain::{
        ClipKind, ClipRecord, PasteFailureReason, PasteMode, PinnedFilter, SearchQuery,
        SensitiveState, SourceApp,
    };
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// 可手动推进的测试用单调时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct ManualClock {
        now: Arc<Mutex<Duration>>,
    }

    impl ManualClock {
        /// 创建初始时间为零的测试时钟
        ///
        /// @return 初始时间为零的手动时钟
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(Duration::ZERO)),
            }
        }

        /// 推进测试时钟
        ///
        /// @param by 单调增加的时长
        fn advance(&self, by: Duration) {
            let mut now = self.now.lock().expect("测试时钟锁不应失败");
            *now = now.saturating_add(by);
        }
    }

    impl HistoryCoreClock for ManualClock {
        fn now(&self) -> Duration {
            *self.now.lock().expect("测试时钟锁不应失败")
        }
    }

    /// 只在首次恢复调度时失败的缩略图测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct RecoveryErrorThumbnail {
        /// 首次恢复调度返回的错误
        error: Option<PortError>,
        /// 已收到的观察结果
        observations: Arc<Mutex<Vec<ClipboardObservation>>>,
    }

    impl ThumbnailPort for RecoveryErrorThumbnail {
        /// 记录传入的观察结果并返回成功
        ///
        /// @param observation 待记录的观察结果
        /// @return 当前实现始终返回 `Ok(())`
        /// @throws PortError 当前测试实现不会返回错误
        fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.observations
                .lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            Ok(())
        }

        /// 首次恢复调度返回预设错误，之后转交常规生成流程
        ///
        /// @param observation 待恢复调度的观察结果
        /// @return 首次调用返回预设错误，之后返回成功
        /// @throws PortError 首次恢复调度返回预设错误时
        fn schedule_recovery(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<(), PortError> {
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            self.generate(observation)
        }
    }

    /// 构造指定标识和文本的测试历史记录
    ///
    /// @param id 历史条目标识
    /// @param text 记录正文
    /// @return 普通文本类型的测试记录
    fn record(id: i64, text: &str) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: text.to_owned(),
            plain_text: Some(text.to_owned()),
            source_app: None,
            created_at_ms: id,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 构造带预存条目的测试历史端口
    ///
    /// @param entries 条目标识与正文列表
    /// @return 预存指定记录的历史端口
    fn stored_history(entries: &[(i64, &str)]) -> FakeHistory {
        FakeHistory::with_stored_entries(entries.iter().map(|(id, text)| {
            (
                record(*id, text),
                ClipboardRepresentations::from_plain_text(*text),
            )
        }))
    }

    /// 构造图片类型的测试条目及其内容表示
    ///
    /// @param id 历史条目标识
    /// @return 图片记录和对应内容表示
    fn image_entry(id: i64) -> (ClipRecord, ClipboardRepresentations) {
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![id as u8; 16],
        }]);
        (
            ClipRecord {
                id,
                kind: ClipKind::Image,
                preview: format!("image-{id}"),
                plain_text: None,
                source_app: None,
                created_at_ms: id,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            },
            representations,
        )
    }

    /// 计算内容表示对应的缩略图缓存键
    ///
    /// @param representations 内容表示集合
    /// @return 图片表示的缓存键
    fn thumbnail_key(representations: &ClipboardRepresentations) -> String {
        ThumbnailCache::key_for_representations(representations)
            .expect("图片条目应具有缩略图缓存键")
    }

    /// 构造 actor 控制命令输入
    ///
    /// @param request_id 调用方请求标识
    /// @param command 待执行的控制命令
    /// @return 可投递给 actor 的命令输入
    fn command(request_id: u64, command: CaptureStorageCommand) -> CaptureStorageInput {
        CaptureStorageInput::Command {
            request_id,
            command,
        }
    }

    /// 构造一次成功的剪贴板观察完成事件
    ///
    /// @param op_id 剪贴板操作序号
    /// @param generation 轮询代次
    /// @param platform_revision 平台变化版本
    /// @param text 观察到的纯文本
    /// @return 携带已准备观察结果的 actor 输入
    fn poll_observed(
        op_id: u64,
        generation: u64,
        platform_revision: Option<u64>,
        text: &str,
    ) -> CaptureStorageInput {
        poll_observed_value(
            op_id,
            generation,
            platform_revision,
            ClipboardObservation::new(text, None, op_id as i64),
        )
    }

    /// 构造携带预计算结果的剪贴板观察完成事件
    ///
    /// @param op_id 剪贴板操作序号
    /// @param generation 轮询代次
    /// @param platform_revision 平台变化版本
    /// @param observation 待预计算的观察结果
    /// @return 携带已准备观察结果的 actor 输入
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn poll_observed_value(
        op_id: u64,
        generation: u64,
        platform_revision: Option<u64>,
        observation: ClipboardObservation,
    ) -> CaptureStorageInput {
        let prepared = observation.prepare_capture();
        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::PollCompleted {
            op_id,
            generation,
            platform_revision,
            result: Ok(ClipboardPollResult::Observed {
                observation,
                prepared,
            }),
        })
    }

    /// 构造一次已丢弃的剪贴板观察完成事件
    ///
    /// @param op_id 剪贴板操作序号
    /// @param generation 轮询代次
    /// @param platform_revision 平台变化版本
    /// @param reason 丢弃原因
    /// @return 携带丢弃原因的 actor 输入
    fn poll_discarded(
        op_id: u64,
        generation: u64,
        platform_revision: Option<u64>,
        reason: ClipboardDiscardReason,
    ) -> CaptureStorageInput {
        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::PollCompleted {
            op_id,
            generation,
            platform_revision,
            result: Ok(ClipboardPollResult::Discarded { reason }),
        })
    }

    /// 只投递一条预设观察结果的测试观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    struct SingleObservationPort {
        /// 尚未消费的预设观察
        observation: Option<ClipboardObservation>,
        /// 最近一次轮询消费的平台变化版本
        consumed_revision: Option<u64>,
    }

    impl ClipboardObservationPort for SingleObservationPort {
        /// 消费并返回预设观察结果
        ///
        /// @return 有预设观察时返回观察结果，消费后返回 `None`
        /// @throws PortError 当前测试实现不会返回错误
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            let observation = self.observation.take();
            self.consumed_revision = observation.as_ref().map(|_| 1);
            Ok(observation)
        }

        /// 返回最近一次轮询消费的平台变化版本
        ///
        /// @return 消费过观察时返回固定版本，否则返回 `None`
        fn last_consumed_revision(&self) -> Option<u64> {
            self.consumed_revision
        }
    }

    /// 构造一次成功的剪贴板写回完成事件
    ///
    /// @param request_id 调用方写回请求标识
    /// @param op_id 剪贴板操作序号
    /// @param write_revision 写回后的平台变化版本
    /// @param text 写回的纯文本
    /// @return 携带写回抑制令牌的 actor 输入
    fn write_completed(
        request_id: u64,
        op_id: u64,
        write_revision: Option<u64>,
        text: &str,
    ) -> CaptureStorageInput {
        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::WriteCompleted {
            request_id,
            token: WritebackSuppressionToken {
                op_id,
                write_revision,
                representations: ClipboardRepresentations::from_plain_text(text),
            },
        })
    }

    /// 构造仅匹配指定文本的搜索查询
    ///
    /// @param text 搜索文本
    /// @return 使用固定分页参数的搜索查询
    fn search_query(text: &str) -> SearchQuery {
        SearchQuery {
            text: text.to_owned(),
            offset: 0,
            limit: 20,
            kind: None,
            pinned_filter: PinnedFilter::All,
        }
    }

    /// 验证搜索与详情响应回传请求标识、查询标识和修订号
    #[test]
    fn search_and_details_report_request_query_and_revision() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());

        let outputs = core.step(poll_observed(1, 0, None, "first"));
        let batch = match outputs.as_slice() {
            [CaptureStorageOutput::Committed(batch)] => batch,
            other => panic!("预期捕获提交，实际为 {other:?}"),
        };
        assert_eq!(batch.revision, 1);
        assert_eq!(batch.request_id, None);
        assert!(matches!(
            batch.events.as_slice(),
            [UiEvent::ClipboardAdded(record)] if record.id == 1
        ));

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::Search {
                query_id: 7,
                query: search_query(""),
            },
        ));
        match outputs.as_slice() {
            [CaptureStorageOutput::SearchResult {
                request_id,
                query_id,
                revision,
                result: Ok(page),
            }] => {
                assert_eq!(*request_id, 11);
                assert_eq!(*query_id, 7);
                assert_eq!(*revision, 1);
                assert_eq!(page.items.len(), 1);
                assert_eq!(page.items[0].id, 1);
            }
            other => panic!("预期带版本搜索响应，实际为 {other:?}"),
        }

        let outputs = core.step(command(
            12,
            CaptureStorageCommand::GetRecordDetails { id: 1 },
        ));
        match outputs.as_slice() {
            [CaptureStorageOutput::RecordDetails {
                request_id,
                id,
                revision,
                result: Ok(Some(details)),
            }] => {
                assert_eq!(*request_id, 12);
                assert_eq!(*id, 1);
                assert_eq!(*revision, 1);
                assert_eq!(details.record.id, 1);
                assert_eq!(details.record.plain_text.as_deref(), Some("first"));
                assert_eq!(details.representations.plain_text(), Some("first"));
            }
            other => panic!("预期详情响应，实际为 {other:?}"),
        }

        let outputs = core.step(command(13, CaptureStorageCommand::TogglePinned { id: 1 }));
        let batch = match outputs.as_slice() {
            [CaptureStorageOutput::Committed(batch)] => batch,
            other => panic!("预期固定提交，实际为 {other:?}"),
        };
        assert_eq!(batch.revision, 2);
        assert_eq!(batch.request_id, Some(13));
        assert!(matches!(
            batch.events.as_slice(),
            [UiEvent::ClipboardUpdated(record)] if record.pinned
        ));

        let outputs = core.step(command(
            14,
            CaptureStorageCommand::Search {
                query_id: 8,
                query: search_query(""),
            },
        ));
        match outputs.as_slice() {
            [CaptureStorageOutput::SearchResult {
                revision,
                result: Ok(page),
                ..
            }] => {
                assert_eq!(*revision, 2);
                assert!(page.items[0].pinned);
            }
            other => panic!("预期固定后的搜索响应，实际为 {other:?}"),
        }

        let outputs = core.step(command(
            15,
            CaptureStorageCommand::GetRecordDetails { id: 99 },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::RecordDetails {
                revision: 2,
                result: Ok(None),
                ..
            }]
        ));
    }

    /// 验证捕获和删除失败时不发布事件也不推进修订号
    #[test]
    fn failed_capture_and_delete_do_not_publish_or_advance_revision() {
        let mut core = CaptureStorageCore::new(
            FakeHistory::default()
                .failing_capture(PortError::new("history_write_failed", "历史写入失败")),
        );

        let outputs = core.step(poll_observed(1, 0, None, "failed"));
        match outputs.as_slice() {
            [CaptureStorageOutput::Error {
                request_id: None,
                revision: 0,
                error,
            }] => assert_eq!(error.code, "history_write_failed"),
            other => panic!("预期捕获失败错误，实际为 {other:?}"),
        }
        assert_eq!(core.history_revision(), 0);
        let outputs = core.step(command(
            20,
            CaptureStorageCommand::Search {
                query_id: 1,
                query: search_query(""),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::SearchResult {
                revision: 0,
                result: Ok(page),
                ..
            }] if page.items.is_empty()
        ));

        let mut core = CaptureStorageCore::new(
            stored_history(&[(1, "keep")])
                .failing_delete(PortError::new("history_delete_failed", "历史删除失败")),
        );
        let outputs = core.step(command(21, CaptureStorageCommand::Delete { id: 1 }));
        match outputs.as_slice() {
            [CaptureStorageOutput::Error {
                request_id: Some(21),
                revision: 0,
                error,
            }] => assert_eq!(error.code, "history_delete_failed"),
            other => panic!("预期删除失败错误，实际为 {other:?}"),
        }
        assert_eq!(core.history_revision(), 0);
        let outputs = core.step(command(
            22,
            CaptureStorageCommand::GetRecordDetails { id: 1 },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::RecordDetails {
                revision: 0,
                result: Ok(Some(_)),
                ..
            }]
        ));
    }

    /// 验证暂停确认拒绝旧代次并在恢复后继续处理
    #[test]
    fn pause_confirmation_rejects_old_generation_and_resumes() {
        let pause_gate = ClipboardPauseGate::new();
        let mut core =
            CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate.clone());

        let outputs = core.step(command(
            1,
            CaptureStorageCommand::PauseCapture { paused: true },
        ));
        match outputs.as_slice() {
            [CaptureStorageOutput::StateChanged {
                request_id,
                paused,
                revision,
                event,
            }] => {
                assert_eq!(*request_id, 1);
                assert!(*paused);
                assert_eq!(*revision, 0);
                assert_eq!(*event, UiEvent::CaptureStateChanged { paused: true });
            }
            other => panic!("预期暂停确认，实际为 {other:?}"),
        }
        let paused_snapshot = pause_gate.snapshot();
        assert!(paused_snapshot.is_paused());
        assert_eq!(paused_snapshot.generation(), 1);

        assert!(core.step(poll_observed(1, 0, None, "old")).is_empty());
        assert!(core.step(poll_observed(2, 1, None, "paused")).is_empty());
        assert_eq!(core.history_revision(), 0);

        let outputs = core.step(command(
            2,
            CaptureStorageCommand::PauseCapture { paused: false },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::StateChanged {
                paused: false,
                revision: 0,
                ..
            }]
        ));
        assert_eq!(pause_gate.snapshot().generation(), 2);

        assert!(core.step(poll_observed(3, 1, None, "stale")).is_empty());
        let outputs = core.step(poll_observed(4, 2, None, "resumed"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 1
                    && matches!(batch.events.as_slice(), [UiEvent::ClipboardAdded(_)])
        ));
        assert_eq!(core.history_revision(), 1);
    }

    /// 验证选择写回提交最近使用并请求后续效果
    #[test]
    fn selection_writeback_commits_mark_used_and_requests_effects() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));

        let outputs = core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::BeginWriteFence { request_id: 10 }
            )]
        );

        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        match outputs.as_slice() {
            [CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::WriteWithinFence {
                request_id,
                record,
                representations,
                mode,
            })] => {
                assert_eq!(*request_id, 10);
                assert_eq!(record.id, 1);
                assert_eq!(representations.plain_text(), Some("alpha"));
                assert_eq!(*mode, PasteMode::Default);
            }
            other => panic!("预期栅栏内写回命令，实际为 {other:?}"),
        }

        let outputs = core.step(write_completed(10, 5, Some(50), "alpha"));
        assert_eq!(outputs.len(), 2);
        match &outputs[0] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 1);
                assert_eq!(batch.request_id, Some(10));
                assert_eq!(
                    batch.events,
                    vec![UiEvent::ClipboardWriteCompleted { id: 1 }]
                );
            }
            other => panic!("预期最近使用时间提交，实际为 {other:?}"),
        }
        assert_eq!(
            outputs[1],
            CaptureStorageOutput::EffectRequest {
                request_id: 10,
                generation: 1,
                effect: CaptureEffectRequest::RestoreForeground {
                    id: 1,
                    auto_paste: true,
                },
            }
        );

        assert!(core.step(poll_observed(6, 0, Some(50), "alpha")).is_empty());
        assert_eq!(core.history_revision(), 1);

        let outputs = core.step(poll_observed(7, 0, Some(51), "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 2
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));

        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::EffectRequest {
                request_id: 10,
                generation: 1,
                effect: CaptureEffectRequest::AutoPaste { id: 1 },
            }]
        );

        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::AutoPaste {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                revision: 2,
                events: vec![UiEvent::PasteCompleted { id: 1 }],
            }]
        );
        assert!(!core.has_pending_selection());
    }

    /// 验证写回失败不会建立写回抑制
    #[test]
    fn write_failure_does_not_arm_suppression() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));

        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFailed {
                request_id: 10,
                op_id: 5,
                error: PortError::new("clipboard_write_failed", "剪贴板写回失败"),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                revision: 0,
                events,
            }] if matches!(
                events.as_slice(),
                [UiEvent::Error { code }] if *code == ErrorCode::ClipboardWriteFailed
            )
        ));

        let outputs = core.step(poll_observed(6, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 1
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));
    }

    /// 验证最近使用提交失败时仍确认写回并请求效果
    #[test]
    fn mark_used_failure_still_confirms_writeback_and_requests_effects() {
        let mut core = CaptureStorageCore::new(
            stored_history(&[(1, "alpha")])
                .failing_mark_used(PortError::new("mark_used_failed", "最近使用时间无法保存")),
        );
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));

        let outputs = core.step(write_completed(10, 5, None, "alpha"));
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            outputs[0],
            CaptureStorageOutput::CommandEvents {
                request_id: 10,
                revision: 0,
                events: vec![
                    UiEvent::ClipboardWriteCompleted { id: 1 },
                    UiEvent::Error {
                        code: ErrorCode::MarkUsedFailed,
                    },
                ],
            }
        );
        assert_eq!(
            outputs[1],
            CaptureStorageOutput::EffectRequest {
                request_id: 10,
                generation: 1,
                effect: CaptureEffectRequest::RestoreForeground {
                    id: 1,
                    auto_paste: true,
                },
            }
        );
        assert_eq!(core.history_revision(), 0);

        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::EffectRequest {
                effect: CaptureEffectRequest::AutoPaste { id: 1 },
                ..
            }]
        ));
        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::AutoPaste {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::SelectionSettled {
                revision: 0,
                events,
                ..
            }] if events == &vec![UiEvent::PasteCompleted { id: 1 }]
        ));
    }

    /// 验证记录缺失时取消写回栅栏并刷新排队命令
    #[test]
    fn missing_record_cancels_fence_and_flushes_queued_commands() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 99,
                mode: PasteMode::Default,
            },
        ));
        assert!(core
            .step(command(20, CaptureStorageCommand::Delete { id: 1 }))
            .is_empty());
        assert_eq!(core.queued_command_len(), 1);

        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        assert_eq!(outputs.len(), 3);
        assert_eq!(
            outputs[0],
            CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::CancelWriteFence {
                request_id: 10,
            })
        );
        match &outputs[1] {
            CaptureStorageOutput::SelectionSettled {
                request_id,
                id,
                revision,
                events,
            } => {
                assert_eq!(*request_id, 10);
                assert_eq!(*id, 99);
                assert_eq!(*revision, 0);
                assert!(matches!(
                    events.as_slice(),
                    [UiEvent::Error { code }] if *code == ErrorCode::ClipNotFound
                ));
            }
            other => panic!("预期选择收尾错误，实际为 {other:?}"),
        }
        match &outputs[2] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 1);
                assert_eq!(batch.request_id, Some(20));
                assert_eq!(
                    batch.events,
                    vec![
                        UiEvent::ClipboardDeleted { id: 1 },
                        UiEvent::DeleteUndoAvailable { count: 1 },
                    ]
                );
            }
            other => panic!("预期排队的删除提交，实际为 {other:?}"),
        }
        assert_eq!(core.queued_command_len(), 0);
        assert!(!core.has_pending_selection());
    }

    /// 验证新选择取消旧栅栏且过期写回建立抑制
    #[test]
    fn new_selection_cancels_old_fence_and_stale_write_arms_suppression() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::Select {
                id: 2,
                mode: PasteMode::PlainText,
            },
        ));
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::SelectionCancelled {
                    request_id: 10,
                    generation: 1,
                    revision: 0,
                },
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::CancelWriteFence {
                    request_id: 10
                }),
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::BeginWriteFence {
                    request_id: 11
                }),
            ]
        );

        assert!(core
            .step(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::WriteFenceReady { request_id: 10 }
            ))
            .is_empty());
        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 11 },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::WriteWithinFence {
                    request_id: 11,
                    record,
                    mode: PasteMode::PlainText,
                    ..
                }
            )] if record.id == 2
        ));

        let outputs = core.step(command(12, CaptureStorageCommand::CancelSelection));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 11,
                generation: 2,
                revision: 0,
            }]
        );

        assert!(core.step(write_completed(11, 5, None, "beta")).is_empty());
        assert_eq!(core.history_revision(), 0);
        assert!(core.step(poll_observed(6, 0, None, "beta")).is_empty());
        assert_eq!(core.history_revision(), 0);
        let outputs = core.step(poll_observed(7, 0, None, "gamma"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 1
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardAdded(record)] if record.plain_text.as_deref() == Some("gamma")
                    )
        ));
    }

    /// 验证在途写回被新选择覆盖后等待旧结果再启动最新栅栏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn new_selection_during_write_waits_for_old_result_before_starting_latest_fence() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta")]));
        assert_eq!(
            core.step(command(
                10,
                CaptureStorageCommand::Select {
                    id: 1,
                    mode: PasteMode::Default,
                },
            )),
            vec![CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::BeginWriteFence { request_id: 10 },
            )]
        );
        assert!(matches!(
            core.step(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
            ))
            .as_slice(),
            [CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::WriteWithinFence { request_id: 10, .. }
            )]
        ));

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::Select {
                id: 2,
                mode: PasteMode::PlainText,
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 10,
                generation: 1,
                revision: 0,
            }]
        );
        assert_eq!(core.pending_selection_id(), Some(2));
        assert!(core.has_pending_selection());

        assert!(core
            .step(command(20, CaptureStorageCommand::TogglePinned { id: 1 },))
            .is_empty());
        assert_eq!(core.queued_command_len(), 1);

        let outputs = core.step(write_completed(10, 5, Some(50), "alpha"));
        assert_eq!(outputs.len(), 2);
        match &outputs[0] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 1);
                assert_eq!(batch.request_id, Some(10));
                assert_eq!(
                    batch.events,
                    vec![UiEvent::ClipboardWriteCompleted { id: 1 }]
                );
            }
            other => panic!("预期旧条目写回确认，实际为 {other:?}"),
        }
        assert_eq!(
            outputs[1],
            CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::BeginWriteFence {
                request_id: 11,
            })
        );
        assert_eq!(core.queued_command_len(), 1);

        assert!(matches!(
            core.step(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::WriteFenceReady { request_id: 11 },
            ))
            .as_slice(),
            [CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::WriteWithinFence {
                    request_id: 11,
                    record,
                    mode: PasteMode::PlainText,
                    ..
                }
            )] if record.id == 2
        ));
        let outputs = core.step(write_completed(11, 7, Some(51), "beta"));
        assert_eq!(outputs.len(), 3);
        match &outputs[0] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 2);
                assert_eq!(batch.request_id, Some(11));
                assert_eq!(
                    batch.events,
                    vec![UiEvent::ClipboardWriteCompleted { id: 2 }]
                );
            }
            other => panic!("预期最新条目写回确认，实际为 {other:?}"),
        }
        assert_eq!(
            outputs[1],
            CaptureStorageOutput::EffectRequest {
                request_id: 11,
                generation: 2,
                effect: CaptureEffectRequest::RestoreForeground {
                    id: 2,
                    auto_paste: true,
                },
            }
        );
        match &outputs[2] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 3);
                assert_eq!(batch.request_id, Some(20));
                assert!(matches!(
                    batch.events.as_slice(),
                    [UiEvent::ClipboardUpdated(record)] if record.pinned
                ));
            }
            other => panic!("预期排队固定提交，实际为 {other:?}"),
        }
        assert_eq!(core.queued_command_len(), 0);
    }

    /// 验证被取代的写回失败后启动最新选择且不建立写回抑制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn superseded_write_failure_starts_latest_selection_without_suppression() {
        let mut core =
            CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta"), (3, "gamma")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::Select {
                id: 2,
                mode: PasteMode::Default,
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 10,
                generation: 1,
                revision: 0,
            }]
        );
        let outputs = core.step(command(
            12,
            CaptureStorageCommand::Select {
                id: 3,
                mode: PasteMode::PlainText,
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 11,
                generation: 2,
                revision: 0,
            }]
        );
        assert_eq!(core.pending_selection_id(), Some(3));

        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFailed {
                request_id: 10,
                op_id: 5,
                error: PortError::new("clipboard_write_failed", "旧写回失败"),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::BeginWriteFence { request_id: 12 }
            )]
        );
        assert_eq!(core.history_revision(), 0);

        let outputs = core.step(poll_observed(6, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 1
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));

        assert!(matches!(
            core.step(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::WriteFenceReady { request_id: 12 },
            ))
            .as_slice(),
            [CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::WriteWithinFence {
                    request_id: 12,
                    record,
                    mode: PasteMode::PlainText,
                    ..
                }
            )] if record.id == 3
        ));
    }

    /// 验证被取代写回的协议拒绝仍会推进最新待启动选择
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn protocol_rejection_of_superseded_write_starts_latest_selection() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        assert_eq!(
            core.step(command(
                11,
                CaptureStorageCommand::Select {
                    id: 2,
                    mode: PasteMode::PlainText,
                },
            )),
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 10,
                generation: 1,
                revision: 0,
            }]
        );

        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(10),
                code: "clipboard_write_protocol_violation",
            },
        ));
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::Error {
                    request_id: Some(10),
                    revision: 0,
                    error: PortError::new(
                        "clipboard_write_protocol_violation",
                        "剪贴板 worker 拒绝了控制命令",
                    ),
                },
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::BeginWriteFence {
                    request_id: 11,
                }),
            ]
        );
        assert_eq!(core.pending_selection_id(), Some(2));
        assert!(matches!(
            core.step(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::WriteFenceReady { request_id: 11 },
            ))
            .as_slice(),
            [CaptureStorageOutput::ClipboardCommand(
                CaptureClipboardCommand::WriteWithinFence {
                    request_id: 11,
                    record,
                    mode: PasteMode::PlainText,
                    ..
                }
            )] if record.id == 2
        ));
    }

    /// 验证选择屏障期间命令排队并按顺序执行
    #[test]
    fn commands_wait_for_selection_barrier_and_execute_in_order() {
        let mut core =
            CaptureStorageCore::new(stored_history(&[(1, "alpha")])).with_auto_paste_enabled(false);
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        assert!(core
            .step(command(20, CaptureStorageCommand::TogglePinned { id: 1 }))
            .is_empty());
        assert!(core
            .step(command(21, CaptureStorageCommand::Delete { id: 1 }))
            .is_empty());
        assert_eq!(core.queued_command_len(), 2);

        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        let outputs = core.step(write_completed(10, 5, None, "alpha"));
        assert_eq!(outputs.len(), 4);
        assert!(matches!(
            &outputs[0],
            CaptureStorageOutput::Committed(batch)
                if batch.revision == 1 && batch.request_id == Some(10)
        ));
        assert!(matches!(
            &outputs[1],
            CaptureStorageOutput::EffectRequest {
                request_id: 10,
                generation: 1,
                effect: CaptureEffectRequest::RestoreForeground { id: 1, .. },
            }
        ));
        match &outputs[2] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 2);
                assert_eq!(batch.request_id, Some(20));
                assert!(matches!(
                    batch.events.as_slice(),
                    [UiEvent::ClipboardUpdated(record)] if record.pinned
                ));
            }
            other => panic!("预期排队的固定提交，实际为 {other:?}"),
        }
        match &outputs[3] {
            CaptureStorageOutput::Committed(batch) => {
                assert_eq!(batch.revision, 3);
                assert_eq!(batch.request_id, Some(21));
                assert_eq!(
                    batch.events,
                    vec![
                        UiEvent::ClipboardDeleted { id: 1 },
                        UiEvent::DeleteUndoAvailable { count: 1 },
                    ]
                );
            }
            other => panic!("预期排队的删除提交，实际为 {other:?}"),
        }
        assert_eq!(core.queued_command_len(), 0);
        assert_eq!(core.history_revision(), 3);

        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                revision: 3,
                events: Vec::new(),
            }]
        );
    }

    /// 验证前台恢复失败时跳过自动粘贴并带错误结算
    #[test]
    fn foreground_failure_skips_auto_paste_and_settles_with_errors() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        core.step(write_completed(10, 5, None, "alpha"));

        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Err(PortError::new("foreground_unavailable", "无法恢复窗口")),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                revision: 1,
                events: vec![
                    UiEvent::Error {
                        code: ErrorCode::ForegroundRestoreFailed,
                    },
                    UiEvent::PasteFailed {
                        id: 1,
                        reason: PasteFailureReason::ForegroundUnavailable,
                    },
                ],
            }]
        );
        assert!(!core.has_pending_selection());
    }

    /// 验证新选择后迟到的自动粘贴结果被忽略
    #[test]
    fn late_auto_paste_result_is_ignored_after_new_selection() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        core.step(write_completed(10, 5, None, "alpha"));
        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::EffectRequest {
                effect: CaptureEffectRequest::AutoPaste { id: 1 },
                ..
            }]
        ));

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::Select {
                id: 2,
                mode: PasteMode::Default,
            },
        ));
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::SelectionCancelled {
                    request_id: 10,
                    generation: 1,
                    revision: 1,
                },
                CaptureStorageOutput::EffectCancel { generation: 1 },
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::BeginWriteFence {
                    request_id: 11
                }),
            ]
        );

        assert!(core
            .step(CaptureStorageInput::Effect(
                CaptureEffectCompletion::AutoPaste {
                    request_id: 10,
                    generation: 1,
                    result: Err(PortError::new("paste_failed", "迟到的失败")),
                }
            ))
            .is_empty());
        assert_eq!(core.pending_selection_id(), Some(2));

        let outputs = core.step(command(12, CaptureStorageCommand::CancelSelection));
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::SelectionCancelled {
                    request_id: 11,
                    generation: 2,
                    revision: 1,
                },
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::CancelWriteFence {
                    request_id: 11
                }),
            ]
        );
        assert!(!core.has_pending_selection());
    }

    /// 验证批量删除、撤销与清空确认保持修订号契约
    #[test]
    fn delete_many_undo_and_clear_confirmation_keep_revision_contract() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());
        core.step(poll_observed(1, 0, None, "one"));
        core.step(poll_observed(2, 0, None, "two"));
        assert_eq!(core.history_revision(), 2);

        let outputs = core.step(command(
            20,
            CaptureStorageCommand::DeleteMany { ids: vec![1, 2] },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 3
                    && batch.request_id == Some(20)
                    && batch.invalidated_ids == vec![1, 2]
        ));

        let outputs = core.step(command(21, CaptureStorageCommand::UndoDelete));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 4
                    && batch.request_id == Some(21)
                    && batch.events.iter().any(|event| matches!(
                        event,
                        UiEvent::DeleteUndoCompleted { count: 2 }
                    ))
        ));

        let outputs = core.step(command(22, CaptureStorageCommand::ClearAll));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::CommandEvents {
                request_id: 22,
                revision: 4,
                events,
            }] if events == &vec![UiEvent::ClearAllConfirmationRequired]
        ));
        let outputs = core.step(command(23, CaptureStorageCommand::ConfirmClearAll));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 5 && batch.request_id == Some(23)
        ));

        let outputs = core.step(command(
            24,
            CaptureStorageCommand::SetSourceAppIgnored {
                process_name: "/Applications/Secret.App --hidden".into(),
                ignored: true,
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 6
                    && batch.events == vec![
                        UiEvent::SourceAppIgnoreChanged {
                            process_name: "secret.app".into(),
                            ignored: true,
                        },
                        UiEvent::IgnoredSourceAppsChanged {
                            apps: vec!["secret.app".into()],
                        },
                    ]
        ));
    }

    /// 验证手动时钟推进后 actor 中的撤销窗口正确过期
    #[test]
    fn manual_clock_expires_undo_through_actor() {
        let clock = ManualClock::new();
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]))
            .with_clock(clock.clone())
            .with_delete_undo_window(Duration::from_secs(5));

        let outputs = core.step(command(1, CaptureStorageCommand::Delete { id: 1 }));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)] if batch.revision == 1
        ));
        clock.advance(Duration::from_secs(6));

        let outputs = core.step(command(2, CaptureStorageCommand::UndoDelete));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::CommandEvents {
                request_id: 2,
                revision: 1,
                events: vec![UiEvent::DeleteUndoUnavailable],
            }]
        );
        assert_eq!(core.history_revision(), 1);
        let outputs = core.step(command(
            3,
            CaptureStorageCommand::GetRecordDetails { id: 1 },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::RecordDetails {
                revision: 1,
                result: Ok(None),
                ..
            }]
        ));
    }

    /// 验证自动粘贴开关变化保留已捕获意图并检查当前开关
    #[test]
    fn auto_paste_setting_change_preserves_intent_and_checks_current_switch() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        let outputs = core.step(command(
            11,
            CaptureStorageCommand::SetAutoPasteEnabled { enabled: false },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::CommandEvents {
                request_id: 11,
                revision: 0,
                events: Vec::new(),
            }]
        );
        assert!(!core.auto_paste_enabled());
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        let outputs = core.step(write_completed(10, 5, None, "alpha"));
        assert_eq!(
            outputs[1],
            CaptureStorageOutput::EffectRequest {
                request_id: 10,
                generation: 1,
                effect: CaptureEffectRequest::RestoreForeground {
                    id: 1,
                    auto_paste: true,
                },
            }
        );
        let outputs = core.step(CaptureStorageInput::Effect(
            CaptureEffectCompletion::ForegroundRestore {
                request_id: 10,
                generation: 1,
                result: Ok(()),
            },
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                revision: 1,
                events: Vec::new(),
            }]
        );
    }

    /// 验证丢弃事件遵守写回顺序并清除写回抑制
    #[test]
    fn discarded_event_respects_write_order_and_clears_suppression() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        core.step(write_completed(10, 5, None, "alpha"));
        assert!(core
            .step(poll_discarded(4, 0, None, ClipboardDiscardReason::Platform))
            .is_empty());
        assert!(core.step(poll_observed(6, 0, None, "alpha")).is_empty());
        assert_eq!(core.history_revision(), 1);

        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            20,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 20 },
        ));
        core.step(write_completed(20, 5, None, "alpha"));
        assert!(core
            .step(poll_discarded(6, 0, None, ClipboardDiscardReason::Platform))
            .is_empty());
        let outputs = core.step(poll_observed(7, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 2
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));
    }

    /// 验证当前代次的大小限制丢弃产生与同步路径一致的稳定错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn size_limit_discard_emits_stable_error_for_current_generation() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());

        let outputs = core.step(poll_discarded(
            1,
            0,
            Some(1),
            ClipboardDiscardReason::SizeLimit,
        ));

        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 0,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
        assert_eq!(core.history_revision(), 0);
    }

    /// 验证旧代次或暂停中的大小限制丢弃不会向界面泄露错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn stale_or_paused_size_limit_discard_does_not_emit_error() {
        let pause_gate = ClipboardPauseGate::new();
        let mut core =
            CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate.clone());

        core.step(command(
            1,
            CaptureStorageCommand::PauseCapture { paused: true },
        ));
        assert!(core
            .step(poll_discarded(
                1,
                1,
                Some(1),
                ClipboardDiscardReason::SizeLimit,
            ))
            .is_empty());

        core.step(command(
            2,
            CaptureStorageCommand::PauseCapture { paused: false },
        ));
        assert!(core
            .step(poll_discarded(
                2,
                1,
                Some(2),
                ClipboardDiscardReason::SizeLimit,
            ))
            .is_empty());

        let outputs = core.step(poll_discarded(
            3,
            2,
            Some(3),
            ClipboardDiscardReason::SizeLimit,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 0,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );

        let mut paused_core = CaptureStorageCore::new(FakeHistory::default());
        paused_core.step(command(
            4,
            CaptureStorageCommand::PauseCapture { paused: true },
        ));
        assert!(paused_core
            .step(poll_discarded(
                4,
                0,
                None,
                ClipboardDiscardReason::SizeLimit,
            ))
            .is_empty());
    }

    /// 验证敏感、空表示与平台等非大小限制丢弃保持静默
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn non_size_limit_discards_remain_silent() {
        let reasons = [
            ClipboardDiscardReason::Paused,
            ClipboardDiscardReason::GenerationChanged,
            ClipboardDiscardReason::Platform,
            ClipboardDiscardReason::Empty,
            ClipboardDiscardReason::Sensitive,
        ];
        for reason in reasons {
            let mut core = CaptureStorageCore::new(FakeHistory::default());
            assert!(
                core.step(poll_discarded(1, 0, Some(1), reason)).is_empty(),
                "{reason:?} 丢弃不应产生用户错误"
            );
            assert_eq!(core.history_revision(), 0);
        }
    }

    /// 验证大小限制丢弃仍按写回顺序清理写回抑制并产生稳定错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn size_limit_discard_preserves_writeback_suppression_cleanup() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        core.step(write_completed(10, 5, None, "alpha"));

        let outputs = core.step(poll_discarded(
            4,
            0,
            None,
            ClipboardDiscardReason::SizeLimit,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 1,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
        assert!(core.step(poll_observed(6, 0, None, "alpha")).is_empty());

        let outputs = core.step(poll_discarded(
            6,
            0,
            None,
            ClipboardDiscardReason::SizeLimit,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 1,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
        let outputs = core.step(poll_observed(7, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 2
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));
    }

    /// 验证超限内容即使含敏感标记也返回大小限制错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn oversized_marked_content_emits_size_limit_error() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());
        let observation = ClipboardObservation::new(
            format!(
                "token=do-not-store-{}",
                "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
            ),
            None,
            1,
        );

        let outputs = core.step(poll_observed_value(1, 0, Some(1), observation));

        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 0,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
        assert_eq!(core.history_revision(), 0);
    }

    /// 验证普通敏感内容仍保持静默丢弃
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn sensitive_observed_content_is_silently_discarded() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());
        let observation = ClipboardObservation::new("token=do-not-store", None, 1);

        let outputs = core.step(poll_observed_value(1, 0, Some(1), observation));

        assert!(outputs.is_empty());
        assert_eq!(core.history_revision(), 0);
    }

    /// 验证平台敏感状态先于大小限制静默丢弃
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn platform_sensitive_oversized_content_is_silently_discarded() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());
        let observation = ClipboardObservation::with_sensitive_state(
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
            None,
            1,
            SensitiveState::Excluded,
        );

        let outputs = core.step(poll_observed_value(1, 0, Some(1), observation));

        assert!(outputs.is_empty());
        assert_eq!(core.history_revision(), 0);
    }

    /// 验证忽略来源先于大小限制静默丢弃
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn ignored_source_oversized_content_is_silently_discarded() {
        let mut core = CaptureStorageCore::new(FakeHistory::default());
        core.step(command(
            10,
            CaptureStorageCommand::SetSourceAppIgnored {
                process_name: "Secret.app".into(),
                ignored: true,
            },
        ));
        let observation = ClipboardObservation::new(
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
            Some(SourceApp {
                process_name: "Secret.app".into(),
                display_name: None,
            }),
            1,
        );

        let outputs = core.step(poll_observed_value(1, 0, Some(1), observation));

        assert!(outputs.is_empty());
        assert_eq!(core.history_revision(), 1);
    }

    /// 验证超限观察返回错误前清理写回抑制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn oversized_marked_observation_clears_writeback_suppression_before_error() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        core.step(write_completed(10, 5, None, "alpha"));

        let observation = ClipboardObservation::new(
            format!(
                "token=do-not-store-{}",
                "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
            ),
            None,
            1,
        );
        let outputs = core.step(poll_observed_value(6, 0, None, observation));

        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 1,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
        let outputs = core.step(poll_observed(7, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 2
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));
    }

    /// 验证 worker 超限丢弃经 actor 转换为与同步路径一致的稳定错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn oversized_worker_poll_emits_same_error_as_sync_capture() {
        let pause_gate = ClipboardPauseGate::new();
        let mut worker = ClipboardWorkerCore::new(
            SingleObservationPort {
                observation: Some(ClipboardObservation::new(
                    "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
                    None,
                    1,
                )),
                consumed_revision: None,
            },
            FakeClipboard::default(),
            pause_gate.clone(),
        );
        let mut core = CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate);

        let event = worker.poll_once();
        let outputs = core.step(CaptureStorageInput::Clipboard(event));

        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::Error {
                request_id: None,
                revision: 0,
                error: PortError::new(
                    CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过单项大小限制",
                ),
            }]
        );
    }

    /// 验证未知请求的写回完成不会建立写回抑制
    ///
    #[test]
    fn unknown_write_completion_does_not_arm_suppression() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));

        assert!(core.step(write_completed(99, 5, None, "beta")).is_empty());
        let outputs = core.step(poll_observed(6, 0, None, "beta"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 1
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardAdded(record)]
                            if record.plain_text.as_deref() == Some("beta")
                    )
        ));
    }

    /// 验证在途写回期间未知的写回完成不会污染抑制或破坏原写回状态
    ///
    #[test]
    fn unknown_write_completion_during_in_flight_write_keeps_state_clean() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));

        assert!(core.step(write_completed(99, 5, None, "beta")).is_empty());
        let outputs = core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFailed {
                request_id: 10,
                op_id: 6,
                error: PortError::new("clipboard_write_failed", "剪贴板写回失败"),
            },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::SelectionSettled {
                request_id: 10,
                id: 1,
                ..
            }]
        ));
        let outputs = core.step(poll_observed(7, 0, None, "beta"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)] if batch.revision == 1
        ));
    }

    /// 验证迟到或重复的写回完成不会重新建立写回抑制
    ///
    #[test]
    fn late_or_duplicate_write_completion_does_not_rearm_suppression() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        let outputs = core.step(write_completed(10, 5, None, "alpha"));
        assert_eq!(outputs.len(), 2);
        assert!(core.step(poll_observed(6, 0, None, "alpha")).is_empty());

        assert!(core.step(write_completed(10, 5, None, "alpha")).is_empty());
        let outputs = core.step(poll_observed(7, 0, None, "alpha"));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Committed(batch)]
                if batch.revision == 2
                    && matches!(
                        batch.events.as_slice(),
                        [UiEvent::ClipboardUpdated(record)] if record.id == 1
                    )
        ));
    }

    /// 验证关闭取消挂起选择并拒绝后续命令
    #[test]
    fn shutdown_cancels_pending_selection_and_rejects_later_commands() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));

        let outputs = core.step(CaptureStorageInput::Shutdown);
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::SelectionCancelled {
                    request_id: 10,
                    generation: 1,
                    revision: 0,
                },
                CaptureStorageOutput::ClipboardCommand(CaptureClipboardCommand::CancelWriteFence {
                    request_id: 10
                }),
                CaptureStorageOutput::ShutdownComplete,
            ]
        );
        assert!(core.is_shutting_down());

        let outputs = core.step(command(
            11,
            CaptureStorageCommand::PauseCapture { paused: true },
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::Error {
                request_id: Some(11),
                error,
                ..
            }] if error.code == CAPTURE_STORAGE_ACTOR_ERROR_SHUTTING_DOWN
        ));
        assert!(core.step(poll_observed(2, 0, None, "late")).is_empty());
    }

    /// 验证关闭时取消在途写回之后排队的最新选择且不启动新栅栏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn shutdown_clears_in_flight_write_and_cancels_queued_selection() {
        let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha"), (2, "beta")]));
        core.step(command(
            10,
            CaptureStorageCommand::Select {
                id: 1,
                mode: PasteMode::Default,
            },
        ));
        core.step(CaptureStorageInput::Clipboard(
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 },
        ));
        assert_eq!(
            core.step(command(
                11,
                CaptureStorageCommand::Select {
                    id: 2,
                    mode: PasteMode::Default,
                },
            )),
            vec![CaptureStorageOutput::SelectionCancelled {
                request_id: 10,
                generation: 1,
                revision: 0,
            }]
        );

        let outputs = core.step(CaptureStorageInput::Shutdown);
        assert_eq!(
            outputs,
            vec![
                CaptureStorageOutput::SelectionCancelled {
                    request_id: 11,
                    generation: 2,
                    revision: 0,
                },
                CaptureStorageOutput::ShutdownComplete,
            ]
        );
        assert!(core.is_shutting_down());
        assert!(!core.has_pending_selection());
        assert_eq!(core.pending_selection_id(), None);
        assert!(core.step(write_completed(10, 5, None, "alpha")).is_empty());
    }

    /// 验证缩略图恢复按需分轮推进并投影缓存键与剩余任务状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn thumbnail_recovery_projects_resumed_updates_and_pending_state() {
        let first_entry = image_entry(1);
        let first_key = thumbnail_key(&first_entry.1);
        let second_entry = image_entry(2);
        let second_key = thumbnail_key(&second_entry.1);
        let thumbnail = FakeThumbnail::default();
        let scheduled = Arc::clone(&thumbnail.observations);
        let mut core = CaptureStorageCore::new(FakeHistory::with_stored_entries([
            first_entry,
            second_entry,
        ]))
        .with_thumbnail(thumbnail)
        .with_thumbnail_recovery_budget(1, usize::MAX);

        assert!(!core.has_pending_thumbnail_recovery());
        let outputs = core.step(command(
            100,
            CaptureStorageCommand::ResumeThumbnailGeneration,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 100,
                revision: 0,
                resumed: vec![(2, second_key.clone())],
                thumbnail_keys: vec![ThumbnailKeyUpdate {
                    id: 2,
                    key: Some(second_key),
                }],
                errors: Vec::new(),
                has_pending: true,
            }]
        );
        assert!(core.has_pending_thumbnail_recovery());
        assert_eq!(core.history_revision(), 0);

        let outputs = core.step(command(
            101,
            CaptureStorageCommand::AdvanceThumbnailRecovery,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 101,
                revision: 0,
                resumed: vec![(1, first_key.clone())],
                thumbnail_keys: vec![ThumbnailKeyUpdate {
                    id: 1,
                    key: Some(first_key),
                }],
                errors: Vec::new(),
                has_pending: false,
            }]
        );
        assert!(!core.has_pending_thumbnail_recovery());
        assert_eq!(core.history_revision(), 0);

        let outputs = core.step(command(
            102,
            CaptureStorageCommand::AdvanceThumbnailRecovery,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 102,
                revision: 0,
                resumed: Vec::new(),
                thumbnail_keys: Vec::new(),
                errors: Vec::new(),
                has_pending: false,
            }]
        );
        assert_eq!(core.history_revision(), 0);
        assert_eq!(scheduled.lock().expect("测试锁不应失败").len(), 2);
    }

    /// 验证缩略图调度错误保持修订号不变并可继续推进剩余任务
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn thumbnail_recovery_reports_errors_without_advancing_revision() {
        let schedule_error = PortError::new("thumbnail_schedule_failed", "缩略图调度失败");
        let thumbnail = RecoveryErrorThumbnail {
            error: Some(schedule_error.clone()),
            observations: Arc::new(Mutex::new(Vec::new())),
        };
        let mut core = CaptureStorageCore::new(FakeHistory::with_stored_entries([
            image_entry(1),
            image_entry(2),
        ]))
        .with_thumbnail(thumbnail)
        .with_thumbnail_recovery_budget(1, usize::MAX);

        assert!(matches!(
            core.step(poll_observed(1, 0, None, "captured")).as_slice(),
            [CaptureStorageOutput::Committed(batch)] if batch.revision == 1
        ));
        let outputs = core.step(command(
            200,
            CaptureStorageCommand::ResumeThumbnailGeneration,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 200,
                revision: 1,
                resumed: Vec::new(),
                thumbnail_keys: Vec::new(),
                errors: vec![schedule_error],
                has_pending: true,
            }]
        );
        assert_eq!(core.history_revision(), 1);

        let outputs = core.step(command(
            201,
            CaptureStorageCommand::AdvanceThumbnailRecovery,
        ));
        assert!(matches!(
            outputs.as_slice(),
            [CaptureStorageOutput::ThumbnailRecovery {
                request_id: 201,
                revision: 1,
                resumed,
                thumbnail_keys,
                errors,
                has_pending: true,
            }] if resumed.len() == 1 && thumbnail_keys.len() == 1 && errors.is_empty()
        ));
        assert_eq!(core.history_revision(), 1);
        assert!(core.has_pending_thumbnail_recovery());

        let outputs = core.step(command(
            202,
            CaptureStorageCommand::AdvanceThumbnailRecovery,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 202,
                revision: 1,
                resumed: Vec::new(),
                thumbnail_keys: Vec::new(),
                errors: Vec::new(),
                has_pending: false,
            }]
        );
        assert!(!core.has_pending_thumbnail_recovery());
        assert_eq!(core.history_revision(), 1);

        let outputs = core.step(command(
            203,
            CaptureStorageCommand::AdvanceThumbnailRecovery,
        ));
        assert_eq!(
            outputs,
            vec![CaptureStorageOutput::ThumbnailRecovery {
                request_id: 203,
                revision: 1,
                resumed: Vec::new(),
                thumbnail_keys: Vec::new(),
                errors: Vec::new(),
                has_pending: false,
            }]
        );
        assert_eq!(core.history_revision(), 1);
    }

    /// 在捕获入口阻塞以验证 actor 队列行为的测试历史端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct GatedHistory {
        inner: FakeHistory,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl HistoryPort for GatedHistory {
        fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
            self.inner.search(query)
        }

        fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
            self.inner.get(id)
        }

        fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
            self.inner.toggle_pinned(id)
        }

        fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
            self.inner.delete(id)
        }

        fn restore_deleted(
            &mut self,
            snapshot: &DeletedHistorySnapshot,
        ) -> Result<Vec<i64>, PortError> {
            self.inner.restore_deleted(snapshot)
        }

        fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
            self.inner.clear_history()
        }

        /// 在捕获入口通知测试线程并等待放行后再委托给内部历史端口
        ///
        /// @param observation 已通过预检的剪贴板观察结果
        /// @param incoming_digest 观察内容表示集合的固定大小摘要
        /// @return 内部历史端口返回的采集结果及淘汰标识
        /// @throws PortError 内部历史端口采集失败时返回
        fn capture_with_representations_prevalidated_outcome(
            &mut self,
            observation: &ClipboardObservation,
            incoming_digest: u128,
        ) -> Result<CaptureOutcome, PortError> {
            let _ = self.entered.send(());
            let _ = self.release.recv();
            self.inner
                .capture_with_representations_prevalidated_outcome(observation, incoming_digest)
        }
    }

    /// 验证捕获预算按载荷累计、满额拒绝并在 actor 接收后立即释放
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_queue_budget_accumulates_and_releases_before_processing() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_capture_queue_budget(
            CaptureStorageCore::new(history),
            16,
            8,
        )
        .expect("actor 应启动");
        assert_eq!(actor.capture_queue_budget_bytes(), 8);
        let payload = "abcd";

        actor
            .submit(poll_observed(1, 0, None, payload))
            .expect("首条捕获应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条捕获应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 0);

        actor
            .submit(poll_observed(2, 0, None, payload))
            .expect("第二条捕获应入队");
        assert_eq!(actor.queued_capture_bytes(), 4);
        actor
            .submit(poll_observed(3, 0, None, payload))
            .expect("第三条捕获应入队");
        assert_eq!(actor.queued_capture_bytes(), 8);
        let error = actor
            .submit(poll_observed(4, 0, None, payload))
            .expect_err("超预算捕获应立即失败");
        assert_eq!(error.code, CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL);
        assert_eq!(actor.queued_capture_bytes(), 8);

        release_sender.send(()).expect("应释放首条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第二条捕获应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 4);
        actor
            .submit(poll_observed(5, 0, None, payload))
            .expect("释放预算后新捕获应入队");
        assert_eq!(actor.queued_capture_bytes(), 8);
        assert_eq!(
            actor
                .submit(poll_observed(6, 0, None, payload))
                .expect_err("预算再次用尽时应拒绝")
                .code,
            CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL
        );

        release_sender.send(()).expect("应释放第二条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第三条捕获应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 4);
        release_sender.send(()).expect("应释放第三条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第五条捕获应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 0);
        assert_eq!(actor.peak_capture_queue_bytes(), 8);
        release_sender.send(()).expect("应释放第五条捕获");

        actor.request_shutdown().expect("关闭输入应可入队");
        actor.join().expect("actor 应正常关闭");
    }

    /// 验证预算只拒绝超限已观察捕获并保持其他输入可提交且有序
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_queue_full_rejects_only_observed_capture_and_keeps_other_inputs_ordered() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_capture_queue_budget(
            CaptureStorageCore::new(history),
            16,
            4,
        )
        .expect("actor 应启动");

        actor
            .submit(poll_observed(1, 0, None, "abcd"))
            .expect("首条捕获应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条捕获应进入处理");
        actor
            .submit(poll_observed(2, 0, None, "efgh"))
            .expect("第二条捕获应占满预算");
        assert_eq!(
            actor
                .submit(poll_observed(3, 0, None, "ijkl"))
                .expect_err("超预算捕获应被拒绝")
                .code,
            CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL
        );

        actor
            .submit(command(
                7,
                CaptureStorageCommand::PauseCapture { paused: true },
            ))
            .expect("队列满时控制命令仍应可入队");
        actor
            .submit(CaptureStorageInput::Effect(
                CaptureEffectCompletion::ForegroundRestore {
                    request_id: 99,
                    generation: 0,
                    result: Ok(()),
                },
            ))
            .expect("队列满时效果完成仍应可入队");
        actor
            .submit(CaptureStorageInput::Clipboard(
                ClipboardWorkerEvent::PollCompleted {
                    op_id: 10,
                    generation: 0,
                    platform_revision: None,
                    result: Ok(ClipboardPollResult::Idle),
                },
            ))
            .expect("队列满时空闲轮询仍应可入队");
        actor
            .submit(poll_discarded(
                11,
                0,
                None,
                ClipboardDiscardReason::Platform,
            ))
            .expect("队列满时丢弃轮询仍应可入队");
        actor
            .request_shutdown()
            .expect("队列满时关闭输入仍应可入队");
        assert_eq!(actor.queued_capture_bytes(), 4);

        release_sender.send(()).expect("应释放首条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第二条捕获应进入处理");
        release_sender.send(()).expect("应释放第二条捕获");

        let first = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到首条捕获提交");
        assert!(matches!(
            first,
            CaptureStorageOutput::Committed(batch) if batch.revision == 1
        ));
        let second = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到第二条捕获提交");
        assert!(matches!(
            second,
            CaptureStorageOutput::Committed(batch) if batch.revision == 2
        ));
        let pause = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到暂停确认");
        assert!(matches!(
            pause,
            CaptureStorageOutput::StateChanged {
                request_id: 7,
                paused: true,
                revision: 2,
                ..
            }
        ));
        let shutdown = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到关闭确认");
        assert_eq!(shutdown, CaptureStorageOutput::ShutdownComplete);
        actor.join().expect("actor 应正常关闭");
    }

    /// 验证捕获队列已满时 join 仍可发送关闭输入并在放行后完成
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn join_completes_when_capture_queue_is_full() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_capture_queue_budget(
            CaptureStorageCore::new(history),
            16,
            4,
        )
        .expect("actor 应启动");

        actor
            .submit(poll_observed(1, 0, None, "abcd"))
            .expect("首条捕获应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条捕获应进入处理");
        actor
            .submit(poll_observed(2, 0, None, "efgh"))
            .expect("第二条捕获应占满预算");
        assert_eq!(
            actor
                .submit(poll_observed(3, 0, None, "ijkl"))
                .expect_err("超预算捕获应被拒绝")
                .code,
            CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL
        );

        let (done_sender, done_receiver) = mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = done_sender.send(actor.join());
        });
        assert!(matches!(
            done_receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        release_sender.send(()).expect("应释放首条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第二条捕获应进入处理");
        release_sender.send(()).expect("应释放第二条捕获");
        done_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("捕获队列已满时 join 仍应在放行后完成")
            .expect("actor 应正常关闭");
        joiner.join().expect("关闭线程不应 panic");
    }

    /// 验证持续合成大对象输入下队列字节始终不超过预算且峰值受控
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn sustained_large_observations_never_exceed_capture_queue_budget() {
        const BUDGET_BYTES: usize = 64;
        const OBJECT_BYTES: usize = 32;
        const ROUNDS: usize = 32;

        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_capture_queue_budget(
            CaptureStorageCore::new(history),
            64,
            BUDGET_BYTES,
        )
        .expect("actor 应启动");
        let mut sequence = 0u64;
        let seed = format!("{sequence:032}");
        actor
            .submit(poll_observed(sequence, 0, None, &seed))
            .expect("首条合成大对象应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条合成大对象应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 0);

        let mut accepted = 1usize;
        let mut rejected = 0usize;
        for _ in 0..ROUNDS {
            for _ in 0..4 {
                sequence = sequence.saturating_add(1);
                let payload = format!("{sequence:032}");
                let input = poll_observed(sequence, 0, None, &payload);
                assert_eq!(
                    match &input {
                        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::PollCompleted {
                            result: Ok(ClipboardPollResult::Observed { observation, .. }),
                            ..
                        }) => observation.size_bytes(),
                        _ => 0,
                    },
                    OBJECT_BYTES
                );
                match actor.submit(input) {
                    Ok(()) => accepted += 1,
                    Err(error) => {
                        assert_eq!(error.code, CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL);
                        rejected += 1;
                    }
                }
                assert!(actor.queued_capture_bytes() <= BUDGET_BYTES);
                assert!(actor.peak_capture_queue_bytes() <= BUDGET_BYTES);
            }
            assert_eq!(actor.queued_capture_bytes(), BUDGET_BYTES);
            release_sender.send(()).expect("应释放当前处理中的捕获");
            entered_receiver
                .recv_timeout(TEST_TIMEOUT)
                .expect("下一条排队捕获应进入处理");
            assert_eq!(actor.queued_capture_bytes(), OBJECT_BYTES);
        }

        release_sender.send(()).expect("应释放当前处理中的捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("最后一条排队捕获应进入处理");
        assert_eq!(actor.queued_capture_bytes(), 0);
        release_sender.send(()).expect("应释放最后一条捕获");
        assert_eq!(actor.peak_capture_queue_bytes(), BUDGET_BYTES);
        assert!(accepted > ROUNDS);
        assert!(rejected >= ROUNDS);

        actor.request_shutdown().expect("关闭输入应可入队");
        actor.join().expect("actor 应正常关闭");
    }

    /// 验证 actor 阻塞在捕获处理时线程投递仍立即返回
    #[test]
    fn thread_submit_returns_while_actor_is_blocked_in_capture() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let actor =
            CaptureStorageActor::spawn_with_output_capacity(CaptureStorageCore::new(history), 8)
                .expect("actor 应启动");
        actor
            .submit(poll_observed(1, 0, None, "blocked"))
            .expect("捕获输入应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("捕获应进入阻塞提交");

        actor
            .submit(command(
                2,
                CaptureStorageCommand::PauseCapture { paused: true },
            ))
            .expect("阻塞提交期间命令仍应非阻塞入队");
        release_sender.send(()).expect("应释放阻塞提交");

        let first = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到捕获提交");
        assert!(matches!(
            first,
            CaptureStorageOutput::Committed(batch) if batch.revision == 1
        ));
        let second = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到暂停确认");
        assert!(matches!(
            second,
            CaptureStorageOutput::StateChanged {
                request_id: 2,
                paused: true,
                revision: 1,
                ..
            }
        ));
        actor.join().expect("actor 应正常关闭");
    }

    /// 验证输出队列已满时等待线程不会挂起
    #[test]
    fn join_does_not_hang_when_output_queue_is_full() {
        let actor = CaptureStorageActor::spawn_with_output_capacity(
            CaptureStorageCore::new(FakeHistory::default()),
            1,
        )
        .expect("actor 应启动");
        for request_id in 1..=4 {
            actor
                .submit(command(
                    request_id,
                    CaptureStorageCommand::PauseCapture {
                        paused: request_id % 2 == 0,
                    },
                ))
                .expect("暂停命令应入队");
        }

        let (done_sender, done_receiver) = mpsc::channel();
        let joiner = thread::spawn(move || {
            let result = actor.join();
            let _ = done_sender.send(result);
        });
        let result = done_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("输出队列已满时 join 仍应完成");
        result.expect("actor 应正常关闭");
        joiner.join().expect("关闭线程不应 panic");
    }

    /// 验证启动构建回调在 actor 线程执行并先发布核心就绪状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn spawn_with_builds_core_on_actor_thread_and_emits_ready() {
        let caller_thread = thread::current().id();
        let builder_thread = Arc::new(Mutex::new(None));
        let observed_thread = Arc::clone(&builder_thread);
        let actor = CaptureStorageActor::spawn_with(move || {
            *observed_thread.lock().expect("测试锁不应失败") = Some(thread::current().id());
            let mut core = CaptureStorageCore::new(stored_history(&[(1, "alpha")]));
            let _ = core.step(poll_observed(1, 0, None, "built"));
            let _ = core.step(command(
                99,
                CaptureStorageCommand::PauseCapture { paused: true },
            ));
            core.set_auto_paste_enabled(false);
            Ok(core)
        })
        .expect("actor 应启动");

        let output = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到核心就绪输出");
        assert_eq!(
            output,
            CaptureStorageOutput::Ready {
                revision: 1,
                paused: true,
                auto_paste_enabled: false,
                ignored_source_apps: Vec::new(),
            }
        );
        let actual_thread = builder_thread
            .lock()
            .expect("测试锁不应失败")
            .expect("构建回调应记录线程标识");
        assert_ne!(actual_thread, caller_thread);
        actor.join().expect("actor 应正常关闭");
    }

    /// 验证带输出容量的构建入口在核心构建失败时输出错误并退出
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn spawn_with_builder_reports_startup_failure_and_exits() {
        let error = PortError::new("history_open_failed", "无法打开历史");
        let expected = error.clone();
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_builder(
            move || Err(error.clone()),
            1,
        )
        .expect("actor 应启动");

        let output = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道尚不应关闭")
            .expect("应收到启动失败输出");
        assert_eq!(
            output,
            CaptureStorageOutput::StartupFailed { error: expected }
        );
        let closed = actor.recv_output_timeout(TEST_TIMEOUT);
        assert!(matches!(
            closed,
            Err(error)
                if error.code == CAPTURE_STORAGE_ACTOR_ERROR_OUTPUT_CHANNEL_CLOSED
        ));
        actor.join().expect("失败后线程应正常退出");
    }

    /// 验证 actor 启动 Ready 快照携带规范化升序的已忽略来源应用列表
    #[test]
    fn spawn_with_builder_reports_initial_ignored_source_apps_sorted() {
        let actor = CaptureStorageActor::spawn_with_output_capacity_and_builder(
            || {
                let history = FakeHistory::with_ignored_source_apps([
                    "\"/Applications/Zoom.app\" --flag",
                    "1Password",
                    "1password",
                    "   ",
                ]);
                Ok(CaptureStorageCore::new(history))
            },
            4,
        )
        .expect("actor 应启动");

        let output = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("输出通道不应关闭")
            .expect("应收到核心就绪输出");
        assert_eq!(
            output,
            CaptureStorageOutput::Ready {
                revision: 0,
                paused: false,
                auto_paste_enabled: true,
                ignored_source_apps: vec!["1password".into(), "zoom.app".into()],
            }
        );
        actor.join().expect("actor 应正常关闭");
    }
}
