use super::{
    contains_sensitive_marker, contains_sensitive_representation, normalize_source_app_name,
    restorable_deleted_snapshot, restored_image_thumbnail_key, CaptureOutcome, CaptureResult,
    ClipboardObservation, ClipboardRepresentations, DeletedHistorySnapshot, HistoryPort,
    HistoryService, NoopThumbnail, PortError, ThumbnailCache, ThumbnailPort,
    ThumbnailRecoveryCapacity, ThumbnailScheduleOutcome, UiEvent, DELETE_UNDO_WINDOW,
    MAX_CLIPBOARD_OBJECT_BYTES, MAX_THUMBNAIL_RECOVERY_BATCH_BYTES,
    MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES, THUMBNAIL_RECOVERY_PAGE_SIZE,
};
use clipboard_domain::{
    ClipKind, ClipRecord, ErrorCode, PinnedFilter, SearchPage, SearchQuery, SensitiveState,
    SourceApp,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// 历史核心使用的单调时间源
///
/// 时间源只用于删除撤销窗口等内存状态判断，不参与历史记录自身的时间戳
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub trait HistoryCoreClock: Send {
    /// 返回自任意固定起点以来的单调时长
    ///
    /// @return 单调递增的时长
    fn now(&self) -> Duration;
}

/// 使用系统单调时钟的历史核心时间源
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct SystemHistoryCoreClock {
    /// 进程内创建时间源时的起点
    origin: Instant,
}

impl Default for SystemHistoryCoreClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl HistoryCoreClock for SystemHistoryCoreClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// 一条历史条目的缩略图缓存键变化
///
/// `key` 为 `None` 表示该条目的缓存键已被移除或失效
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailKeyUpdate {
    /// 历史条目标识
    pub id: i64,
    /// 更新后的缓存键，移除时为 `None`
    pub key: Option<String>,
}

/// 一次成功历史提交发布的差值批次
///
/// 只有历史状态已经成功提交后才构造该批次；失败或纯忽略操作不会递增修订号
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedBatch {
    /// 本次提交后的单调历史修订号
    pub revision: u64,
    /// 触发本次提交的调用方请求标识
    pub request_id: Option<u64>,
    /// 本次提交需要投影到界面的稳定事件
    pub events: Vec<UiEvent>,
    /// 本次提交引起的缩略图缓存键变化
    pub thumbnail_keys: Vec<ThumbnailKeyUpdate>,
    /// 本次提交实际移除或失效的历史条目标识
    pub invalidated_ids: Vec<i64>,
    /// 缩略图调度降级错误，调用方负责记录脱敏诊断
    ///
    /// 同一批次 `events` 已携带相同错误码的 `UiEvent::Error` 时，调用方不得再次向界面重复报告
    pub thumbnail_errors: Vec<PortError>,
}

/// 带历史修订号的一页搜索结果
///
/// 调用方可以据此丢弃跨提交版本的迟到分页响应
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistorySearchResult {
    /// 生成该结果时的历史修订号
    pub revision: u64,
    /// 历史存储返回的搜索页
    pub page: SearchPage,
}

/// 一次缩略图恢复推进的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ThumbnailRecoveryAdvance {
    /// 本轮已调度的条目标识与缓存键
    pub resumed: Vec<(i64, String)>,
    /// 本轮登记的缩略图缓存键变化
    pub updates: Vec<ThumbnailKeyUpdate>,
    /// 本轮遇到的缩略图调度降级错误
    pub errors: Vec<PortError>,
}

/// 历史核心命令的统一返回值
///
/// 发生提交时批次位于 `batch`；没有提交时 `events` 可携带稳定错误或不可用事件
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryCoreResult {
    /// 成功提交时返回的提交批次
    pub batch: Option<CommittedBatch>,
    /// 未形成提交时直接返回的界面事件
    pub events: Vec<UiEvent>,
}

impl HistoryCoreResult {
    /// 由一次成功提交构造结果
    ///
    /// @param batch 成功提交批次
    /// @return 携带批次的命令结果
    pub fn from_batch(batch: CommittedBatch) -> Self {
        Self {
            batch: Some(batch),
            events: Vec::new(),
        }
    }

    /// 由未提交事件构造结果
    ///
    /// @param events 未形成历史提交的界面事件
    /// @return 仅携带事件的结果
    pub fn from_events(events: Vec<UiEvent>) -> Self {
        Self {
            batch: None,
            events,
        }
    }

    /// 按发生顺序展开全部界面事件
    ///
    /// 前置事件先于提交批次事件返回，兼容保留维护等先报告撤销过期再报告删除的顺序
    ///
    /// @return 可直接交给同步门面的界面事件列表
    pub fn into_events(self) -> Vec<UiEvent> {
        let mut events = self.events;
        if let Some(batch) = self.batch {
            events.extend(batch.events);
        }
        events
    }
}

/// 历史核心持有的单级删除撤销槽
///
/// @author LumaClip Contributors
/// @since 2026-12-28
struct DeleteUndoSlot {
    /// 最近一次成功删除的完整临时快照
    snapshot: DeletedHistorySnapshot,
    /// 快照失效的单调时钟时间点
    expires_at: Duration,
}

/// 历史核心持有的有界缩略图恢复进度
///
/// 只保存待恢复条目标识与分页游标，不缓存图片字节；实际表示在按需调度时才读取
///
/// @author LumaClip Contributors
/// @since 2026-12-28
struct ThumbnailRecoveryState {
    /// 等待读取表示并调度的条目标识队列
    pending_ids: VecDeque<i64>,
    /// 用于去重的待恢复条目标识集合
    pending_set: HashSet<i64>,
    /// 当前扫描轮次已经见过的条目标识
    seen_ids: HashSet<i64>,
    /// 是否正在扫描历史元数据
    scan_active: bool,
    /// 下一次历史搜索的偏移量
    scan_offset: u32,
    /// 扫描期间历史发生变化时需要在末尾补扫一轮
    scan_dirty: bool,
    /// 最近一次遇到队列预算不足时的剩余容量快照
    deferred_capacity: Option<(usize, usize)>,
}

impl ThumbnailRecoveryState {
    /// 创建初始恢复状态
    ///
    /// @param scan_active 是否从当前历史开始分页扫描
    /// @return 新的恢复状态
    fn new(scan_active: bool) -> Self {
        Self {
            pending_ids: VecDeque::new(),
            pending_set: HashSet::new(),
            seen_ids: HashSet::new(),
            scan_active,
            scan_offset: 0,
            scan_dirty: false,
            deferred_capacity: None,
        }
    }

    /// 将条目标识加入待恢复队列并去重
    ///
    /// @param id 历史条目标识
    /// @return 本次新增到待恢复队列时返回 `true`
    fn enqueue_id(&mut self, id: i64) -> bool {
        if !self.pending_set.insert(id) {
            return false;
        }
        self.pending_ids.push_back(id);
        true
    }

    /// 判断恢复状态是否仍有扫描或调度工作
    ///
    /// @return 存在待恢复标识或仍在分页扫描时返回 `true`
    fn has_work(&self) -> bool {
        !self.pending_ids.is_empty() || self.scan_active
    }
}

/// 自身写回成功后等待消费的观察抑制
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug)]
struct SuppressedWriteback {
    /// 写回成功的全部表示
    representations: ClipboardRepresentations,
    /// 本次写回开始时推进的共享序号
    sequence: u64,
    /// 写回完成后的平台变化版本，用于精确匹配自身写回观察
    revision: Option<u64>,
}

/// 历史与策略状态的单线程权威核心
///
/// 该核心不持有会要求主线程亲和或可能阻塞界面的平台端口，供同步应用服务门面与后续后台
/// actor 共用；只有历史状态成功提交后才递增修订号并发布提交批次
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct HistoryCore {
    /// 历史存储服务
    history: HistoryService,
    /// 来源应用忽略集合
    ignored_source_apps: HashSet<String>,
    /// 是否暂停采集
    capture_paused: bool,
    /// 自身写回抑制状态
    suppressed_writeback: Option<SuppressedWriteback>,
    /// 是否等待用户确认清空全部历史
    clear_all_confirmation_pending: bool,
    /// 单级删除撤销槽
    delete_undo: Option<DeleteUndoSlot>,
    /// 删除撤销槽的有效时间窗口
    delete_undo_window: Duration,
    /// 历史条目标识到缩略图缓存键的映射
    thumbnail_keys: HashMap<i64, String>,
    /// 有界缩略图恢复进度
    thumbnail_recovery: Option<ThumbnailRecoveryState>,
    /// 单次恢复推进最多调度的任务数量
    thumbnail_recovery_batch_entries: usize,
    /// 单次恢复推进最多读取的观察字节数
    thumbnail_recovery_batch_bytes: usize,
    /// 单次恢复扫描读取的历史元数据条目数
    thumbnail_recovery_page_size: u32,
    /// 缩略图生成与失效端口
    thumbnail: Box<dyn ThumbnailPort>,
    /// 最近一次成功提交后的历史修订号
    history_revision: u64,
    /// 删除撤销窗口使用的单调时间源
    clock: Box<dyn HistoryCoreClock>,
}

impl HistoryCore {
    /// 组装历史核心并从历史端口读取已持久化的来源忽略规则
    ///
    /// @param history 历史存储端口
    /// @return 可直接接收历史命令的核心
    pub fn new<H>(history: H) -> Self
    where
        H: HistoryPort + 'static,
    {
        let mut history = history;
        let ignored_source_apps = history
            .ignored_source_apps()
            .unwrap_or_default()
            .into_iter()
            .map(|name| normalize_source_app_name(&name))
            .filter(|name| !name.is_empty())
            .collect();
        Self {
            history: HistoryService::new(history),
            ignored_source_apps,
            capture_paused: false,
            suppressed_writeback: None,
            clear_all_confirmation_pending: false,
            delete_undo: None,
            delete_undo_window: DELETE_UNDO_WINDOW,
            thumbnail_keys: HashMap::new(),
            thumbnail_recovery: None,
            thumbnail_recovery_batch_entries: MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES,
            thumbnail_recovery_batch_bytes: MAX_THUMBNAIL_RECOVERY_BATCH_BYTES,
            thumbnail_recovery_page_size: THUMBNAIL_RECOVERY_PAGE_SIZE,
            thumbnail: Box::new(NoopThumbnail),
            history_revision: 0,
            clock: Box::new(SystemHistoryCoreClock::default()),
        }
    }

    /// 注入删除撤销窗口使用的单调时间源
    ///
    /// @param clock 单调时间源
    /// @return 使用指定时间源的核心
    pub fn with_clock<C>(mut self, clock: C) -> Self
    where
        C: HistoryCoreClock + 'static,
    {
        self.clock = Box::new(clock);
        self
    }

    /// 配置删除撤销在内存中保留的时间窗口
    ///
    /// @param window 删除后可撤销的时间窗口
    /// @return 使用指定撤销窗口的核心
    pub fn with_delete_undo_window(mut self, window: Duration) -> Self {
        self.delete_undo_window = window;
        self
    }

    /// 注入缩略图端口
    ///
    /// @param thumbnail 缩略图端口
    /// @return 使用指定缩略图端口的核心
    pub fn with_thumbnail<T>(mut self, thumbnail: T) -> Self
    where
        T: ThumbnailPort + 'static,
    {
        self.thumbnail = Box::new(thumbnail);
        self
    }

    /// 配置单次缩略图恢复推进的条目数和字节预算
    ///
    /// @param max_entries 单次推进最多调度的任务数量
    /// @param max_bytes 单次推进最多读取的观察字节数
    /// @return 使用指定恢复推进预算的核心
    pub fn with_thumbnail_recovery_budget(mut self, max_entries: usize, max_bytes: usize) -> Self {
        let max_entries = max_entries.max(1);
        self.thumbnail_recovery_batch_entries = max_entries;
        self.thumbnail_recovery_batch_bytes = max_bytes.max(1);
        self.thumbnail_recovery_page_size =
            max_entries.min(THUMBNAIL_RECOVERY_PAGE_SIZE as usize) as u32;
        self
    }

    /// 返回最近一次成功提交后的历史修订号
    ///
    /// @return 当前历史修订号
    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    /// 返回供同步门面与现有测试使用的历史服务
    ///
    /// @return 历史服务的可变引用
    pub fn history_service(&mut self) -> &mut HistoryService {
        &mut self.history
    }

    /// 返回当前已忽略来源应用的确定性升序规范化列表
    ///
    /// @return 按字典序升序排列的规范化来源应用标识
    pub fn ignored_source_apps(&self) -> Vec<String> {
        let mut apps = self.ignored_source_apps.iter().cloned().collect::<Vec<_>>();
        apps.sort();
        apps
    }

    /// 读取当前是否处于暂停采集状态
    ///
    /// @return `true` 表示暂停采集
    pub fn capture_paused(&self) -> bool {
        self.capture_paused
    }

    /// 设置采集暂停状态并清除尚未消费的写回抑制
    ///
    /// @param paused 是否暂停采集
    /// @return 采集状态变化事件
    pub fn set_capture_paused(&mut self, paused: bool) -> Vec<UiEvent> {
        self.capture_paused = paused;
        // 暂停或恢复都会使尚未消费的自身写回抑制失效，避免跨边界吞掉真实复制
        self.suppressed_writeback = None;
        vec![UiEvent::CaptureStateChanged { paused }]
    }

    /// 清除尚未消费的自身写回抑制
    pub fn clear_suppressed_writeback(&mut self) {
        self.suppressed_writeback = None;
    }

    /// 登记一次成功写回后的自身观察抑制
    ///
    /// @param representations 写回成功的有效表示集合
    /// @param sequence 写回开始时推进的共享序号
    /// @param revision 写回完成后的平台变化版本
    pub fn set_suppressed_writeback(
        &mut self,
        representations: ClipboardRepresentations,
        sequence: u64,
        revision: Option<u64>,
    ) {
        self.suppressed_writeback = Some(SuppressedWriteback {
            representations,
            sequence,
            revision,
        });
    }

    /// 仅当事件不早于当前写回抑制时清除抑制
    ///
    /// @param event_sequence 事件入队时读取的共享序号
    /// @param event_revision 事件携带的平台精确变化版本
    pub fn clear_suppression_for_event(
        &mut self,
        event_sequence: u64,
        event_revision: Option<u64>,
    ) {
        if self.event_affects_suppression(event_sequence, event_revision) {
            self.suppressed_writeback = None;
        }
    }

    /// 判断事件是否属于当前自身写回之后产生的变化
    ///
    /// @param event_sequence 事件入队时读取的共享序号
    /// @param event_revision 事件携带的平台精确变化版本
    /// @return 事件可清除或消耗当前抑制时返回 `true`
    fn event_affects_suppression(&self, event_sequence: u64, event_revision: Option<u64>) -> bool {
        let Some(suppressed) = self.suppressed_writeback.as_ref() else {
            return false;
        };
        match (suppressed.revision, event_revision) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => event_sequence >= suppressed.sequence,
        }
    }

    /// 在观察与当前写回抑制匹配时消费该抑制
    ///
    /// @param sequence 事件入队时读取的共享序号
    /// @param revision 事件携带的平台精确变化版本
    /// @param observation 待提交的观察结果
    /// @return 观察命中并消费抑制时返回 `true`
    fn take_matching_suppression(
        &mut self,
        sequence: u64,
        revision: Option<u64>,
        observation: &ClipboardObservation,
    ) -> bool {
        if !self.event_affects_suppression(sequence, revision) {
            return false;
        }
        let matches = self.suppressed_writeback.as_ref().is_some_and(|expected| {
            expected.representations == observation.representations
                || expected.representations.plain_text() == Some(observation.plain_text())
        });
        if matches {
            self.suppressed_writeback = None;
        }
        matches
    }

    /// 判断来源应用是否命中持久忽略规则
    ///
    /// @param source_app 来源应用元数据
    /// @return `true` 表示不应采集该来源应用内容
    pub fn is_source_ignored(&self, source_app: Option<&SourceApp>) -> bool {
        source_app
            .map(|source| {
                self.ignored_source_apps
                    .contains(&normalize_source_app_name(&source.process_name))
            })
            .unwrap_or(false)
    }

    /// 判断观察结果是否包含需要排除的敏感内容
    ///
    /// @param observation 剪切板观察结果
    /// @param contains_sensitive_content 预计算正文扫描是否命中敏感内容
    /// @return `true` 表示不应创建任何持久化或派生数据
    pub fn is_sensitive(
        &self,
        observation: &ClipboardObservation,
        contains_sensitive_content: bool,
    ) -> bool {
        observation.sensitive != SensitiveState::Normal
            || contains_sensitive_content
            || contains_sensitive_marker(observation.plain_text())
            || contains_sensitive_representation(&observation.representations)
    }

    /// 返回是否等待用户确认清空全部历史
    ///
    /// @return `true` 表示当前存在待确认的清空请求
    pub fn clear_all_confirmation_pending(&self) -> bool {
        self.clear_all_confirmation_pending
    }

    /// 进入等待确认清空全部历史的状态
    ///
    /// @return 清空确认提示事件
    pub fn request_clear_all(&mut self) -> Vec<UiEvent> {
        self.clear_all_confirmation_pending = true;
        vec![UiEvent::ClearAllConfirmationRequired]
    }

    /// 取消等待确认清空全部历史的状态
    ///
    /// @return 清空确认取消事件
    pub fn cancel_clear_all(&mut self) -> Vec<UiEvent> {
        self.clear_all_confirmation_pending = false;
        vec![UiEvent::ClearAllConfirmationCancelled]
    }

    /// 丢弃当前内存中的删除撤销槽
    ///
    /// @return 丢弃前存在可撤销删除时返回 `true`
    pub fn discard_delete_undo(&mut self) -> bool {
        self.delete_undo.take().is_some()
    }

    /// 检查并清除已经超过时间窗口的删除撤销槽
    ///
    /// @return 本次清除了过期槽时返回 `true`
    pub fn expire_delete_undo_if_needed(&mut self) -> bool {
        let expired = self
            .delete_undo
            .as_ref()
            .is_some_and(|slot| self.clock.now() >= slot.expires_at);
        if expired {
            self.delete_undo = None;
        }
        expired
    }

    /// 读取历史条目当前登记的缩略图缓存键
    ///
    /// @param id 历史条目标识
    /// @return 条目存在普通图片表示时返回缓存键
    pub fn thumbnail_key(&self, id: i64) -> Option<&str> {
        self.thumbnail_keys.get(&id).map(String::as_str)
    }

    /// 读取一条历史记录
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回记录
    /// @throws PortError 历史存储不可用时返回
    pub fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
        self.history.get(id)
    }

    /// 读取一条历史记录的全部内容表示
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回内容表示集合
    /// @throws PortError 历史存储不可用时返回
    pub fn representations(
        &mut self,
        id: i64,
    ) -> Result<Option<ClipboardRepresentations>, PortError> {
        self.history.representations(id)
    }

    /// 执行一页历史搜索并附带当前修订号
    ///
    /// @param query 搜索条件与分页参数
    /// @return 带修订号的搜索结果
    /// @throws PortError 历史存储不可用时返回
    pub fn search(&mut self, query: &SearchQuery) -> Result<HistorySearchResult, PortError> {
        let page = self.history.search(query)?;
        Ok(HistorySearchResult {
            revision: self.history_revision,
            page,
        })
    }

    /// 处理一次已经通过前置检查的预检采集观察
    ///
    /// @param observation 已完成来源规范化与敏感检查的观察结果
    /// @param representation_digest 观察内容表示集合的固定大小摘要
    /// @param sequence 事件入队时读取的共享写回序号
    /// @param revision 平台消费变化时的精确变化版本
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或纯忽略结果
    /// @throws PortError 历史存储提交失败时返回
    pub fn capture_prevalidated(
        &mut self,
        observation: &ClipboardObservation,
        representation_digest: u128,
        sequence: u64,
        revision: Option<u64>,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let affects_suppression = self.event_affects_suppression(sequence, revision);
        if self.take_matching_suppression(sequence, revision, observation) {
            return Ok(HistoryCoreResult::default());
        }
        // 不匹配且不早于当前写回的观察仅在历史提交成功后结束抑制，提交失败时保持抑制状态不变
        let outcome = self
            .history
            .capture_with_representations_prevalidated_outcome(
                observation,
                representation_digest,
            )?;
        if affects_suppression {
            self.suppressed_writeback = None;
        }
        let CaptureOutcome {
            result,
            evicted_ids,
        } = outcome;
        let result_was_ignored = matches!(result, CaptureResult::Ignored);
        let mut seen_evicted = HashSet::new();
        let evicted_ids = evicted_ids
            .into_iter()
            .filter(|id| seen_evicted.insert(*id))
            .collect::<Vec<_>>();
        // 主体条目若已被同一保留策略淘汰，不再产生与之冲突的新增或更新事件
        let subject_evicted = match &result {
            CaptureResult::Added(record) | CaptureResult::Updated(record) => {
                evicted_ids.contains(&record.id)
            }
            CaptureResult::Ignored => false,
        };
        let mut events = Vec::new();
        let mut thumbnail_keys = Vec::new();
        let mut schedule_thumbnail = false;
        if !subject_evicted {
            match result {
                CaptureResult::Added(record) => {
                    if let Some(key) = ThumbnailCache::key(observation) {
                        thumbnail_keys.push(self.assign_thumbnail_key(record.id, key));
                    }
                    self.mark_thumbnail_recovery_scan_dirty();
                    events.push(UiEvent::ClipboardAdded(record));
                    schedule_thumbnail = true;
                }
                CaptureResult::Updated(record) => {
                    if let Some(key) = ThumbnailCache::key(observation) {
                        thumbnail_keys.push(self.assign_thumbnail_key(record.id, key));
                    } else if let Some(update) = self.invalidate_thumbnail_id(record.id, None) {
                        thumbnail_keys.push(update);
                    }
                    self.mark_thumbnail_recovery_scan_dirty();
                    events.push(UiEvent::ClipboardUpdated(record));
                    schedule_thumbnail = true;
                }
                CaptureResult::Ignored => {}
            }
        }
        let mut undo_discarded = false;
        if !evicted_ids.is_empty() {
            thumbnail_keys.extend(self.invalidate_thumbnail_ids(evicted_ids.iter().copied()));
            self.remove_thumbnail_recovery_ids(evicted_ids.iter().copied());
            events.extend(
                evicted_ids
                    .iter()
                    .copied()
                    .map(|id| UiEvent::ClipboardDeleted { id }),
            );
            undo_discarded = self.discard_delete_undo();
            if undo_discarded {
                events.push(UiEvent::DeleteUndoUnavailable);
            }
        }
        let mut thumbnail_errors = Vec::new();
        if schedule_thumbnail {
            if let Err(error) = self.thumbnail.schedule(observation) {
                events.push(UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                });
                thumbnail_errors.push(error);
            }
        }
        let changed = !result_was_ignored || !evicted_ids.is_empty() || undo_discarded;
        if !changed {
            return Ok(HistoryCoreResult::default());
        }
        let batch = self.committed(
            request_id,
            events,
            thumbnail_keys,
            evicted_ids,
            thumbnail_errors,
        );
        Ok(HistoryCoreResult::from_batch(batch))
    }

    /// 将历史条目标记为最近使用并发布提交批次
    ///
    /// @param id 条目标识
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次
    /// @throws PortError 历史存储不可用时返回
    pub fn mark_used(
        &mut self,
        id: i64,
        request_id: Option<u64>,
    ) -> Result<CommittedBatch, PortError> {
        self.history.mark_used(id)?;
        Ok(self.committed(request_id, Vec::new(), Vec::new(), Vec::new(), Vec::new()))
    }

    /// 切换条目的固定状态
    ///
    /// @param id 条目标识
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次
    /// @throws PortError 条目不存在或历史存储不可用时返回
    pub fn toggle_pinned(
        &mut self,
        id: i64,
        request_id: Option<u64>,
    ) -> Result<CommittedBatch, PortError> {
        let record = self.history.toggle_pinned(id)?;
        Ok(self.committed(
            request_id,
            vec![UiEvent::ClipboardUpdated(record)],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ))
    }

    /// 删除一条历史记录并更新缩略图与撤销槽
    ///
    /// @param id 条目标识
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或未找到条目的错误事件
    /// @throws PortError 历史存储不可用时返回
    pub fn delete(
        &mut self,
        id: i64,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let fallback_key = if self.thumbnail_keys.contains_key(&id) {
            None
        } else {
            self.lookup_thumbnail_key(id)
        };
        match self.history.delete(id) {
            Ok(snapshot) if !snapshot.is_empty() => {
                self.remove_thumbnail_recovery_ids(std::iter::once(id));
                let thumbnail_keys = self
                    .invalidate_thumbnail_id(id, fallback_key)
                    .into_iter()
                    .collect::<Vec<_>>();
                let mut events = vec![UiEvent::ClipboardDeleted { id }];
                events.push(self.replace_delete_undo(snapshot));
                let batch =
                    self.committed(request_id, events, thumbnail_keys, vec![id], Vec::new());
                Ok(HistoryCoreResult::from_batch(batch))
            }
            Ok(_) => Ok(HistoryCoreResult::from_events(vec![UiEvent::Error {
                code: ErrorCode::ClipNotFound,
            }])),
            Err(error) => Err(error),
        }
    }

    /// 批量删除历史记录并更新缩略图与撤销槽
    ///
    /// @param ids 待删除的条目标识
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或无变化结果
    /// @throws PortError 历史存储不可用时返回
    pub fn delete_many(
        &mut self,
        ids: &[i64],
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let mut fallback_keys = HashMap::new();
        for id in ids {
            if !self.thumbnail_keys.contains_key(id) {
                if let Some(key) = self.lookup_thumbnail_key(*id) {
                    fallback_keys.insert(*id, key);
                }
            }
        }
        match self.history.delete_many(ids) {
            Ok(snapshot) => {
                if snapshot.is_empty() {
                    return Ok(HistoryCoreResult::default());
                }
                let mut events = Vec::with_capacity(snapshot.len() + 1);
                let mut removed_keys = HashSet::new();
                let mut thumbnail_keys = Vec::new();
                for entry in &snapshot.entries {
                    let id = &entry.record.id;
                    if let Some(key) = self
                        .thumbnail_keys
                        .remove(id)
                        .or_else(|| fallback_keys.remove(id))
                    {
                        removed_keys.insert(key);
                        thumbnail_keys.push(ThumbnailKeyUpdate { id: *id, key: None });
                    }
                    events.push(UiEvent::ClipboardDeleted { id: *id });
                }
                let removed_ids = snapshot
                    .entries
                    .iter()
                    .map(|entry| entry.record.id)
                    .collect::<Vec<_>>();
                self.remove_thumbnail_recovery_ids(removed_ids.iter().copied());
                let retained_keys = self
                    .thumbnail_keys
                    .values()
                    .cloned()
                    .collect::<HashSet<_>>();
                for key in removed_keys {
                    if !retained_keys.contains(&key) {
                        self.thumbnail.invalidate(&key);
                    }
                }
                events.push(self.replace_delete_undo(snapshot));
                let batch =
                    self.committed(request_id, events, thumbnail_keys, removed_ids, Vec::new());
                Ok(HistoryCoreResult::from_batch(batch))
            }
            Err(error) => Err(error),
        }
    }

    /// 清除普通历史并保留固定条目
    ///
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或无变化结果
    /// @throws PortError 历史存储不可用时返回
    pub fn clear_history(
        &mut self,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let ids = self.history.clear_history()?;
        let thumbnail_keys = self.invalidate_thumbnail_ids(ids.iter().copied());
        self.remove_thumbnail_recovery_ids(ids.iter().copied());
        let mut events = ids
            .iter()
            .copied()
            .map(|id| UiEvent::ClipboardDeleted { id })
            .collect::<Vec<_>>();
        let undo_discarded = self.discard_delete_undo();
        if undo_discarded {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        if ids.is_empty() && !undo_discarded {
            return Ok(HistoryCoreResult::default());
        }
        let batch = self.committed(request_id, events, thumbnail_keys, ids, Vec::new());
        Ok(HistoryCoreResult::from_batch(batch))
    }

    /// 清除全部历史并丢弃全部缩略图状态
    ///
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次
    /// @throws PortError 历史存储不可用时返回
    pub fn clear_all(&mut self, request_id: Option<u64>) -> Result<CommittedBatch, PortError> {
        let ids = self.history.clear_all()?;
        let thumbnail_keys = self
            .thumbnail_keys
            .keys()
            .copied()
            .map(|id| ThumbnailKeyUpdate { id, key: None })
            .collect::<Vec<_>>();
        self.thumbnail_keys.clear();
        self.thumbnail_recovery = None;
        self.thumbnail.invalidate_all();
        let mut events = ids
            .iter()
            .copied()
            .map(|id| UiEvent::ClipboardDeleted { id })
            .collect::<Vec<_>>();
        if self.discard_delete_undo() {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        Ok(self.committed(request_id, events, thumbnail_keys, ids, Vec::new()))
    }

    /// 仅在用户已确认时清除全部历史
    ///
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或确认缺失事件
    /// @throws PortError 历史存储不可用时返回
    pub fn confirm_clear_all(
        &mut self,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        if !self.clear_all_confirmation_pending {
            return Ok(HistoryCoreResult::from_events(vec![UiEvent::Error {
                code: ErrorCode::ClearAllConfirmationRequired,
            }]));
        }
        self.clear_all_confirmation_pending = false;
        self.clear_all(request_id)
            .map(HistoryCoreResult::from_batch)
    }

    /// 恢复最近一次删除内存快照中的普通条目
    ///
    /// @param request_id 调用方请求标识
    /// @return 恢复提交批次或不可用事件
    /// @throws PortError 历史存储恢复失败时返回
    pub fn undo_delete(&mut self, request_id: Option<u64>) -> Result<HistoryCoreResult, PortError> {
        let Some(slot) = self.delete_undo.take() else {
            return Ok(HistoryCoreResult::from_events(vec![
                UiEvent::DeleteUndoUnavailable,
            ]));
        };
        if self.clock.now() >= slot.expires_at {
            return Ok(HistoryCoreResult::from_events(vec![
                UiEvent::DeleteUndoUnavailable,
            ]));
        }
        match self.history.restore_deleted(&slot.snapshot) {
            Ok(restored_ids) if !restored_ids.is_empty() => {
                let restored = restored_ids.into_iter().collect::<HashSet<_>>();
                let mut events = Vec::with_capacity(restored.len() + 1);
                let mut thumbnail_keys = Vec::new();
                for entry in &slot.snapshot.entries {
                    if !restored.contains(&entry.record.id) {
                        continue;
                    }
                    events.push(UiEvent::ClipboardRestored(entry.record.clone()));
                    let Some(key) = restored_image_thumbnail_key(entry) else {
                        continue;
                    };
                    thumbnail_keys.push(self.assign_thumbnail_key(entry.record.id, key));
                    let recovery = self
                        .thumbnail_recovery
                        .get_or_insert_with(|| ThumbnailRecoveryState::new(false));
                    if recovery.scan_active {
                        recovery.scan_dirty = true;
                    }
                    recovery.enqueue_id(entry.record.id);
                }
                let count = events.len();
                events.push(UiEvent::DeleteUndoCompleted { count });
                let advance = self.advance_thumbnail_recovery();
                thumbnail_keys.extend(advance.updates);
                let thumbnail_keys = deduplicate_thumbnail_updates(thumbnail_keys);
                let batch = self.committed(
                    request_id,
                    events,
                    thumbnail_keys,
                    Vec::new(),
                    advance.errors,
                );
                Ok(HistoryCoreResult::from_batch(batch))
            }
            Ok(_) => Ok(HistoryCoreResult::from_events(vec![
                UiEvent::DeleteUndoUnavailable,
            ])),
            Err(error) => {
                self.delete_undo = Some(slot);
                Err(error)
            }
        }
    }

    /// 执行一次自动保留清理
    ///
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或无变化结果
    /// @throws PortError 历史存储清理失败时返回
    pub fn run_retention_cleanup(
        &mut self,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let ids = self.history.retention_cleanup()?;
        let thumbnail_keys = self.invalidate_thumbnail_ids(ids.iter().copied());
        self.remove_thumbnail_recovery_ids(ids.iter().copied());
        let deleted_any = !ids.is_empty();
        let mut events = ids
            .iter()
            .copied()
            .map(|id| UiEvent::ClipboardDeleted { id })
            .collect::<Vec<_>>();
        if deleted_any && self.discard_delete_undo() {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        if !deleted_any {
            return Ok(HistoryCoreResult::default());
        }
        let batch = self.committed(request_id, events, thumbnail_keys, ids, Vec::new());
        Ok(HistoryCoreResult::from_batch(batch))
    }

    /// 设置来源应用的持久忽略规则
    ///
    /// @param process_name 来源应用进程标识
    /// @param ignored `true` 表示忽略，`false` 表示恢复采集
    /// @param request_id 调用方请求标识
    /// @return 成功提交批次或输入无效事件
    /// @throws PortError 忽略规则无法持久化时返回
    pub fn set_source_app_ignored(
        &mut self,
        process_name: &str,
        ignored: bool,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let process_name = normalize_source_app_name(process_name);
        if process_name.is_empty() {
            return Ok(HistoryCoreResult::from_events(vec![UiEvent::Error {
                code: ErrorCode::SourceAppInvalid,
            }]));
        }
        self.history
            .set_source_app_ignored(&process_name, ignored)?;
        if ignored {
            self.ignored_source_apps.insert(process_name.clone());
        } else {
            self.ignored_source_apps.remove(&process_name);
        }
        let apps = self.ignored_source_apps();
        let batch = self.committed(
            request_id,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name,
                    ignored,
                },
                UiEvent::IgnoredSourceAppsChanged { apps },
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        Ok(HistoryCoreResult::from_batch(batch))
    }

    /// 启动并推进一轮有界缩略图恢复
    ///
    /// @return 本轮恢复推进结果
    pub fn resume_thumbnail_generation(&mut self) -> ThumbnailRecoveryAdvance {
        let recovery = self
            .thumbnail_recovery
            .get_or_insert_with(|| ThumbnailRecoveryState::new(true));
        if !recovery.scan_active {
            recovery.scan_active = true;
            recovery.scan_offset = 0;
            recovery.scan_dirty = false;
        }
        self.advance_thumbnail_recovery()
    }

    /// 推进一轮有界缩略图恢复
    ///
    /// @return 本轮恢复推进结果
    pub fn advance_thumbnail_recovery(&mut self) -> ThumbnailRecoveryAdvance {
        if self.thumbnail_recovery.is_none() {
            return ThumbnailRecoveryAdvance::default();
        }
        match self.thumbnail.recovery_capacity() {
            ThumbnailRecoveryCapacity::Closed => {
                self.thumbnail_recovery = None;
                return ThumbnailRecoveryAdvance::default();
            }
            ThumbnailRecoveryCapacity::Open {
                remaining_entries,
                remaining_bytes,
            } => {
                if let Some(state) = self.thumbnail_recovery.as_mut() {
                    if state.deferred_capacity == Some((remaining_entries, remaining_bytes)) {
                        return ThumbnailRecoveryAdvance::default();
                    }
                    state.deferred_capacity = None;
                }
            }
        }
        let should_scan = self
            .thumbnail_recovery
            .as_ref()
            .is_some_and(|state| state.pending_ids.is_empty() && state.scan_active);
        if should_scan {
            self.scan_thumbnail_recovery_page();
        }
        let advance = self.schedule_thumbnail_recovery_batch();
        let finished = self
            .thumbnail_recovery
            .as_ref()
            .is_some_and(|state| !state.has_work());
        if finished {
            self.thumbnail_recovery = None;
        }
        advance
    }

    /// 判断是否仍有待推进的缩略图恢复工作
    ///
    /// @return 存在待恢复标识或仍在分页扫描时返回 `true`
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        self.thumbnail_recovery
            .as_ref()
            .is_some_and(ThumbnailRecoveryState::has_work)
    }

    /// 返回已经发现但尚未调度的恢复条目标识数量
    ///
    /// @return 待恢复标识队列长度
    pub fn pending_thumbnail_recovery_len(&self) -> usize {
        self.thumbnail_recovery
            .as_ref()
            .map(|state| state.pending_ids.len())
            .unwrap_or(0)
    }

    /// 读取并登记一页历史元数据中的普通图片标识
    ///
    /// 敏感记录在读取表示前即跳过，避免把图片字节复制进恢复队列
    fn scan_thumbnail_recovery_page(&mut self) {
        let (scan_offset, limit) = {
            let Some(state) = self.thumbnail_recovery.as_ref() else {
                return;
            };
            if !state.scan_active {
                return;
            }
            (state.scan_offset, self.thumbnail_recovery_page_size)
        };
        let query = SearchQuery {
            text: String::new(),
            offset: scan_offset,
            limit,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };
        let Ok(page) = self.history.search(&query) else {
            return;
        };
        let next_offset = page.next_offset;
        let known_keys = &self.thumbnail_keys;
        let Some(state) = self.thumbnail_recovery.as_mut() else {
            return;
        };
        for record in page.items {
            if record.kind != ClipKind::Image
                || record.sensitive != SensitiveState::Normal
                || contains_sensitive_marker(&record.preview)
                || record
                    .plain_text
                    .as_deref()
                    .is_some_and(contains_sensitive_marker)
            {
                continue;
            }
            if state.seen_ids.contains(&record.id)
                || state.pending_set.contains(&record.id)
                || known_keys.contains_key(&record.id)
            {
                continue;
            }
            state.seen_ids.insert(record.id);
            state.enqueue_id(record.id);
        }
        if let Some(next_offset) = next_offset {
            state.scan_offset = next_offset;
        } else if state.scan_dirty {
            state.scan_offset = 0;
            state.scan_dirty = false;
        } else {
            state.scan_active = false;
            state.seen_ids.clear();
        }
    }

    /// 在单轮预算内调度待恢复标识对应的普通图片观察
    ///
    /// @return 本轮恢复推进结果
    fn schedule_thumbnail_recovery_batch(&mut self) -> ThumbnailRecoveryAdvance {
        let mut advance = ThumbnailRecoveryAdvance::default();
        let mut scheduled_entries = 0usize;
        let mut scheduled_bytes = 0usize;
        while scheduled_entries < self.thumbnail_recovery_batch_entries
            && scheduled_bytes < self.thumbnail_recovery_batch_bytes
        {
            let Some(id) = self
                .thumbnail_recovery
                .as_ref()
                .and_then(|state| state.pending_ids.front().copied())
            else {
                break;
            };
            let record = match self.history.get(id) {
                Ok(Some(record))
                    if record.kind == ClipKind::Image
                        && record.sensitive == SensitiveState::Normal
                        && !contains_sensitive_marker(&record.preview)
                        && !record
                            .plain_text
                            .as_deref()
                            .is_some_and(contains_sensitive_marker) =>
                {
                    record
                }
                _ => {
                    self.pop_thumbnail_recovery_id(id);
                    continue;
                }
            };
            let Ok(Some(representations)) = self.history.representations(id) else {
                self.pop_thumbnail_recovery_id(id);
                continue;
            };
            let observation = ClipboardObservation::with_representations_and_sensitive_state(
                representations,
                record.source_app,
                record.created_at_ms,
                record.sensitive,
            );
            let observation_bytes = observation.size_bytes();
            if observation_bytes > MAX_CLIPBOARD_OBJECT_BYTES
                || self.thumbnail.recovery_capacity_limits().is_some_and(
                    |(total_entries, total_bytes)| {
                        total_entries == 0 || observation_bytes > total_bytes
                    },
                )
            {
                self.pop_thumbnail_recovery_id(id);
                continue;
            }
            if self.is_sensitive(&observation, false) {
                self.pop_thumbnail_recovery_id(id);
                continue;
            }
            let Some(key) = ThumbnailCache::key(&observation) else {
                self.pop_thumbnail_recovery_id(id);
                continue;
            };
            if scheduled_entries > 0
                && scheduled_bytes.saturating_add(observation_bytes)
                    > self.thumbnail_recovery_batch_bytes
            {
                break;
            }
            let capacity = self.thumbnail.recovery_capacity();
            match capacity {
                ThumbnailRecoveryCapacity::Closed => {
                    self.thumbnail_recovery = None;
                    break;
                }
                ThumbnailRecoveryCapacity::Open {
                    remaining_entries,
                    remaining_bytes,
                } if remaining_entries == 0
                    || remaining_bytes == 0
                    || observation_bytes > remaining_bytes =>
                {
                    if let Some(state) = self.thumbnail_recovery.as_mut() {
                        state.deferred_capacity = Some((remaining_entries, remaining_bytes));
                    }
                    break;
                }
                ThumbnailRecoveryCapacity::Open { .. } => {}
            }
            match self.thumbnail.try_schedule_recovery(&observation) {
                Ok(ThumbnailScheduleOutcome::Scheduled | ThumbnailScheduleOutcome::Skipped) => {
                    self.pop_thumbnail_recovery_id(id);
                    scheduled_entries += 1;
                    scheduled_bytes = scheduled_bytes.saturating_add(observation_bytes);
                    advance
                        .updates
                        .push(self.assign_thumbnail_key(id, key.clone()));
                    advance.resumed.push((id, key));
                }
                Ok(ThumbnailScheduleOutcome::Deferred) => {
                    if let ThumbnailRecoveryCapacity::Open {
                        remaining_entries,
                        remaining_bytes,
                    } = self.thumbnail.recovery_capacity()
                    {
                        if remaining_entries == 0
                            || remaining_bytes == 0
                            || observation_bytes > remaining_bytes
                        {
                            if let Some(state) = self.thumbnail_recovery.as_mut() {
                                state.deferred_capacity =
                                    Some((remaining_entries, remaining_bytes));
                            }
                        }
                    }
                    break;
                }
                Err(error) => {
                    if matches!(
                        self.thumbnail.recovery_capacity(),
                        ThumbnailRecoveryCapacity::Closed
                    ) {
                        self.thumbnail_recovery = None;
                        break;
                    }
                    self.pop_thumbnail_recovery_id(id);
                    advance.errors.push(error);
                    break;
                }
            }
        }
        advance
    }

    /// 从待恢复队列移除指定条目标识
    ///
    /// @param id 历史条目标识
    fn pop_thumbnail_recovery_id(&mut self, id: i64) {
        if let Some(state) = self.thumbnail_recovery.as_mut() {
            if state.pending_ids.front() == Some(&id) {
                state.pending_ids.pop_front();
            } else {
                state.pending_ids.retain(|pending| *pending != id);
            }
            state.pending_set.remove(&id);
            state.deferred_capacity = None;
        }
    }

    /// 从待恢复集合移除已经删除、清理或重置的条目标识
    ///
    /// @param ids 已经离开历史的条目标识
    fn remove_thumbnail_recovery_ids(&mut self, ids: impl IntoIterator<Item = i64>) {
        let ids = ids.into_iter().collect::<Vec<_>>();
        if ids.is_empty() {
            return;
        }
        let mut finished = false;
        if let Some(state) = self.thumbnail_recovery.as_mut() {
            let mut removed_pending = false;
            for id in ids {
                removed_pending |= state.pending_set.remove(&id);
                state.seen_ids.remove(&id);
            }
            let pending_set = &state.pending_set;
            state.pending_ids.retain(|id| pending_set.contains(id));
            if removed_pending {
                state.deferred_capacity = None;
            }
            if state.scan_active {
                state.scan_dirty = true;
            }
            finished = !state.has_work();
        }
        if finished {
            self.thumbnail_recovery = None;
        }
    }

    /// 在历史条目插入或移动后标记恢复扫描需要补扫
    fn mark_thumbnail_recovery_scan_dirty(&mut self) {
        if let Some(state) = self.thumbnail_recovery.as_mut() {
            if state.scan_active {
                state.scan_dirty = true;
            }
        }
    }

    /// 读取尚未登记到缩略图映射中的历史条目缓存键
    ///
    /// @param id 条目标识
    /// @return 条目包含图片表示时返回缩略图缓存键
    fn lookup_thumbnail_key(&mut self, id: i64) -> Option<String> {
        let record = self.history.get(id).ok()??;
        if record.sensitive != SensitiveState::Normal
            || contains_sensitive_marker(&record.preview)
            || record
                .plain_text
                .as_deref()
                .is_some_and(contains_sensitive_marker)
        {
            return None;
        }
        let representations = self.history.representations(id).ok()??;
        if contains_sensitive_representation(&representations) {
            return None;
        }
        ThumbnailCache::key_for_representations(&representations)
    }

    /// 将条目标识绑定到当前缩略图键，并回收不再被引用的旧键
    ///
    /// @param id 历史条目标识
    /// @param key 当前普通图片缓存键
    /// @return 本次缩略图键变化
    fn assign_thumbnail_key(&mut self, id: i64, key: String) -> ThumbnailKeyUpdate {
        if let Some(previous) = self.thumbnail_keys.insert(id, key.clone()) {
            if previous != key
                && !self
                    .thumbnail_keys
                    .values()
                    .any(|retained| retained == &previous)
            {
                self.thumbnail.invalidate(&previous);
            }
        }
        ThumbnailKeyUpdate { id, key: Some(key) }
    }

    /// 失效单条历史记录对应的缩略图缓存
    ///
    /// @param id 已删除条目标识
    /// @param fallback_key 映射缺失时从历史表示推导出的缓存键
    /// @return 实际移除或失效缓存键时返回键变化
    fn invalidate_thumbnail_id(
        &mut self,
        id: i64,
        fallback_key: Option<String>,
    ) -> Option<ThumbnailKeyUpdate> {
        let mapped = self.thumbnail_keys.remove(&id);
        let key = mapped.clone().or(fallback_key)?;
        if !self
            .thumbnail_keys
            .values()
            .any(|retained| retained == &key)
        {
            self.thumbnail.invalidate(&key);
        }
        Some(ThumbnailKeyUpdate { id, key: None })
    }

    /// 批量失效已删除历史记录对应的缩略图缓存
    ///
    /// @param ids 已删除条目标识列表
    /// @return 实际移除的缩略图键变化
    fn invalidate_thumbnail_ids(
        &mut self,
        ids: impl IntoIterator<Item = i64>,
    ) -> Vec<ThumbnailKeyUpdate> {
        let removed = ids
            .into_iter()
            .filter_map(|id| {
                self.thumbnail_keys
                    .remove(&id)
                    .map(|key| ThumbnailKeyUpdate { id, key: Some(key) })
            })
            .collect::<Vec<_>>();
        if removed.is_empty() {
            return Vec::new();
        }
        let retained_keys = self
            .thumbnail_keys
            .values()
            .cloned()
            .collect::<HashSet<_>>();
        for update in &removed {
            if let Some(key) = update.key.as_deref() {
                if !retained_keys.contains(key) {
                    self.thumbnail.invalidate(key);
                }
            }
        }
        removed
            .into_iter()
            .map(|update| ThumbnailKeyUpdate {
                id: update.id,
                key: None,
            })
            .collect()
    }

    /// 用新删除快照替换单级撤销槽并生成稳定可用事件
    ///
    /// @param snapshot 历史端口返回的删除快照
    /// @return 可撤销状态事件
    fn replace_delete_undo(&mut self, snapshot: DeletedHistorySnapshot) -> UiEvent {
        let snapshot = restorable_deleted_snapshot(snapshot);
        self.delete_undo = None;
        if snapshot.is_empty() {
            return UiEvent::DeleteUndoUnavailable;
        }
        let count = snapshot.len();
        self.delete_undo = Some(DeleteUndoSlot {
            snapshot,
            expires_at: self.clock.now().saturating_add(self.delete_undo_window),
        });
        UiEvent::DeleteUndoAvailable { count }
    }

    /// 构造一次成功提交批次并推进历史修订号
    ///
    /// @param request_id 调用方请求标识
    /// @param events 提交事件
    /// @param thumbnail_keys 缩略图键变化
    /// @param invalidated_ids 失效条目标识
    /// @param thumbnail_errors 缩略图调度降级错误
    /// @return 带新修订号的提交批次
    fn committed(
        &mut self,
        request_id: Option<u64>,
        events: Vec<UiEvent>,
        thumbnail_keys: Vec<ThumbnailKeyUpdate>,
        invalidated_ids: Vec<i64>,
        thumbnail_errors: Vec<PortError>,
    ) -> CommittedBatch {
        self.history_revision = self.history_revision.wrapping_add(1);
        CommittedBatch {
            revision: self.history_revision,
            request_id,
            events,
            thumbnail_keys: deduplicate_thumbnail_updates(thumbnail_keys),
            invalidated_ids,
            thumbnail_errors,
        }
    }
}

/// 按条目标识合并同一批次内的缩略图键变化并保留最后一次结果
///
/// @param updates 原始缩略图键变化序列
/// @return 每个条目标识只保留最终变化的列表
fn deduplicate_thumbnail_updates(updates: Vec<ThumbnailKeyUpdate>) -> Vec<ThumbnailKeyUpdate> {
    let mut positions = HashMap::new();
    let mut deduplicated = Vec::with_capacity(updates.len());
    for update in updates {
        if let Some(index) = positions.get(&update.id).copied() {
            deduplicated[index] = update;
        } else {
            positions.insert(update.id, deduplicated.len());
            deduplicated.push(update);
        }
    }
    deduplicated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::{FakeHistory, FakeThumbnail};
    use crate::history::RetentionPolicy;
    use crate::{ClipboardObservation, ClipboardRepresentation, PreparedCapture};
    use std::sync::{Arc, Mutex};

    /// 可手动推进的确定性单调时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct ManualClock {
        now: Arc<Mutex<Duration>>,
    }

    impl ManualClock {
        /// 创建从零开始的时钟
        ///
        /// @return 手动时钟
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(Duration::ZERO)),
            }
        }

        /// 推进时钟
        ///
        /// @param by 推进的时长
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

    /// 将观察结果预检后送入历史核心
    ///
    /// @param core 历史核心
    /// @param observation 待采集观察
    /// @param request_id 请求标识
    /// @return 历史核心结果
    /// @throws PortError 历史核心采集失败时返回
    fn capture(
        core: &mut HistoryCore,
        observation: ClipboardObservation,
        request_id: Option<u64>,
    ) -> Result<HistoryCoreResult, PortError> {
        let prepared: PreparedCapture = observation.prepare_capture();
        let sequence = 0;
        core.capture_prevalidated(
            &observation,
            prepared.representation_digest,
            sequence,
            None,
            request_id,
        )
    }

    /// 验证成功提交递增修订号并由搜索响应回传
    #[test]
    fn successful_commits_increment_revision_and_search_reports_it() {
        let mut core = HistoryCore::new(FakeHistory::default());
        assert_eq!(core.history_revision(), 0);

        let result = capture(
            &mut core,
            ClipboardObservation::new("first", None, 1),
            Some(11),
        )
        .unwrap();
        let batch = result.batch.expect("采集应发布提交批次");
        assert_eq!(batch.revision, 1);
        assert_eq!(batch.request_id, Some(11));
        assert!(matches!(
            batch.events.as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));

        let pin = core.toggle_pinned(1, Some(12)).unwrap();
        assert_eq!(pin.revision, 2);
        assert_eq!(pin.request_id, Some(12));

        let search = core
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(search.revision, 2);
        assert_eq!(search.page.items.len(), 1);
        assert!(search.page.items[0].pinned);
    }

    /// 验证淘汰标识与缩略图键变化进入提交批次
    #[test]
    fn capture_eviction_ids_and_thumbnail_key_changes_enter_batch() {
        let thumbnail = FakeThumbnail::default();
        let history = FakeHistory::default().with_retention_policy(RetentionPolicy::new(1, 60_000));
        let mut core = HistoryCore::new(history).with_thumbnail(thumbnail);
        let first = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }]),
            None,
            1,
        );
        let first_batch = capture(&mut core, first, None).unwrap().batch.unwrap();
        assert_eq!(first_batch.revision, 1);
        assert_eq!(first_batch.thumbnail_keys.len(), 1);
        assert_eq!(first_batch.thumbnail_keys[0].id, 1);
        assert!(first_batch.thumbnail_keys[0].key.is_some());

        let second = ClipboardObservation::new("second", None, 2);
        let second_batch = capture(&mut core, second, None).unwrap().batch.unwrap();
        assert_eq!(second_batch.revision, 2);
        assert_eq!(second_batch.invalidated_ids, vec![1]);
        assert!(second_batch
            .events
            .contains(&UiEvent::ClipboardDeleted { id: 1 }));
        assert_eq!(
            second_batch.thumbnail_keys,
            vec![ThumbnailKeyUpdate { id: 1, key: None }]
        );
        assert!(core.thumbnail_key(1).is_none());
    }

    /// 验证删除失败保持修订号、缩略图和撤销状态
    #[test]
    fn failed_delete_keeps_revision_thumbnail_and_undo_state() {
        let thumbnail = FakeThumbnail::default();
        let history = FakeHistory::default()
            .failing_delete(PortError::new("history_write_failed", "历史写入失败"));
        let mut core = HistoryCore::new(history).with_thumbnail(thumbnail);
        let image = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![7, 8, 9],
            }]),
            None,
            1,
        );
        let initial = capture(&mut core, image, None).unwrap().batch.unwrap();
        assert_eq!(initial.revision, 1);
        let key_before = core.thumbnail_key(1).map(str::to_owned);
        assert!(key_before.is_some());

        let error = core.delete(1, Some(9)).unwrap_err();
        assert_eq!(error.code, "history_write_failed");
        assert_eq!(core.history_revision(), 1);
        assert_eq!(core.thumbnail_key(1), key_before.as_deref());
        assert!(core.get(1).unwrap().is_some());
        assert!(core.undo_delete(None).unwrap().batch.is_none());
    }

    /// 验证恢复失败保持修订号并保留撤销槽位
    #[test]
    fn failed_restore_keeps_revision_and_retains_undo_slot() {
        let history = FakeHistory::with_record(ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "undo".into(),
            plain_text: Some("undo".into()),
            source_app: None,
            created_at_ms: 1,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        })
        .failing_restore_deleted(PortError::new("history_write_failed", "恢复失败"));
        let mut core = HistoryCore::new(history);
        let deleted = core.delete(1, None).unwrap().batch.unwrap();
        assert_eq!(deleted.revision, 1);

        let error = core.undo_delete(None).unwrap_err();
        assert_eq!(error.code, "history_write_failed");
        assert_eq!(core.history_revision(), 1);
        assert!(core.get(1).unwrap().is_none());

        let retried = core.undo_delete(None).unwrap().batch.unwrap();
        assert_eq!(retried.revision, 2);
        assert!(core.get(1).unwrap().is_some());
    }

    /// 验证手动时钟推进使撤销槽位过期且不递增修订号
    #[test]
    fn manual_clock_expires_undo_slot_without_advancing_revision() {
        let clock = ManualClock::new();
        let history = FakeHistory::with_record(ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "expire".into(),
            plain_text: Some("expire".into()),
            source_app: None,
            created_at_ms: 1,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        });
        let mut core = HistoryCore::new(history)
            .with_clock(clock.clone())
            .with_delete_undo_window(Duration::from_secs(5));
        let deleted = core.delete(1, None).unwrap().batch.unwrap();
        assert_eq!(deleted.revision, 1);
        clock.advance(Duration::from_secs(6));
        let result = core.undo_delete(None).unwrap();
        assert!(result.batch.is_none());
        assert_eq!(result.events, vec![UiEvent::DeleteUndoUnavailable]);
        assert_eq!(core.history_revision(), 1);
        assert!(core.get(1).unwrap().is_none());
    }

    /// 验证默认删除撤销窗口在 9.999 秒内仍可恢复，达到 10 秒后自动失效
    #[test]
    fn default_ten_second_delete_undo_window_boundary() {
        assert_eq!(DELETE_UNDO_WINDOW, Duration::from_secs(10));
        let record = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "ten-second".into(),
            plain_text: Some("ten-second".into()),
            source_app: None,
            created_at_ms: 1,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        let clock = ManualClock::new();
        let mut core =
            HistoryCore::new(FakeHistory::with_record(record.clone())).with_clock(clock.clone());

        core.delete(1, None).unwrap();
        clock.advance(Duration::from_millis(9_999));
        let restored = core.undo_delete(None).unwrap().batch.unwrap();
        assert_eq!(
            restored.events,
            vec![
                UiEvent::ClipboardRestored(record),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );

        core.delete(1, None).unwrap();
        clock.advance(Duration::from_secs(10));
        assert!(core.expire_delete_undo_if_needed());
        let expired = core.undo_delete(None).unwrap();
        assert_eq!(expired.events, vec![UiEvent::DeleteUndoUnavailable]);
        assert!(core.get(1).unwrap().is_none());
    }

    /// 验证来源策略提交递增修订号而搜索失败不递增
    #[test]
    fn source_policy_commit_increments_revision_and_failed_search_does_not() {
        let mut core = HistoryCore::new(FakeHistory::default());
        let result = core
            .set_source_app_ignored("/Applications/Password.Manager --secret", true, Some(3))
            .unwrap();
        let batch = result.batch.unwrap();
        assert_eq!(batch.revision, 1);
        assert_eq!(
            batch.events,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "password.manager".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec!["password.manager".into()],
                },
            ]
        );

        let failing = HistoryCore::new(
            FakeHistory::default()
                .failing_search(PortError::new("history_unavailable", "历史不可用")),
        );
        let mut failing = failing;
        assert!(failing
            .search(&SearchQuery {
                text: "x".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::UnpinnedOnly,
            })
            .is_err());
        assert_eq!(failing.history_revision(), 0);
    }

    /// 验证采集失败保持修订号、缩略图和抑制状态
    #[test]
    fn failed_capture_keeps_revision_thumbnail_and_suppression_state() {
        let thumbnail = FakeThumbnail::default();
        let thumbnail_observations = Arc::clone(&thumbnail.observations);
        let history = FakeHistory::default()
            .failing_capture(PortError::new("history_write_failed", "历史写入失败"));
        let mut core = HistoryCore::new(history).with_thumbnail(thumbnail);
        core.set_suppressed_writeback(
            ClipboardRepresentations::from_plain_text("suppressed"),
            10,
            None,
        );

        let external = ClipboardObservation::new("external", None, 1);
        let prepared = external.prepare_capture();
        let error = core
            .capture_prevalidated(&external, prepared.representation_digest, 11, None, Some(7))
            .unwrap_err();
        assert_eq!(error.code, "history_write_failed");
        assert_eq!(core.history_revision(), 0);
        assert!(core.get(1).unwrap().is_none());
        assert!(thumbnail_observations.lock().unwrap().is_empty());
        let undo = core.undo_delete(None).unwrap();
        assert!(undo.batch.is_none());
        assert_eq!(undo.events, vec![UiEvent::DeleteUndoUnavailable]);
        assert_eq!(core.history_revision(), 0);

        // 提交失败后写回抑制保持有效，后续匹配的自身写回仍会被忽略且不产生提交
        let matching = ClipboardObservation::new("suppressed", None, 2);
        let prepared = matching.prepare_capture();
        let result = core
            .capture_prevalidated(&matching, prepared.representation_digest, 12, None, Some(8))
            .unwrap();
        assert!(result.batch.is_none());
        assert!(result.events.is_empty());
        assert_eq!(core.history_revision(), 0);
        assert!(core.get(1).unwrap().is_none());
        assert!(thumbnail_observations.lock().unwrap().is_empty());

        // 抑制被匹配观察消费后，新的外部观察才能成功提交
        let next = ClipboardObservation::new("after-failure", None, 3);
        let prepared = next.prepare_capture();
        let batch = core
            .capture_prevalidated(&next, prepared.representation_digest, 13, None, Some(9))
            .unwrap()
            .batch
            .expect("后续外部观察应发布提交批次");
        assert_eq!(batch.revision, 1);
        assert_eq!(batch.request_id, Some(9));
        assert_eq!(core.history_revision(), 1);
        assert_eq!(
            core.get(1).unwrap().unwrap().plain_text.as_deref(),
            Some("after-failure")
        );
        assert_eq!(thumbnail_observations.lock().unwrap().len(), 1);
    }
}
