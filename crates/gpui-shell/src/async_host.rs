//! 异步常驻宿主与只读界面投影
//!
//! 本模块把历史权威状态留在 `CaptureStorageActor`，界面线程只持有 `ShellProjection`
//! `AsyncResidentHost` 在一次非阻塞 tick 中转发 actor、剪贴板 worker、自动粘贴效果线程与
//! 宿主线程前台恢复之间的消息，并按查询标识、历史修订号与详情请求标识过滤迟到响应
//!
//! 宿主提供可选的生产控制器：设置文件写入、线程亲和的热键替换与平台能力快照刷新
//! 打开表面时在宿主线程执行短暂的前台捕获，关闭 Quick Picker 时按代次完成原前台恢复
//! 缩略图恢复由宿主在收到 actor 输出后自动续推进，历史权威状态始终只由 actor 持有

use crate::{
    focused_library_record_id, settings_locale, settings_theme_mode, ui_locale, ui_theme_mode,
    ColorScheme, FocusTarget, KeyInput, LibraryActionTarget, LibraryState, Locale, PickerAction,
    PointerInput, ShellInput, ShellView, ThemeMode, TrayCommand, UiState, SETTINGS_ACTIONS,
};
use clipboard_domain::{ErrorCode, PasteMode, PinnedFilter, SearchPage, SearchQuery, UiEvent};
use lumaclip_application::capture_actor::{
    CaptureClipboardCommand, CaptureEffectCompletion, CaptureEffectRequest, CaptureStorageActor,
    CaptureStorageActorSubmitError, CaptureStorageCommand, CaptureStorageInput,
    CaptureStorageOutput, RecordDetails, CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL,
    CAPTURE_STORAGE_ACTOR_ERROR_INPUT_CHANNEL_CLOSED,
};
use lumaclip_application::clipboard_worker::{
    ClipboardIoWorker, ClipboardPauseGate, ClipboardWorkerEvent,
    CLIPBOARD_WORKER_ERROR_COMMAND_CHANNEL_CLOSED,
};
use lumaclip_application::effect_worker::{
    PasteEffectRequest, PasteEffectResult, PasteEffectWorker,
};
use lumaclip_application::history_core::{CommittedBatch, ThumbnailKeyUpdate};
use lumaclip_application::settings::{AppSettings, SettingsStore};
use lumaclip_application::update::{UpdateErrorCode, UpdatePort, UpdateService, UpdateState};
use lumaclip_application::{
    CapabilitiesPort, CapabilityStatus, ClipboardRepresentations, ForegroundRestoreDriver,
    ForegroundRestoreProgress, ForegroundWindowPort, GlobalHotkeyPort, PlatformCapabilities,
    PortError, ThumbnailArtifact, ThumbnailCache,
};
use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// 单次异步宿主 tick 最多处理的消息数量
///
/// 该上限防止持续到达的轮询完成事件或输出批次占满整个界面帧
///
/// @author LumaClip Contributors
/// @since 2026-12-28
const ASYNC_HOST_MAX_PENDING_EVENTS: usize = 64;

/// 异步宿主退出时等待后台线程回收的总时限
///
/// 超时后尚未退出的线程保持分离，避免退出流程无限等待 SQLite 或平台调用
///
/// @author LumaClip Contributors
/// @since 2026-12-29
const ASYNC_HOST_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// 未接入自动粘贴效果线程时使用的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
const ASYNC_HOST_ERROR_AUTO_PASTE_UNAVAILABLE: &str = "auto_paste_unavailable";

/// 已应用到界面投影的一页搜索结果
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedSearchProjection {
    /// 本次搜索的查询标识
    pub query_id: u64,
    /// 搜索结果对应的已提交历史修订号
    pub revision: u64,
    /// 本次搜索使用的查询条件
    pub query: SearchQuery,
    /// 已应用到界面状态的结果页
    pub page: SearchPage,
}

/// Library 当前焦点条目的内容表示缓存
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryPreviewProjection {
    /// 缓存的条目标识
    pub id: i64,
    /// 读取详情时对应的历史修订号
    pub revision: u64,
    /// 该条目的全部内容表示
    pub representations: ClipboardRepresentations,
}

/// 选择流程当前投影到的挂起阶段
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionStageProjection {
    /// 等待剪贴板写回和最近使用时间提交
    AwaitingWriteback,
    /// 等待宿主线程恢复原前台窗口
    AwaitingForegroundRestore,
    /// 等待自动粘贴效果线程返回结果
    AwaitingAutoPaste,
}

/// 当前挂起选择的界面投影
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSelectionProjection {
    /// 本次选择对应的 actor 请求标识
    pub request_id: u64,
    /// 被选择的条目标识
    pub id: i64,
    /// actor 分配的选择代次；效果请求到达前为 `None`
    pub generation: Option<u64>,
    /// 当前等待的外部阶段
    pub stage: SelectionStageProjection,
    /// 是否已经收到剪贴板写回成功确认
    pub writeback_confirmed: bool,
}

/// 由纯界面状态和 actor 已提交输出组成的只读投影
///
/// 该类型不持有历史服务或存储锁，列表、搜索页、缩略图键与详情缓存只由 actor 输出更新
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellProjection {
    /// 面向 GPUI 视图层的壳状态
    view: ShellView,
    /// 已经应用到投影的单调历史修订号
    history_revision: u64,
    /// 当前查询标识；新的搜索输入会立即替换该标识
    active_query_id: Option<u64>,
    /// 最近一次通过校验并应用的搜索结果
    applied_search: Option<AppliedSearchProjection>,
    /// 历史条目标识到缩略图缓存键的投影
    thumbnail_keys: HashMap<i64, String>,
    /// Library 当前焦点条目的详情缓存
    library_preview: Option<LibraryPreviewProjection>,
    /// 当前挂起的选择流程
    pending_selection: Option<PendingSelectionProjection>,
    /// 等待 actor 确认的暂停命令请求标识
    pending_pause_request_id: Option<u64>,
    /// 最近一次成功写回的条目标识
    last_writeback_id: Option<i64>,
    /// 是否需要原生宿主重新激活窗口
    host_wake_requested: bool,
    /// 投影每次发生可见变化时递增的修订号
    projection_revision: u64,
}

/// 应用一组界面事件后的投影变化摘要
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProjectionEventOutcome {
    /// 是否需要重新发送当前搜索
    search_refresh_required: bool,
    /// 是否需要唤醒原生宿主窗口
    host_wake_required: bool,
}

/// 应用一次提交批次后的投影变化摘要
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CommittedProjectionOutcome {
    /// 因键变化或条目失效需要从共享缓存移除的缩略图键
    removed_thumbnail_keys: Vec<String>,
    /// 是否需要重新发送当前搜索
    search_refresh_required: bool,
}

/// 应用一次选择收尾后的投影变化摘要
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SelectionSettledOutcome {
    /// 是否需要重新发送当前搜索
    search_refresh_required: bool,
}

impl ShellProjection {
    /// 使用已加载的设置和平台能力创建初始投影
    ///
    /// UI 只接收纯状态快照，历史存储与平台访问由后台 worker 负责
    ///
    /// @param settings 已加载的应用设置
    /// @param capabilities 初始平台能力快照
    /// @param registered_hotkey 启动时已成功注册的快捷键
    /// @return 与应用设置一致的只读投影
    pub fn from_settings(
        settings: &AppSettings,
        capabilities: PlatformCapabilities,
        registered_hotkey: Option<&str>,
    ) -> Self {
        let mut ui = UiState::default();
        ui.set_theme_mode(ui_theme_mode(settings.theme));
        ui.set_locale(ui_locale(settings.locale));
        ui.set_reduced_motion(settings.reduced_motion);
        ui.registered_hotkey = registered_hotkey.unwrap_or_default().to_owned();
        Self::new(ShellView {
            running: true,
            quick_picker_visible: false,
            quick_picker_empty: true,
            settings_visible: false,
            library_visible: false,
            capture_paused: false,
            auto_paste_enabled: settings.auto_paste_enabled,
            auto_check_updates: settings.auto_check_updates,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            update_state: UpdateState::Idle,
            update_in_place_supported: false,
            capabilities,
            ui,
            library: LibraryState::default(),
        })
    }

    /// 使用初始壳视图创建投影
    ///
    /// @param view 初始壳视图
    /// @return 新的只读投影
    pub fn new(view: ShellView) -> Self {
        Self {
            view,
            history_revision: 0,
            active_query_id: None,
            applied_search: None,
            thumbnail_keys: HashMap::new(),
            library_preview: None,
            pending_selection: None,
            pending_pause_request_id: None,
            last_writeback_id: None,
            host_wake_requested: false,
            projection_revision: 0,
        }
    }

    /// 返回当前壳视图
    ///
    /// @return 面向 GPUI 视图层的只读状态
    pub fn view(&self) -> &ShellView {
        &self.view
    }

    /// 返回已经应用的历史修订号
    ///
    /// @return 当前历史修订号
    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    /// 返回当前搜索查询标识
    ///
    /// @return 当前查询标识，尚未发起搜索时返回 `None`
    pub fn current_query_id(&self) -> Option<u64> {
        self.active_query_id
    }

    /// 返回最近一次已应用的搜索结果
    ///
    /// @return 已应用的搜索页投影
    pub fn applied_search(&self) -> Option<&AppliedSearchProjection> {
        self.applied_search.as_ref()
    }

    /// 返回当前缩略图键映射
    ///
    /// @return 按历史条目标识索引的缓存键映射
    pub fn thumbnail_keys(&self) -> &HashMap<i64, String> {
        &self.thumbnail_keys
    }

    /// 返回指定条目的缩略图缓存键
    ///
    /// @param id 历史条目标识
    /// @return 存在缓存键时返回其引用
    pub fn thumbnail_key(&self, id: i64) -> Option<&str> {
        self.thumbnail_keys.get(&id).map(String::as_str)
    }

    /// 组装当前可渲染的缩略图产物
    ///
    /// @param cache 共享缩略图缓存
    /// @return 按历史条目标识索引的已生成缩略图
    pub fn thumbnail_artifacts(&self, cache: &ThumbnailCache) -> HashMap<i64, ThumbnailArtifact> {
        self.thumbnail_keys
            .iter()
            .filter_map(|(id, key)| cache.get(key).map(|artifact| (*id, artifact)))
            .collect()
    }

    /// 返回当前 Library 详情缓存
    ///
    /// @return 最近一次成功读取的详情缓存
    pub fn library_preview(&self) -> Option<&LibraryPreviewProjection> {
        self.library_preview.as_ref()
    }

    /// 返回当前 Library 焦点条目可用的内容表示
    ///
    /// 只有 Library 可见、焦点条目与缓存条目一致且修订号仍匹配时才返回
    ///
    /// @return 焦点条目的内容表示集合
    pub fn library_preview_representations(&self) -> Option<&ClipboardRepresentations> {
        let focused = focused_library_record_id(&self.view)?;
        self.library_preview
            .as_ref()
            .filter(|preview| preview.id == focused && preview.revision == self.history_revision)
            .map(|preview| &preview.representations)
    }

    /// 返回当前挂起选择
    ///
    /// @return 存在挂起选择时返回其投影
    pub fn pending_selection(&self) -> Option<&PendingSelectionProjection> {
        self.pending_selection.as_ref()
    }

    /// 判断是否存在挂起选择
    ///
    /// @return 存在挂起选择时返回 `true`
    pub fn has_pending_selection(&self) -> bool {
        self.pending_selection.is_some()
    }

    /// 返回当前挂起选择的条目标识
    ///
    /// @return 存在挂起选择时返回条目标识
    pub fn pending_selection_id(&self) -> Option<i64> {
        self.pending_selection
            .as_ref()
            .map(|selection| selection.id)
    }

    /// 返回当前选择流程所处阶段
    ///
    /// @return 存在挂起选择时返回其阶段
    pub fn selection_stage(&self) -> Option<SelectionStageProjection> {
        self.pending_selection
            .as_ref()
            .map(|selection| selection.stage)
    }

    /// 判断是否存在等待宿主线程完成的前台恢复
    ///
    /// @return 选择处于前台恢复阶段时返回 `true`
    pub fn has_pending_foreground_restore(&self) -> bool {
        self.selection_stage() == Some(SelectionStageProjection::AwaitingForegroundRestore)
    }

    /// 返回等待 actor 确认的暂停请求标识
    ///
    /// @return 存在待确认暂停请求时返回请求标识
    pub fn pending_pause_request_id(&self) -> Option<u64> {
        self.pending_pause_request_id
    }

    /// 返回最近一次成功写回的条目标识
    ///
    /// @return 最近一次写回成功确认对应的条目标识
    pub fn last_writeback_id(&self) -> Option<i64> {
        self.last_writeback_id
    }

    /// 消费一次原生窗口唤醒请求
    ///
    /// @return 自上次消费以来是否需要重新激活窗口
    pub fn take_host_wake_request(&mut self) -> bool {
        std::mem::take(&mut self.host_wake_requested)
    }

    /// 返回投影修订号
    ///
    /// @return 每次可见投影变化后递增的修订号
    pub fn projection_revision(&self) -> u64 {
        self.projection_revision
    }

    /// 在保持投影修订号更新的前提下修改纯 UI 状态
    ///
    /// 该入口只允许修改搜索草稿、焦点、锁、设置页和主题语言等界面状态，不得写入权威列表
    ///
    /// @param update 修改 UI 状态的闭包
    /// @return 闭包返回值
    pub fn update_ui<R>(&mut self, update: impl FnOnce(&mut UiState) -> R) -> R {
        let result = update(&mut self.view.ui);
        self.touch();
        result
    }

    /// 更新系统明暗配色投影
    ///
    /// @param scheme 宿主窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.view.ui.set_system_scheme(scheme);
        self.touch();
    }

    /// 更新主题模式投影
    ///
    /// 设置文件持久化由宿主设置控制器负责
    ///
    /// @param mode 新的主题模式
    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.view.ui.set_theme_mode(mode);
        self.touch();
    }

    /// 更新界面语言投影
    ///
    /// 设置文件持久化由宿主设置控制器负责
    ///
    /// @param locale 新的界面语言
    pub fn set_locale(&mut self, locale: Locale) {
        self.view.ui.set_locale(locale);
        self.touch();
    }

    /// 更新减少动效投影
    ///
    /// 设置文件持久化由宿主设置控制器负责
    ///
    /// @param enabled 是否启用减少动效
    pub fn set_reduced_motion(&mut self, enabled: bool) {
        self.view.ui.set_reduced_motion(enabled);
        self.touch();
    }

    /// 设置 Quick Picker 锁定状态投影
    ///
    /// @param locked 是否锁定
    pub fn set_picker_locked(&mut self, locked: bool) {
        self.view.ui.set_picker_locked(locked);
        self.touch();
    }

    /// 设置当前搜索查询标识
    ///
    /// @param query_id 新的查询标识
    fn set_active_query_id(&mut self, query_id: u64) {
        self.active_query_id = Some(query_id);
        self.touch();
    }

    /// 推进已应用历史修订号并在版本变化时失效详情缓存
    ///
    /// @param revision 新的历史修订号
    /// @return 修订号实际前进时返回 `true`
    fn advance_history_revision(&mut self, revision: u64) -> bool {
        if revision <= self.history_revision {
            return false;
        }
        self.history_revision = revision;
        self.library_preview = None;
        self.touch();
        true
    }

    /// 设置挂起选择投影
    ///
    /// @param selection 新的挂起选择
    fn set_pending_selection(&mut self, selection: PendingSelectionProjection) {
        self.pending_selection = Some(selection);
        self.touch();
    }

    /// 在提交失败时移除尚未发出的挂起选择
    ///
    /// @param request_id 需要移除的请求标识
    fn clear_pending_selection_request(&mut self, request_id: u64) {
        if self
            .pending_selection
            .as_ref()
            .is_some_and(|selection| selection.request_id == request_id)
        {
            self.pending_selection = None;
            self.touch();
        }
    }

    /// 更新当前挂起选择的外部阶段
    ///
    /// @param request_id 效果请求对应的选择请求标识
    /// @param generation actor 分配的选择代次
    /// @param stage 新的等待阶段
    /// @return 当前挂起选择与该请求匹配时返回 `true`
    fn mark_selection_stage(
        &mut self,
        request_id: u64,
        generation: u64,
        stage: SelectionStageProjection,
    ) -> bool {
        let Some(selection) = self.pending_selection.as_mut() else {
            return false;
        };
        if selection.request_id != request_id {
            return false;
        }
        selection.generation = Some(generation);
        selection.stage = stage;
        self.touch();
        true
    }

    /// 在写回成功时更新挂起选择的确认状态
    ///
    /// @param id 写回成功的条目标识
    /// @param request_id 提交批次或命令事件对应的请求标识
    fn confirm_selection_writeback(&mut self, id: i64, request_id: Option<u64>) {
        let Some(selection) = self.pending_selection.as_mut() else {
            return;
        };
        if selection.id != id {
            return;
        }
        if request_id.is_some_and(|request_id| selection.request_id != request_id) {
            return;
        }
        if !selection.writeback_confirmed {
            selection.writeback_confirmed = true;
            self.touch();
        }
    }

    /// 按请求标识或代次清理挂起选择
    ///
    /// @param request_id 被取消选择的请求标识
    /// @param generation 被取消选择的代次
    fn clear_selection_if_matches(&mut self, request_id: u64, generation: u64) {
        let matches = self.pending_selection.as_ref().is_some_and(|selection| {
            selection.request_id == request_id || selection.generation == Some(generation)
        });
        if matches {
            self.pending_selection = None;
            self.touch();
        }
    }

    /// 按已取消代次清理仍停留在效果阶段的挂起选择
    ///
    /// @param generation 被取消的选择代次
    fn clear_selection_generation_if_matches(&mut self, generation: u64) {
        let matches = self
            .pending_selection
            .as_ref()
            .and_then(|selection| selection.generation)
            .is_some_and(|pending_generation| pending_generation <= generation);
        if matches {
            self.pending_selection = None;
            self.touch();
        }
    }

    /// 设置待确认暂停请求标识
    ///
    /// @param request_id 暂停命令请求标识
    fn set_pending_pause_request_id(&mut self, request_id: Option<u64>) {
        if self.pending_pause_request_id != request_id {
            self.pending_pause_request_id = request_id;
            self.touch();
        }
    }

    /// 更新待确认暂停请求的匹配状态
    ///
    /// @param request_id actor 确认的暂停请求标识
    /// @return 该确认是否对应当前暂停请求
    fn accepts_pause_confirmation(&self, request_id: u64) -> bool {
        self.pending_pause_request_id
            .is_none_or(|pending| pending == request_id)
    }

    /// 清除已确认暂停请求的挂起标识
    ///
    /// @param request_id actor 确认的暂停请求标识
    fn clear_pause_request_if_matches(&mut self, request_id: u64) {
        if self.pending_pause_request_id == Some(request_id) {
            self.pending_pause_request_id = None;
            self.touch();
        }
    }

    /// 应用一组界面事件到纯 UI 状态和投影派生字段
    ///
    /// @param events actor 或提交批次产生的事件
    /// @return 本次事件产生的搜索刷新与宿主唤醒需求
    fn apply_events(&mut self, events: &[UiEvent]) -> ProjectionEventOutcome {
        let mut outcome = ProjectionEventOutcome::default();
        for event in events {
            match event {
                UiEvent::ClipboardWriteCompleted { id } => {
                    self.last_writeback_id = Some(*id);
                }
                UiEvent::CaptureStateChanged { paused } => {
                    self.view.capture_paused = *paused;
                }
                UiEvent::PasteFailed { .. } => {
                    outcome.host_wake_required = true;
                }
                UiEvent::Error { code } if *code == ErrorCode::ForegroundRestoreFailed => {
                    outcome.host_wake_required = true;
                }
                UiEvent::ClipboardAdded(_)
                | UiEvent::ClipboardUpdated(_)
                | UiEvent::ClipboardRestored(_)
                | UiEvent::ClipboardDeleted { .. }
                | UiEvent::DeleteUndoCompleted { .. } => {
                    outcome.search_refresh_required = true;
                }
                _ => {}
            }
            self.view.ui.apply_event(event);
            self.view.library.apply_event(event);
            if let UiEvent::SearchPage(page) = event {
                self.view.quick_picker_empty = page.items.is_empty();
            }
        }
        self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();
        if self.view.library_visible {
            self.reconcile_library_focus();
        }
        if outcome.host_wake_required {
            self.host_wake_requested = true;
        }
        self.touch();
        outcome
    }

    /// 应用一次成功历史提交批次
    ///
    /// @param batch actor 发布的提交批次
    /// @return 缩略图键移除列表与搜索刷新需求
    fn apply_committed_batch(&mut self, batch: CommittedBatch) -> CommittedProjectionOutcome {
        if batch.revision < self.history_revision {
            return CommittedProjectionOutcome::default();
        }
        let revision_advanced = self.advance_history_revision(batch.revision);
        let mut removed_thumbnail_keys =
            self.apply_thumbnail_updates(&batch.thumbnail_keys, &batch.invalidated_ids);
        let event_outcome = self.apply_events(&batch.events);
        for event in &batch.events {
            if let UiEvent::ClipboardWriteCompleted { id } = event {
                self.confirm_selection_writeback(*id, batch.request_id);
            }
        }
        removed_thumbnail_keys.sort();
        removed_thumbnail_keys.dedup();
        CommittedProjectionOutcome {
            removed_thumbnail_keys,
            search_refresh_required: revision_advanced || event_outcome.search_refresh_required,
        }
    }

    /// 应用 actor 的非提交命令事件
    ///
    /// @param request_id 命令请求标识
    /// @param events 命令产生的事件
    /// @return 本次事件产生的投影变化摘要
    fn apply_command_events(
        &mut self,
        request_id: u64,
        events: &[UiEvent],
    ) -> ProjectionEventOutcome {
        let outcome = self.apply_events(events);
        for event in events {
            if let UiEvent::ClipboardWriteCompleted { id } = event {
                self.confirm_selection_writeback(*id, Some(request_id));
            }
        }
        outcome
    }

    /// 应用一次选择收尾
    ///
    /// @param request_id 选择请求标识
    /// @param id 被选择的条目标识
    /// @param events 选择收尾事件
    /// @return 是否需要刷新当前搜索
    fn apply_selection_settled(
        &mut self,
        request_id: u64,
        id: i64,
        events: &[UiEvent],
    ) -> SelectionSettledOutcome {
        let pending = self.pending_selection.take();
        let matching_pending = pending
            .as_ref()
            .is_some_and(|selection| selection.request_id == request_id);
        let writeback_from_pending = matching_pending
            && pending
                .as_ref()
                .is_some_and(|selection| selection.writeback_confirmed);
        let writeback_from_events = events.iter().any(|event| {
            matches!(
                event,
                UiEvent::ClipboardWriteCompleted { id: completed_id }
                    if *completed_id == id
            )
        });
        if pending.is_some() && !matching_pending {
            self.pending_selection = pending;
        }

        let event_outcome = self.apply_events(events);
        let selection_failed = events.iter().any(|event| {
            matches!(event, UiEvent::PasteFailed { id: failed_id, .. } if *failed_id == id)
                || matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ForegroundRestoreFailed
                )
        });
        // 只有当前仍挂起的选择请求才能关闭界面，避免取消后迟到的收尾结果关闭新打开的窗口
        let writeback_confirmed =
            matching_pending && (writeback_from_pending || writeback_from_events);
        let can_finish = matching_pending;
        let mut search_refresh_required = event_outcome.search_refresh_required;
        if can_finish && writeback_confirmed {
            self.finish_picker_selection_projection(events, id, true);
            if selection_failed {
                search_refresh_required = true;
            }
        }
        self.touch();
        SelectionSettledOutcome {
            search_refresh_required,
        }
    }

    /// 应用 actor 确认的暂停状态变化
    ///
    /// @param request_id 暂停命令请求标识
    /// @param paused 已确认的暂停状态
    /// @param event 状态变化事件
    /// @return 确认是否已应用到投影
    fn apply_state_changed(&mut self, request_id: u64, paused: bool, event: &UiEvent) -> bool {
        if !self.accepts_pause_confirmation(request_id) {
            return false;
        }
        self.view.capture_paused = paused;
        self.apply_events(std::slice::from_ref(event));
        self.clear_pause_request_if_matches(request_id);
        self.touch();
        true
    }

    /// 应用一页已经通过查询标识与修订号校验的搜索结果
    ///
    /// @param query_id 查询标识
    /// @param revision 结果对应的历史修订号
    /// @param query 本次搜索查询条件
    /// @param append 是否把结果追加到当前页
    /// @param page 搜索结果页
    /// @return 因缩略图键裁剪而需要从共享缓存移除的键
    fn apply_search_page(
        &mut self,
        query_id: u64,
        revision: u64,
        query: SearchQuery,
        append: bool,
        page: SearchPage,
    ) -> Vec<String> {
        if append {
            let Some(applied) = self.applied_search.as_mut() else {
                return Vec::new();
            };
            if applied.query_id != query_id || applied.revision != revision {
                return Vec::new();
            }
            for record in &page.items {
                if !applied
                    .page
                    .items
                    .iter()
                    .any(|existing| existing.id == record.id)
                {
                    applied.page.items.push(record.clone());
                }
            }
            applied.page.total = page.total;
            applied.page.next_offset = page.next_offset;
            self.view.ui.picker.append_search_page(&page);
            self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();
            self.touch();
            return Vec::new();
        }

        let mut removed_thumbnail_keys = Vec::new();
        self.applied_search = Some(AppliedSearchProjection {
            query_id,
            revision,
            query,
            page: page.clone(),
        });
        self.view.ui.apply_event(&UiEvent::SearchPage(page.clone()));
        self.view
            .library
            .apply_event(&UiEvent::SearchPage(page.clone()));
        self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();
        let unfiltered = if self.view.library_visible {
            self.view.library.search_text.is_empty() && !self.view.library.has_active_filters()
        } else {
            self.view.ui.picker.search_text.is_empty()
        };
        if unfiltered && page.total as usize <= page.items.len() {
            let live_ids = page
                .items
                .iter()
                .map(|record| record.id)
                .collect::<HashSet<_>>();
            let previous_keys = self.thumbnail_keys.clone();
            self.thumbnail_keys.retain(|id, _| live_ids.contains(id));
            for (id, key) in previous_keys {
                if self.thumbnail_keys.contains_key(&id) {
                    continue;
                }
                if !self
                    .thumbnail_keys
                    .values()
                    .any(|retained| retained == &key)
                {
                    removed_thumbnail_keys.push(key);
                }
            }
        }
        if self.view.library_visible {
            self.reconcile_library_focus();
        }
        removed_thumbnail_keys.sort();
        removed_thumbnail_keys.dedup();
        self.touch();
        removed_thumbnail_keys
    }

    /// 应用提交批次中的缩略图键更新与失效条目
    ///
    /// @param updates 缩略图键更新列表
    /// @param invalidated_ids 本次移除或失效的条目标识
    /// @return 不再被任何条目引用、需要从共享缓存移除的键
    fn apply_thumbnail_updates(
        &mut self,
        updates: &[ThumbnailKeyUpdate],
        invalidated_ids: &[i64],
    ) -> Vec<String> {
        let mut removed_keys = Vec::new();
        for update in updates {
            match &update.key {
                Some(key) => {
                    if let Some(previous) = self.thumbnail_keys.insert(update.id, key.clone()) {
                        if previous != *key
                            && !self
                                .thumbnail_keys
                                .values()
                                .any(|retained| retained == &previous)
                        {
                            removed_keys.push(previous);
                        }
                    }
                }
                None => {
                    if let Some(key) = self.remove_thumbnail_key(update.id) {
                        removed_keys.push(key);
                    }
                }
            }
        }
        for id in invalidated_ids {
            if let Some(key) = self.remove_thumbnail_key(*id) {
                removed_keys.push(key);
            }
        }
        removed_keys
    }

    /// 移除条目的缩略图键映射
    ///
    /// @param id 历史条目标识
    /// @return 该键不再被任何条目引用时返回被移除的键
    fn remove_thumbnail_key(&mut self, id: i64) -> Option<String> {
        let key = self.thumbnail_keys.remove(&id)?;
        if self
            .thumbnail_keys
            .values()
            .any(|retained| retained == &key)
        {
            None
        } else {
            Some(key)
        }
    }

    /// 更新 Library 详情缓存
    ///
    /// @param preview 新的详情缓存
    fn set_library_preview(&mut self, preview: LibraryPreviewProjection) {
        self.library_preview = Some(preview);
        self.touch();
    }

    /// 清除指定条目的 Library 详情缓存
    ///
    /// @param id 历史条目标识
    fn clear_library_preview_if_matches(&mut self, id: i64) {
        if self
            .library_preview
            .as_ref()
            .is_some_and(|preview| preview.id == id)
        {
            self.library_preview = None;
            self.touch();
        }
    }

    /// 清除与当前焦点不一致的 Library 详情缓存
    ///
    /// @param focused_id 当前焦点条目标识
    fn clear_library_preview_unless_focused(&mut self, focused_id: Option<i64>) {
        if self
            .library_preview
            .as_ref()
            .is_some_and(|preview| Some(preview.id) != focused_id)
        {
            self.library_preview = None;
            self.touch();
        }
    }

    /// 在提交确认后完成选择器或 Library 的界面收尾
    ///
    /// @param events 本次选择收尾事件
    /// @param selected_id 用户选择的条目标识
    /// @param writeback_confirmed 是否已经获得写回成功确认
    fn finish_picker_selection_projection(
        &mut self,
        events: &[UiEvent],
        selected_id: i64,
        writeback_confirmed: bool,
    ) {
        if !writeback_confirmed {
            return;
        }
        let selection_failed = events.iter().any(|event| {
            matches!(event, UiEvent::PasteFailed { id, .. } if *id == selected_id)
                || matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ForegroundRestoreFailed
                )
        });
        let picker_locked = self.view.ui.picker.is_locked();
        if !selection_failed {
            self.view.quick_picker_visible = false;
            self.view.library_visible = false;
            self.view.ui.close_picker();
            return;
        }

        self.view.library_visible = false;
        self.view.quick_picker_visible = true;
        self.view.ui.close_picker();
        self.view.ui.set_picker_locked(picker_locked);
        self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();
        let results = &self.view.ui.picker.results;
        let selected_index = results.iter().position(|record| record.id == selected_id);
        let focused = match self.view.ui.picker.focused {
            FocusTarget::Search => FocusTarget::Search,
            FocusTarget::Lock => FocusTarget::Lock,
            FocusTarget::Result(_) if results.is_empty() => FocusTarget::Search,
            FocusTarget::Result(index) => {
                FocusTarget::Result(selected_index.unwrap_or(index.min(results.len() - 1)))
            }
            FocusTarget::Preview | FocusTarget::LibraryAction(_) => selected_index
                .or_else(|| (!results.is_empty()).then_some(0))
                .map(FocusTarget::Result)
                .unwrap_or(FocusTarget::Search),
        };
        self.view.ui.picker.focused = focused;
        self.view.ui.picker.focus_visible = true;
    }

    /// 把 Library 越界结果或已消失动作的焦点迁移到有效目标
    fn reconcile_library_focus(&mut self) {
        if !self.view.library_visible {
            return;
        }
        let result_count = self.view.library.results.len();
        let active_row = self.view.ui.library_focus_row();
        let undo_available = self.view.ui.picker.delete_undo_available;
        let confirmation_pending = self.view.library.clear_all_confirmation_pending;
        let current = self.view.ui.focus();
        let fallback_result = |preferred: usize| {
            if result_count == 0 {
                FocusTarget::Search
            } else {
                FocusTarget::Result(preferred.min(result_count - 1))
            }
        };
        let next = match current {
            FocusTarget::Result(index) if index >= result_count => fallback_result(index),
            FocusTarget::LibraryAction(action) => match action {
                LibraryActionTarget::UndoDelete if !undo_available => fallback_result(active_row),
                LibraryActionTarget::ConfirmClearAll | LibraryActionTarget::CancelClearAll
                    if !confirmation_pending =>
                {
                    fallback_result(active_row)
                }
                _ => match action.row_index() {
                    Some(index) if index >= result_count => {
                        if result_count == 0 {
                            FocusTarget::Search
                        } else {
                            let clamped = index.min(result_count - 1);
                            FocusTarget::LibraryAction(
                                action
                                    .at_row(clamped)
                                    .expect("行级维护动作应可迁移到有效结果"),
                            )
                        }
                    }
                    _ => current,
                },
            },
            _ => current,
        };
        if next != current {
            self.view.ui.set_library_focus(next);
        }
    }

    /// 标记投影发生可见变化
    fn touch(&mut self) {
        self.projection_revision = self.projection_revision.wrapping_add(1);
    }
}

/// 搜索请求执行方式
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchExecutionMode {
    /// 以当前页替换界面结果
    Replace,
    /// 把结果追加到当前页
    Append,
}

/// 一次搜索请求的完整描述
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchSpec {
    /// 调用方查询标识
    query_id: u64,
    /// 搜索条件
    query: SearchQuery,
    /// 搜索结果的界面应用方式
    mode: SearchExecutionMode,
}

/// 已经投递给 actor 但尚未收到响应的搜索
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightSearch {
    /// actor 命令请求标识
    request_id: u64,
    /// 搜索请求描述
    spec: SearchSpec,
}

/// 最近一次发出的详情请求
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DetailRequest {
    /// actor 命令请求标识
    request_id: u64,
    /// 请求详情的条目标识
    id: i64,
    /// 发出请求时的历史修订号
    revision: u64,
}

/// 宿主线程正在等待的异步前台恢复
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingForegroundRestoreKind {
    /// 条目选择完成后恢复原前台并等待自动粘贴
    Selection,
    /// 关闭 Quick Picker 后恢复原前台
    ClosePicker,
}

/// 宿主线程正在等待的异步前台恢复
///
/// @author LumaClip Contributors
/// @since 2026-12-28
struct PendingForegroundRestore {
    /// 本次恢复所属的流程类型
    kind: PendingForegroundRestoreKind,
    /// 选择请求标识
    request_id: u64,
    /// 选择代次
    generation: u64,
    /// 平台端口提供的顶层主循环驱动器
    driver: Option<ForegroundRestoreDriver>,
}

/// 发送给后台在线更新线程的命令
enum UpdateWorkerCommand {
    /// 匿名只读检查最新 Release
    Check,
    /// 在用户显式确认后下载、校验并应用更新
    DownloadAndApply,
    /// 请求工作线程结束循环
    Shutdown,
}

/// 后台在线更新线程回传给宿主线程的状态快照
struct UpdateWorkerSnapshot {
    /// 当前更新状态
    state: UpdateState,
    /// 当前运行环境是否支持原地替换
    in_place_supported: bool,
    /// 仅在 `apply_and_relaunch` 成功启动脱离脚本后才为 `true`，避免失败前提前退出
    ready_to_exit: bool,
}

/// 运行在独立后台线程上的在线更新工作器
struct UpdateWorker {
    cmd_tx: mpsc::Sender<UpdateWorkerCommand>,
    state_rx: mpsc::Receiver<UpdateWorkerSnapshot>,
    in_place_supported: bool,
}

impl UpdateWorker {
    fn spawn<U>(current_version: String, port: U) -> Option<Self>
    where
        U: UpdatePort + 'static,
    {
        let service = UpdateService::current_platform(current_version, port);
        let in_place_supported = service.supports_in_place_update();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (state_tx, state_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("lumaclip-update-worker".into())
            .spawn(move || {
                let mut service = service;
                while let Ok(command) = cmd_rx.recv() {
                    match command {
                        UpdateWorkerCommand::Check => {
                            service.check_for_updates_with(|state| {
                                let _ = state_tx.send(UpdateWorkerSnapshot {
                                    state: state.clone(),
                                    in_place_supported,
                                    ready_to_exit: false,
                                });
                            });
                        }
                        UpdateWorkerCommand::DownloadAndApply => {
                            service.download_and_apply_with(|state| {
                                let _ = state_tx.send(UpdateWorkerSnapshot {
                                    state: state.clone(),
                                    in_place_supported,
                                    ready_to_exit: false,
                                });
                            });
                            if matches!(service.state(), UpdateState::Applying { .. }) {
                                let _ = state_tx.send(UpdateWorkerSnapshot {
                                    state: service.state().clone(),
                                    in_place_supported,
                                    ready_to_exit: true,
                                });
                            }
                        }
                        UpdateWorkerCommand::Shutdown => break,
                    }
                }
            });
        spawned.ok().map(|_handle| Self {
            cmd_tx,
            state_rx,
            in_place_supported,
        })
    }

    fn request_shutdown(&self) {
        let _ = self.cmd_tx.send(UpdateWorkerCommand::Shutdown);
    }
}

fn is_update_state_busy(state: &UpdateState) -> bool {
    matches!(
        state,
        UpdateState::Checking
            | UpdateState::Downloading { .. }
            | UpdateState::Verifying { .. }
            | UpdateState::Applying { .. }
    )
}

/// 拥有后台 worker 与只读投影的异步常驻宿主
///
/// 宿主线程只负责非阻塞消息转发、纯界面状态更新与必须留在主线程的前台窗口调用
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct AsyncResidentHost {
    /// 独占历史权威状态的 actor 线程句柄，关闭回收时取出
    actor: Option<CaptureStorageActor>,
    /// 串行剪贴板读写 worker 句柄，关闭回收时取出
    clipboard_worker: Option<ClipboardIoWorker>,
    /// 可选自动粘贴效果线程句柄
    effect_worker: Option<PasteEffectWorker>,
    /// 宿主线程持有的前台窗口端口
    foreground: Box<dyn ForegroundWindowPort>,
    /// 与界面共享的缩略图缓存
    thumbnail_cache: ThumbnailCache,
    /// 与剪贴板 worker 共享的暂停门
    pause_gate: ClipboardPauseGate,
    /// 界面只读投影
    projection: ShellProjection,
    /// 可选设置文件存储
    settings_store: Option<SettingsStore>,
    /// 当前内存中的完整应用设置
    settings: AppSettings,
    /// 可选线程亲和全局快捷键端口
    hotkey: Option<Box<dyn GlobalHotkeyPort>>,
    /// 当前已成功注册的全局快捷键
    registered_hotkey: Option<String>,
    /// 可选平台能力端口
    capabilities: Option<Box<dyn CapabilitiesPort>>,
    /// 自上次取走以来产生的界面事件
    ui_events: Vec<UiEvent>,
    /// 下一次 actor 命令使用的单调请求标识
    next_request_id: u64,
    /// 下一次搜索使用的单调查询标识
    next_query_id: u64,
    /// 当前已经发出的搜索
    in_flight_search: Option<InFlightSearch>,
    /// 等待发出的最新搜索
    pending_search: Option<SearchSpec>,
    /// 最近一次发出的详情请求
    latest_detail_request: Option<DetailRequest>,
    /// 宿主线程正在等待完成的前台恢复
    pending_foreground_restore: Option<PendingForegroundRestore>,
    /// 等待确认的清空全部请求标识
    pending_confirm_clear_request_id: Option<u64>,
    /// 已提交但尚未收到输出的清空全部确认请求标识
    pending_request_clear_all_id: Option<u64>,
    /// 已提交但尚未收到输出的添加忽略来源应用请求标识
    pending_add_ignored_source_app_request_id: Option<u64>,
    /// 是否已经请求关闭
    shutdown_requested: bool,
    /// 关闭开始时执行一次的可选外部通知
    shutdown_hook: Option<Box<dyn FnOnce() + Send>>,
    /// 是否已经报告 actor 输出通道关闭
    actor_output_closed_reported: bool,
    /// 是否已经报告剪贴板事件通道关闭
    clipboard_event_closed_reported: bool,
    /// 是否已经报告自动粘贴结果通道关闭
    effect_result_closed_reported: bool,
    /// 是否仍有缩略图恢复工作
    thumbnail_recovery_pending: bool,
    /// 是否已有在途缩略图恢复命令
    thumbnail_recovery_in_flight: bool,
    /// 后台启动阶段产生的脱敏界面事件共享队列
    shared_events: Option<Arc<Mutex<Vec<UiEvent>>>>,
    /// 因 actor 捕获队列暂满而等待下一 tick 优先重试的单条剪贴板事件
    pending_clipboard_event: Option<Box<ClipboardWorkerEvent>>,
    /// 在线更新后台工作器（`None` 表示禁用更新）
    update_worker: Option<UpdateWorker>,
}

impl AsyncResidentHost {
    /// 使用已经启动的 worker 与初始投影创建异步宿主
    ///
    /// 调用方需要确保 actor 核心与剪贴板 worker 使用同一个暂停门，并与初始视图的暂停状态一致
    ///
    /// @param actor 捕获存储 actor 线程句柄
    /// @param clipboard_worker 串行剪贴板 worker 句柄
    /// @param effect_worker 可选自动粘贴效果线程句柄
    /// @param foreground 宿主线程前台窗口端口
    /// @param thumbnail_cache 共享缩略图缓存
    /// @param projection 初始只读界面投影
    /// @return 新的异步常驻宿主
    pub fn new(
        actor: CaptureStorageActor,
        clipboard_worker: ClipboardIoWorker,
        effect_worker: Option<PasteEffectWorker>,
        foreground: Box<dyn ForegroundWindowPort>,
        thumbnail_cache: ThumbnailCache,
        projection: ShellProjection,
    ) -> Self {
        let pause_gate = clipboard_worker.pause_gate();
        let view = projection.view();
        let settings = AppSettings {
            auto_paste_enabled: view.auto_paste_enabled,
            theme: settings_theme_mode(view.ui.theme_mode),
            locale: settings_locale(view.ui.locale),
            reduced_motion: view.ui.motion.reduced,
            hotkey: (!view.ui.registered_hotkey.trim().is_empty())
                .then(|| view.ui.registered_hotkey.trim().to_owned()),
            auto_check_updates: view.auto_check_updates,
        };
        let registered_hotkey = settings.hotkey.clone();
        Self {
            actor: Some(actor),
            clipboard_worker: Some(clipboard_worker),
            effect_worker,
            foreground,
            thumbnail_cache,
            pause_gate,
            projection,
            settings_store: None,
            settings,
            hotkey: None,
            registered_hotkey,
            capabilities: None,
            ui_events: Vec::new(),
            next_request_id: 0,
            next_query_id: 0,
            in_flight_search: None,
            pending_search: None,
            latest_detail_request: None,
            pending_foreground_restore: None,
            pending_confirm_clear_request_id: None,
            pending_request_clear_all_id: None,
            pending_add_ignored_source_app_request_id: None,
            shutdown_requested: false,
            shutdown_hook: None,
            actor_output_closed_reported: false,
            clipboard_event_closed_reported: false,
            effect_result_closed_reported: false,
            thumbnail_recovery_pending: false,
            thumbnail_recovery_in_flight: false,
            shared_events: None,
            pending_clipboard_event: None,
            update_worker: None,
        }
    }

    /// 注入在线更新端口并启动后台工作线程（原生入口中替换为真实 GitHub Releases 适配器）
    pub fn with_update_port<U>(mut self, port: U) -> Self
    where
        U: UpdatePort + 'static,
    {
        if let Some(previous) = self.update_worker.take() {
            previous.request_shutdown();
        }
        let worker = UpdateWorker::spawn(self.projection.view.current_version.clone(), port);
        self.projection.view.update_in_place_supported = worker
            .as_ref()
            .is_some_and(|handle| handle.in_place_supported);
        self.projection.view.update_state = UpdateState::Idle;
        self.update_worker = worker;
        self.projection.touch();
        self
    }

    /// 返回当前在线更新状态
    pub fn update_state(&self) -> &UpdateState {
        &self.projection.view.update_state
    }

    /// 仅当 `auto_check_updates` 为 `true` 时在启动阶段异步触发匿名只读更新检查
    pub fn maybe_check_updates_on_startup(&mut self) {
        if self.settings.auto_check_updates {
            self.trigger_update_check();
        }
    }

    /// 非阻塞触发一次更新检查
    fn trigger_update_check(&mut self) {
        if is_update_state_busy(&self.projection.view.update_state) {
            return;
        }
        let Some(worker) = self.update_worker.as_ref() else {
            self.projection.view.update_state = UpdateState::Failed {
                code: UpdateErrorCode::Disabled,
                release_url: None,
            };
            self.sync_update_status_text();
            return;
        };
        if worker.cmd_tx.send(UpdateWorkerCommand::Check).is_ok() {
            self.projection.view.update_state = UpdateState::Checking;
            self.projection.view.update_in_place_supported = worker.in_place_supported;
        } else {
            self.projection.view.update_state = UpdateState::Failed {
                code: UpdateErrorCode::Unknown,
                release_url: None,
            };
        }
        self.sync_update_status_text();
    }

    /// 非阻塞触发一次用户确认后的下载与更新
    fn trigger_download_and_update(&mut self) {
        if !matches!(self.projection.view.update_state, UpdateState::Available(_)) {
            return;
        }
        let Some(worker) = self.update_worker.as_ref() else {
            self.projection.view.update_state = UpdateState::Failed {
                code: UpdateErrorCode::Disabled,
                release_url: None,
            };
            self.sync_update_status_text();
            return;
        };
        if worker
            .cmd_tx
            .send(UpdateWorkerCommand::DownloadAndApply)
            .is_err()
        {
            self.projection.view.update_state = UpdateState::Failed {
                code: UpdateErrorCode::Unknown,
                release_url: None,
            };
            self.sync_update_status_text();
        }
    }

    /// 根据当前更新状态更新本地化状态消息并标记投影变更
    fn sync_update_status_text(&mut self) {
        self.projection.view.ui.status_message = Some(
            crate::Localizer::new(self.projection.view.ui.locale).update_status_text(
                &self.projection.view.update_state,
                self.projection.view.update_in_place_supported,
            ),
        );
        self.projection.touch();
    }

    /// 非阻塞排空后台更新工作器发回的中间进度与终态快照
    fn drain_update_worker_snapshots(&mut self, processed: &mut usize) {
        let mut snapshots = Vec::new();
        if let Some(worker) = self.update_worker.as_ref() {
            while let Ok(snapshot) = worker.state_rx.try_recv() {
                snapshots.push(snapshot);
            }
        }
        let mut should_exit = false;
        for snapshot in snapshots {
            self.projection.view.update_state = snapshot.state;
            self.projection.view.update_in_place_supported = snapshot.in_place_supported;
            self.sync_update_status_text();
            *processed += 1;
            if snapshot.ready_to_exit {
                should_exit = true;
            }
        }
        if should_exit
            && matches!(
                self.projection.view.update_state,
                UpdateState::Applying { .. }
            )
        {
            self.begin_graceful_exit();
        }
    }

    /// 注入后台组件共享的界面事件队列
    ///
    /// actor 线程在构建历史期间产生的恢复或降级提示会先写入该队列，再由宿主线程
    /// 在后续非阻塞 tick 中合并到投影，避免 UI 等待历史打开
    ///
    /// @param events 线程安全的待消费界面事件队列
    /// @return 使用指定共享队列的异步宿主
    pub fn with_shared_events(mut self, events: Arc<Mutex<Vec<UiEvent>>>) -> Self {
        self.shared_events = Some(events);
        self
    }

    /// 注入关闭开始时执行一次的外部通知
    ///
    /// 通知在后台 worker 收到关闭命令前同步调用，用于向共享平台资源发出无锁关闭信号
    ///
    /// @param hook 关闭开始时执行的回调
    /// @return 使用指定关闭通知的异步宿主
    pub fn with_shutdown_hook(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
        self.shutdown_hook = Some(Box::new(hook));
        self
    }

    /// 注入设置文件存储与当前设置快照
    ///
    /// 设置写入仍在宿主线程执行，文件很小且失败只产生脱敏错误事件，不改变已生效的内存值
    ///
    /// @param store 设置文件存储
    /// @param settings 当前内存设置
    /// @return 使用指定设置存储的异步宿主
    pub fn with_settings_store(mut self, store: SettingsStore, settings: AppSettings) -> Self {
        self.settings_store = Some(store);
        self.settings = settings;
        self
    }

    /// 注入线程亲和的全局快捷键端口与启动注册结果
    ///
    /// 端口由宿主线程独占，替换快捷键时沿用同步应用服务的注销、注册与失败恢复顺序
    ///
    /// @param hotkey 全局快捷键端口
    /// @param registered 启动阶段已经成功注册的快捷键
    /// @return 使用指定快捷键端口的异步宿主
    pub fn with_hotkey<H>(mut self, hotkey: H, registered: Option<String>) -> Self
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.hotkey = Some(Box::new(hotkey));
        self.projection.view.ui.registered_hotkey = registered.clone().unwrap_or_default();
        self.registered_hotkey = registered;
        self
    }

    /// 注入平台能力端口
    ///
    /// 能力快照在打开页面与更换快捷键后刷新，生产 macOS 端口自身使用后台缓存避免阻塞
    ///
    /// @param capabilities 平台能力端口
    /// @return 使用指定能力端口的异步宿主
    pub fn with_capabilities<C>(mut self, capabilities: C) -> Self
    where
        C: CapabilitiesPort + 'static,
    {
        self.capabilities = Some(Box::new(capabilities));
        self
    }

    /// 返回与采集线程共享的暂停门
    ///
    /// @return 可克隆的暂停门句柄
    pub fn pause_gate(&self) -> ClipboardPauseGate {
        self.pause_gate.clone()
    }

    /// 返回只读界面投影
    ///
    /// @return 当前投影引用
    pub fn projection(&self) -> &ShellProjection {
        &self.projection
    }

    /// 返回当前壳视图
    ///
    /// @return 面向 GPUI 视图层的状态
    pub fn view(&self) -> &ShellView {
        self.projection.view()
    }

    /// 在保持投影修订号更新的前提下修改纯 UI 状态
    ///
    /// @param update 修改 UI 状态的闭包
    /// @return 闭包返回值
    pub fn update_ui<R>(&mut self, update: impl FnOnce(&mut UiState) -> R) -> R {
        self.projection.update_ui(update)
    }

    /// 返回已经应用的历史修订号
    ///
    /// @return 当前历史修订号
    pub fn history_revision(&self) -> u64 {
        self.projection.history_revision()
    }

    /// 返回投影的可见变化修订号
    ///
    /// 原生宿主据此判断是否重建渲染快照，避免空闲轮询重复克隆全部状态
    ///
    /// @return 投影修订号
    pub fn projection_revision(&self) -> u64 {
        self.projection.projection_revision()
    }

    /// 取走自上次调用以来产生或被外部注入的界面事件
    ///
    /// 原生宿主用这些事件校准激活守卫，测试用它观察异步流程的最终结果
    ///
    /// @return 按产生顺序排列的界面事件
    pub fn take_ui_events(&mut self) -> Vec<UiEvent> {
        std::mem::take(&mut self.ui_events)
    }

    /// 应用一条外部注入的服务事件
    ///
    /// 启动提示等宿主已知错误通过此入口进入投影与事件日志，不伪造历史提交
    ///
    /// @param event 外部服务事件
    pub fn apply_service_event(&mut self, event: UiEvent) {
        self.record_ui_event(event);
    }

    /// 刷新平台能力投影
    ///
    /// 未注入能力端口时保持当前投影；生产 macOS 端口读取内存缓存并触发后台探测
    pub fn refresh_capabilities(&mut self) {
        let Some(capabilities) = self.capabilities.as_ref() else {
            return;
        };
        self.projection.view.capabilities = capabilities.snapshot();
        self.projection.touch();
    }

    /// 判断是否仍有缩略图恢复工作
    ///
    /// @return 仍有待推进任务或已有恢复命令在途时返回 `true`
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        self.thumbnail_recovery_pending || self.thumbnail_recovery_in_flight
    }

    /// 返回当前搜索查询标识
    ///
    /// @return 当前查询标识
    pub fn current_query_id(&self) -> Option<u64> {
        self.projection.current_query_id()
    }

    /// 返回最近一次已应用的搜索结果
    ///
    /// @return 已应用的搜索页投影
    pub fn applied_search(&self) -> Option<&AppliedSearchProjection> {
        self.projection.applied_search()
    }

    /// 返回当前可渲染的缩略图产物
    ///
    /// @return 按历史条目标识索引的缩略图快照
    pub fn thumbnail_artifacts(&self) -> HashMap<i64, ThumbnailArtifact> {
        self.projection.thumbnail_artifacts(&self.thumbnail_cache)
    }

    /// 返回共享缩略图缓存的修订号
    ///
    /// @return 缩略图缓存修订号
    pub fn thumbnail_revision(&self) -> u64 {
        self.thumbnail_cache.revision()
    }

    /// 返回当前 Library 焦点条目的内容表示
    ///
    /// 该入口只读取投影缓存，不访问历史存储
    ///
    /// @return 焦点条目的内容表示集合
    pub fn library_preview_representations(&self) -> Option<ClipboardRepresentations> {
        self.projection.library_preview_representations().cloned()
    }

    /// 返回当前挂起选择投影
    ///
    /// @return 挂起选择投影
    pub fn pending_selection(&self) -> Option<&PendingSelectionProjection> {
        self.projection.pending_selection()
    }

    /// 判断是否存在挂起选择
    ///
    /// @return 存在挂起选择时返回 `true`
    pub fn has_pending_selection(&self) -> bool {
        self.projection.has_pending_selection()
    }

    /// 返回当前挂起选择的条目标识
    ///
    /// @return 挂起选择条目标识
    pub fn pending_selection_id(&self) -> Option<i64> {
        self.projection.pending_selection_id()
    }

    /// 判断是否存在等待宿主线程完成的前台恢复
    ///
    /// @return 存在挂起前台恢复时返回 `true`
    pub fn has_pending_foreground_restore(&self) -> bool {
        self.projection.has_pending_foreground_restore()
            || self.pending_foreground_restore.is_some()
    }

    /// 返回挂起前台恢复对应的选择代次
    ///
    /// @return 挂起恢复对应的代次
    pub fn pending_foreground_restore_generation(&self) -> Option<u64> {
        if !self.has_pending_foreground_restore() {
            return None;
        }
        self.projection
            .pending_selection()
            .and_then(|selection| selection.generation)
    }

    /// 消费一次原生窗口唤醒请求
    ///
    /// @return 自上次消费以来是否需要重新激活窗口
    pub fn take_host_wake_request(&mut self) -> bool {
        self.projection.take_host_wake_request()
    }

    /// 更新系统明暗配色投影
    ///
    /// @param scheme 宿主窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.projection.set_system_scheme(scheme);
    }

    /// 非阻塞地处理一次壳输入
    ///
    /// @param input 全局快捷键、键盘、鼠标或文本输入
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 通道关闭或内部命令入队失败时返回
    pub fn dispatch_input(&mut self, input: ShellInput) -> Result<(), PortError> {
        if !self.projection.view.running || self.shutdown_requested {
            return Ok(());
        }
        let result = match input {
            ShellInput::GlobalHotkey => self.request_open_quick_picker(),
            ShellInput::Escape => self.handle_escape_input(),
            ShellInput::ToggleQuickPickerLock => self.handle_toggle_picker_lock(),
            ShellInput::WindowDeactivated => self.handle_window_deactivated(),
            ShellInput::Key(key) => self.handle_picker_key(key),
            ShellInput::Pointer(pointer) => self.handle_picker_pointer(pointer),
            ShellInput::TextInput(text) => self.handle_text_input(text),
        };
        self.projection.touch();
        result
    }

    /// 非阻塞地处理一条托盘命令
    ///
    /// @param command 托盘菜单命令
    /// @return 命令成功入队或投影更新完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭或内部命令入队失败时返回
    pub fn dispatch_tray(&mut self, command: TrayCommand) -> Result<(), PortError> {
        if self.shutdown_requested {
            return Ok(());
        }
        let result = match command {
            TrayCommand::OpenHistory => self.request_open_quick_picker(),
            TrayCommand::OpenLibrary => self.request_open_library(),
            TrayCommand::PauseCapture => self.request_pause_capture(),
            TrayCommand::OpenSettings => self.request_open_settings(),
            TrayCommand::SetAutoPaste { enabled } => self.request_set_auto_paste(enabled),
            TrayCommand::SetTheme(mode) => {
                self.projection.set_theme_mode(mode);
                self.settings.theme = settings_theme_mode(mode);
                self.persist_settings();
                Ok(())
            }
            TrayCommand::SetLocale(locale) => {
                self.projection.set_locale(locale);
                self.settings.locale = settings_locale(locale);
                self.persist_settings();
                Ok(())
            }
            TrayCommand::SetReducedMotion { enabled } => {
                self.projection.set_reduced_motion(enabled);
                self.settings.reduced_motion = enabled;
                self.persist_settings();
                Ok(())
            }
            TrayCommand::BeginHotkeyInput => {
                let current = self
                    .registered_hotkey
                    .clone()
                    .unwrap_or_else(|| self.projection.view.ui.registered_hotkey.clone());
                self.projection.view.settings_visible = true;
                self.projection.view.ui.begin_hotkey_input(current);
                Ok(())
            }
            TrayCommand::ConfigureHotkey { shortcut } => self.configure_hotkey(shortcut),
            TrayCommand::BeginIgnoredSourceAppInput => {
                self.projection.view.settings_visible = true;
                self.projection.view.ui.begin_ignored_source_app_input();
                Ok(())
            }
            TrayCommand::SetSourceAppIgnored {
                process_name,
                ignored,
            } => {
                let request_id = self.allocate_request_id();
                if ignored {
                    self.pending_add_ignored_source_app_request_id = Some(request_id);
                }
                if let Err(error) = self.submit_command_with_id(
                    request_id,
                    CaptureStorageCommand::SetSourceAppIgnored {
                        process_name,
                        ignored,
                    },
                ) {
                    if ignored && self.pending_add_ignored_source_app_request_id == Some(request_id)
                    {
                        self.pending_add_ignored_source_app_request_id = None;
                    }
                    return Err(error);
                }
                Ok(())
            }
            TrayCommand::ClearHistory => {
                self.submit_command(CaptureStorageCommand::ClearHistory)?;
                Ok(())
            }
            TrayCommand::RequestClearAll => {
                let request_id = self.allocate_request_id();
                self.pending_request_clear_all_id = Some(request_id);
                if let Err(error) =
                    self.submit_command_with_id(request_id, CaptureStorageCommand::ClearAll)
                {
                    self.pending_request_clear_all_id = None;
                    return Err(error);
                }
                Ok(())
            }
            TrayCommand::ConfirmClearAll => {
                let request_id = self.allocate_request_id();
                self.pending_confirm_clear_request_id = Some(request_id);
                if let Err(error) =
                    self.submit_command_with_id(request_id, CaptureStorageCommand::ConfirmClearAll)
                {
                    self.pending_confirm_clear_request_id = None;
                    return Err(error);
                }
                Ok(())
            }
            TrayCommand::CancelClearAll => {
                self.submit_command(CaptureStorageCommand::CancelClearAll)?;
                Ok(())
            }
            TrayCommand::CheckForUpdates => {
                let open_result = self.request_open_settings();
                self.trigger_update_check();
                open_result?;
                Ok(())
            }
            TrayCommand::DownloadAndUpdate => {
                self.trigger_download_and_update();
                Ok(())
            }
            TrayCommand::SetAutoCheckUpdates { enabled } => {
                self.settings.auto_check_updates = enabled;
                self.projection.view.auto_check_updates = enabled;
                self.persist_settings();
                Ok(())
            }
            TrayCommand::Quit => {
                self.begin_graceful_exit();
                Ok(())
            }
        };
        self.projection.touch();
        result
    }

    /// 非阻塞地把剪贴板 worker 完成事件投递给 actor
    ///
    /// actor 捕获队列暂满时保留当前事件到单一挂起槽，不向界面报告瞬时队列满
    ///
    /// @param event 剪贴板轮询、写回或栅栏完成事件
    /// @return 事件成功入队或进入单一挂起槽时返回 `Ok(())`
    /// @throws PortError actor 通道关闭或已有挂起事件仍无法重试时返回
    pub fn dispatch_clipboard_event(
        &mut self,
        event: ClipboardWorkerEvent,
    ) -> Result<(), PortError> {
        if self.shutdown_requested {
            return Ok(());
        }
        if self.pending_clipboard_event.is_some() && !self.retry_pending_clipboard_event()? {
            return Err(PortError::new(
                CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL,
                "捕获输入暂存槽已被占用",
            ));
        }
        match self.try_submit_clipboard_event(event)? {
            None => Ok(()),
            Some(event) => {
                self.pending_clipboard_event = Some(Box::new(event));
                Ok(())
            }
        }
    }

    /// 请求打开 Quick Picker
    ///
    /// 打开前会在宿主线程取消旧选择并捕获当前前台窗口，随后立即更新纯 UI 状态并排队搜索
    ///
    /// @return 请求处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭时返回
    pub fn request_open_quick_picker(&mut self) -> Result<(), PortError> {
        if !self.projection.view.running || self.shutdown_requested {
            return Ok(());
        }
        if self.projection.view.quick_picker_visible
            && !self.projection.view.library_visible
            && !self.projection.view.settings_visible
            && self.projection.view.ui.picker.is_locked()
        {
            return Ok(());
        }
        self.cancel_selection_if_pending()?;
        self.cancel_clear_all_confirmation()?;
        self.capture_foreground_before_open();
        self.projection.view.quick_picker_visible = true;
        self.projection.view.settings_visible = false;
        self.projection.view.library_visible = false;
        self.projection.view.ui.open_picker();
        self.queue_search_replace(String::new(), 100);
        self.refresh_capabilities();
        self.projection.touch();
        Ok(())
    }

    /// 请求打开 Library 页面
    ///
    /// 打开前会在宿主线程取消旧选择并捕获当前前台窗口，随后立即更新纯 UI 状态并排队搜索
    ///
    /// @return 请求处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭时返回
    pub fn request_open_library(&mut self) -> Result<(), PortError> {
        if !self.projection.view.running || self.shutdown_requested {
            return Ok(());
        }
        self.cancel_selection_if_pending()?;
        self.cancel_clear_all_confirmation()?;
        self.capture_foreground_before_open();
        self.projection.view.library_visible = true;
        self.projection.view.quick_picker_visible = false;
        self.projection.view.settings_visible = false;
        self.projection.view.ui.set_picker_locked(false);
        self.projection.view.ui.reset_library_focus();
        self.projection.view.library.clear_selection();
        let text = self.projection.view.library.search_text.clone();
        self.queue_search_replace(text, u32::MAX);
        self.refresh_capabilities();
        self.projection.touch();
        Ok(())
    }

    /// 请求关闭 Quick Picker
    ///
    /// 界面立即隐藏、取消挂起选择并按平台能力恢复打开前的前台窗口
    ///
    /// @return 请求处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭时返回
    pub fn request_close_quick_picker(&mut self) -> Result<(), PortError> {
        if !self.projection.view.quick_picker_visible {
            return Ok(());
        }
        self.projection.view.quick_picker_visible = false;
        self.projection.view.ui.close_picker();
        let cancel_result = self.cancel_selection_if_pending();
        self.start_close_picker_restore();
        self.projection.touch();
        cancel_result
    }

    /// 请求关闭 Library 页面
    ///
    /// 界面立即隐藏、清空批量选择并取消挂起选择
    ///
    /// @return 请求处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭时返回
    pub fn request_close_library(&mut self) -> Result<(), PortError> {
        if !self.projection.view.library_visible {
            return Ok(());
        }
        self.cancel_clear_all_confirmation()?;
        self.projection.view.library_visible = false;
        self.projection.view.library.clear_selection();
        self.cancel_selection_if_pending()?;
        self.projection.touch();
        Ok(())
    }

    /// 请求 actor 执行一次自动保留维护
    ///
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 通道关闭时返回
    pub fn request_maintenance(&mut self) -> Result<(), PortError> {
        self.submit_command(CaptureStorageCommand::RunRetentionCleanup)
    }

    /// 非阻塞地处理当前已经到达的 worker、actor、效果与搜索工作
    ///
    /// @return 本次 tick 实际处理的消息与请求数量
    pub fn dispatch_pending(&mut self) -> usize {
        let mut processed = 0usize;
        self.drain_shared_events();
        self.drain_update_worker_snapshots(&mut processed);
        loop {
            let before = processed;
            self.drain_clipboard_worker_events(&mut processed);
            self.drain_effect_worker_results(&mut processed);
            self.drain_actor_outputs(&mut processed);
            if processed < ASYNC_HOST_MAX_PENDING_EVENTS {
                self.poll_pending_foreground_restore_once(&mut processed);
            }
            if processed < ASYNC_HOST_MAX_PENDING_EVENTS && !self.shutdown_requested {
                self.flush_pending_search(&mut processed);
            }
            if processed < ASYNC_HOST_MAX_PENDING_EVENTS && !self.shutdown_requested {
                self.ensure_library_detail_request(&mut processed);
            }
            if processed == before || processed >= ASYNC_HOST_MAX_PENDING_EVENTS {
                break;
            }
        }
        if processed < ASYNC_HOST_MAX_PENDING_EVENTS
            && !self.shutdown_requested
            && self.thumbnail_recovery_pending
            && !self.thumbnail_recovery_in_flight
            && self
                .submit_command(CaptureStorageCommand::AdvanceThumbnailRecovery)
                .is_ok()
        {
            self.thumbnail_recovery_in_flight = true;
            processed += 1;
        }
        processed
    }
    /// 把后台共享队列中的界面事件合并进当前投影
    ///
    /// 队列只在持有互斥锁期间取出并立即释放，随后在宿主线程逐条应用
    fn drain_shared_events(&mut self) {
        let events = match self.shared_events.as_ref() {
            Some(queue) => std::mem::take(
                &mut *queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ),
            None => return,
        };
        for event in events {
            self.record_ui_event(event);
        }
    }

    /// 返回当前挂起恢复的顶层主循环驱动请求
    ///
    /// 驱动句柄不借用异步宿主，原生宿主可在释放 GPUI 实体借用后独立运行平台主循环
    ///
    /// @return 存在挂起恢复及其驱动器时返回代次与驱动句柄
    pub fn foreground_restore_drive_request(&self) -> Option<(u64, ForegroundRestoreDriver)> {
        let pending = self.pending_foreground_restore.as_ref()?;
        pending
            .driver
            .clone()
            .map(|driver| (pending.generation, driver))
    }

    /// 记录顶层主循环驱动结果并推进或结束匹配的挂起恢复
    ///
    /// @param generation 驱动请求对应的挂起恢复代次
    /// @param result 顶层驱动结果
    /// @return 匹配当前挂起恢复并已处理结果时返回 `true`
    pub fn apply_foreground_restore_drive_result(
        &mut self,
        generation: u64,
        result: Result<(), PortError>,
    ) -> bool {
        let matches = self
            .pending_foreground_restore
            .as_ref()
            .is_some_and(|pending| pending.generation == generation);
        if !matches {
            return false;
        }
        match result {
            Ok(()) => {
                let mut processed = 0;
                self.poll_pending_foreground_restore_once(&mut processed);
                true
            }
            Err(error) => {
                let pending = self
                    .pending_foreground_restore
                    .take()
                    .expect("挂起恢复刚完成匹配检查");
                self.foreground.cancel_restore_previous();
                self.complete_foreground_restore(
                    pending.kind,
                    pending.request_id,
                    pending.generation,
                    Err(error),
                );
                true
            }
        }
    }

    /// 在宿主事件循环顶层驱动一次挂起前台恢复
    ///
    /// 只有平台端口提供独立主循环驱动器时才会驱动，并在同一回合轮询完成结果
    ///
    /// @return 实际执行了驱动或提交了失败结果时返回 `true`
    pub fn drive_pending_foreground_restore(&mut self) -> bool {
        let Some((generation, driver)) = self.foreground_restore_drive_request() else {
            return false;
        };
        let result = driver.drive();
        self.apply_foreground_restore_drive_result(generation, result)
    }

    /// 轮询一次宿主线程正在等待的前台恢复
    ///
    /// @return 本轮完成或失败并提交 actor 完成结果时返回 `true`
    pub fn poll_pending_foreground_restore(&mut self) -> bool {
        let mut processed = 0;
        self.poll_pending_foreground_restore_once(&mut processed);
        processed > 0
    }

    /// 清理瞬态会话状态并请求后台 actor 与 worker 优雅退出
    fn begin_graceful_exit(&mut self) {
        let _ = self.cancel_clear_all_confirmation();
        if self.projection.view.ui.picker.delete_undo_available {
            self.record_ui_event(UiEvent::DeleteUndoUnavailable);
        }
        self.projection.view.running = false;
        self.projection.view.quick_picker_visible = false;
        self.projection.view.settings_visible = false;
        self.projection.view.library_visible = false;
        self.projection.view.ui.set_picker_locked(false);
        self.request_shutdown();
    }

    /// 请求后台 actor 与 worker 进入关闭流程
    ///
    /// 该入口不等待线程退出，完整回收由后续监督线程负责
    pub fn request_shutdown(&mut self) {
        if self.shutdown_requested {
            return;
        }
        self.shutdown_requested = true;
        if let Some(hook) = self.shutdown_hook.take() {
            hook();
        }
        self.projection.view.running = false;
        self.thumbnail_recovery_pending = false;
        self.thumbnail_recovery_in_flight = false;
        self.pending_clipboard_event = None;
        self.pending_confirm_clear_request_id = None;
        self.pending_request_clear_all_id = None;
        self.pending_add_ignored_source_app_request_id = None;
        self.cancel_pending_foreground_restore();
        if let Some(actor) = self.actor.as_ref() {
            let _ = actor.request_shutdown();
        }
        if let Some(worker) = self.clipboard_worker.as_ref() {
            let _ = worker.request_shutdown();
        }
        if let Some(worker) = &self.effect_worker {
            let _ = worker.request_shutdown();
        }
        if let Some(worker) = &self.update_worker {
            worker.request_shutdown();
        }
    }

    /// 在有限时间内等待 actor、剪贴板 worker 与自动粘贴 worker 退出
    ///
    /// 等待在独立回收线程中执行，宿主线程最多阻塞到关闭时限；超时后尚未退出的
    /// 线程保持分离，避免 SQLite 或平台调用卡死退出流程
    fn shutdown_workers_bounded(&mut self) {
        self.pending_clipboard_event = None;
        let actor = self.actor.take();
        let clipboard_worker = self.clipboard_worker.take();
        let effect_worker = self.effect_worker.take();
        if actor.is_none() && clipboard_worker.is_none() && effect_worker.is_none() {
            return;
        }
        let (done_sender, done_receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("lumaclip-host-shutdown".into())
            .spawn(move || {
                if let Some(worker) = clipboard_worker {
                    let _ = worker.join();
                }
                if let Some(worker) = effect_worker {
                    let _ = worker.join();
                }
                if let Some(actor) = actor {
                    let _ = actor.join();
                }
                let _ = done_sender.send(());
            });
        if spawned.is_ok() {
            let _ = done_receiver.recv_timeout(ASYNC_HOST_SHUTDOWN_TIMEOUT);
        }
    }

    /// 把输入文本同步到界面草稿并排队最新搜索
    ///
    /// @param text 新的搜索文本
    /// @return 命令成功入队或纯 UI 状态更新时返回 `Ok(())`
    /// @throws PortError 搜索命令同步失败时返回
    fn handle_text_input(&mut self, text: String) -> Result<(), PortError> {
        if self.projection.view.ui.hotkey_input_active {
            self.projection.view.ui.hotkey_draft = text;
            return Ok(());
        }
        if self.projection.view.ui.ignored_source_app_input_active {
            self.projection.view.ui.ignored_source_app_draft = text;
            return Ok(());
        }
        self.projection.view.ui.set_search_text(text.clone());
        self.projection.view.library.set_search_text(text.clone());
        let limit = if self.projection.view.library_visible {
            u32::MAX
        } else {
            100
        };
        self.queue_search_replace(text, limit);
        Ok(())
    }

    /// 处理 Esc 输入
    ///
    /// @return 命令成功入队或纯 UI 状态更新时返回 `Ok(())`
    /// @throws PortError 取消挂起选择或提交关闭命令失败时返回
    fn handle_escape_input(&mut self) -> Result<(), PortError> {
        if self.projection.view.ui.hotkey_input_active {
            self.projection.view.ui.cancel_hotkey_input();
            return Ok(());
        }
        if self.projection.view.ui.ignored_source_app_input_active {
            self.projection.view.ui.cancel_ignored_source_app_input();
            return Ok(());
        }
        if self.projection.view.settings_visible {
            self.cancel_selection_if_pending()?;
            self.cancel_clear_all_confirmation()?;
            self.projection.view.settings_visible = false;
            return Ok(());
        }
        if self.projection.view.library_visible {
            if self.projection.view.library.clear_all_confirmation_pending
                || self.pending_request_clear_all_id.is_some()
            {
                self.cancel_clear_all_confirmation()?;
                return Ok(());
            }
            self.cancel_selection_if_pending()?;
            self.projection.view.library_visible = false;
            self.projection.view.library.clear_selection();
            self.cancel_clear_all_confirmation()?;
            return Ok(());
        }
        if !self.projection.view.quick_picker_visible {
            return Ok(());
        }
        self.request_close_quick_picker()
    }

    /// 处理 Quick Picker 锁定切换输入
    ///
    /// @return 纯 UI 状态更新完成时返回 `Ok(())`
    /// @throws PortError 执行选择器动作失败时返回
    fn handle_toggle_picker_lock(&mut self) -> Result<(), PortError> {
        if !self.projection.view.quick_picker_visible
            || self.projection.view.library_visible
            || self.projection.view.settings_visible
        {
            return Ok(());
        }
        let action = self.projection.view.ui.handle_key(KeyInput::ToggleLock);
        self.apply_picker_action(action)
    }

    /// 处理窗口失活输入
    ///
    /// @return 关闭请求成功入队或无需关闭时返回 `Ok(())`
    /// @throws PortError 提交关闭 Quick Picker 命令失败时返回
    fn handle_window_deactivated(&mut self) -> Result<(), PortError> {
        if !self.projection.view.quick_picker_visible
            || self.projection.view.library_visible
            || self.projection.view.settings_visible
            || self.projection.view.ui.picker.is_locked()
        {
            return Ok(());
        }
        self.request_close_quick_picker()
    }

    /// 处理设置页、Library 或 Quick Picker 的键盘输入
    ///
    /// @param key 键盘输入
    /// @return 输入处理完成时返回 `Ok(())`
    /// @throws PortError 设置页、Library 或选择器动作处理失败时返回
    fn handle_picker_key(&mut self, key: KeyInput) -> Result<(), PortError> {
        if self.projection.view.settings_visible {
            return self.handle_settings_key(key);
        }
        if self.projection.view.library_visible && self.handle_library_key(key)? {
            return Ok(());
        }
        let action = self.projection.view.ui.handle_key(key);
        self.apply_picker_action(action)
    }

    /// 处理设置页键盘导航与激活
    ///
    /// @param key 键盘输入
    /// @return 命令成功入队或导航完成时返回 `Ok(())`
    /// @throws PortError 设置命令提交失败时返回
    fn handle_settings_key(&mut self, key: KeyInput) -> Result<(), PortError> {
        if self.projection.view.ui.hotkey_input_active {
            return match key {
                KeyInput::Escape => {
                    self.projection.view.ui.cancel_hotkey_input();
                    Ok(())
                }
                KeyInput::Enter => {
                    let shortcut = self.projection.view.ui.hotkey_draft.clone();
                    self.dispatch_tray(TrayCommand::ConfigureHotkey { shortcut })
                }
                _ => Ok(()),
            };
        }
        if self.projection.view.ui.ignored_source_app_input_active {
            return match key {
                KeyInput::Escape => {
                    self.projection.view.ui.cancel_ignored_source_app_input();
                    Ok(())
                }
                KeyInput::Enter => {
                    let process_name = self.projection.view.ui.ignored_source_app_draft.clone();
                    self.dispatch_tray(TrayCommand::SetSourceAppIgnored {
                        process_name,
                        ignored: true,
                    })
                }
                _ => Ok(()),
            };
        }
        match key {
            KeyInput::ArrowDown | KeyInput::Tab => {
                self.projection
                    .view
                    .ui
                    .cycle_settings_focus(1, SETTINGS_ACTIONS.len());
                Ok(())
            }
            KeyInput::ArrowUp | KeyInput::ShiftTab => {
                self.projection
                    .view
                    .ui
                    .cycle_settings_focus(-1, SETTINGS_ACTIONS.len());
                Ok(())
            }
            KeyInput::Enter | KeyInput::Space => {
                let index = self
                    .projection
                    .view
                    .ui
                    .settings_focus_index
                    .min(SETTINGS_ACTIONS.len() - 1);
                let command = SETTINGS_ACTIONS[index].command(&self.projection.view);
                self.dispatch_tray(command)
            }
            KeyInput::Escape => self.handle_escape_input(),
            _ => Ok(()),
        }
    }

    /// 处理 Library 专属键盘动作
    ///
    /// @param key 键盘输入
    /// @return 已由 Library 消费时返回 `Ok(true)`，需要回落到通用选择器处理时返回 `Ok(false)`
    /// @throws PortError 执行 Library 动作或提交 actor 命令失败时返回
    fn handle_library_key(&mut self, key: KeyInput) -> Result<bool, PortError> {
        let current_focus = self.projection.view.ui.focus();
        let focused_index = match current_focus {
            FocusTarget::Result(index) => Some(index),
            FocusTarget::LibraryAction(action) => action.row_index(),
            _ => None,
        };
        let focused_id = focused_index
            .and_then(|index| self.projection.view.library.results.get(index))
            .map(|record| record.id);
        match key {
            KeyInput::Enter | KeyInput::ShiftEnter => {
                if let FocusTarget::LibraryAction(action) = current_focus {
                    self.activate_library_action(action)?;
                    return Ok(true);
                }
                let Some(id) = focused_id else {
                    return Ok(true);
                };
                let mode = if matches!(key, KeyInput::ShiftEnter) {
                    PasteMode::PlainText
                } else {
                    PasteMode::Default
                };
                self.submit_select(id, mode)?;
                Ok(true)
            }
            KeyInput::TogglePinned => {
                if let Some(id) = focused_id {
                    self.submit_command(CaptureStorageCommand::TogglePinned { id })?;
                }
                Ok(true)
            }
            KeyInput::Delete => {
                if self.projection.view.library.selected_ids.is_empty() {
                    if let Some(id) = focused_id {
                        self.submit_command(CaptureStorageCommand::Delete { id })?;
                    }
                } else {
                    let ids = self.projection.view.library.selected_ids.clone();
                    self.submit_command(CaptureStorageCommand::DeleteMany { ids })?;
                }
                Ok(true)
            }
            KeyInput::ArrowUp | KeyInput::ArrowDown
                if matches!(current_focus, FocusTarget::LibraryAction(_)) =>
            {
                let delta = if matches!(key, KeyInput::ArrowDown) {
                    1
                } else {
                    -1
                };
                self.projection
                    .view
                    .ui
                    .move_library_row_action(delta, self.projection.view.library.results.len());
                Ok(true)
            }
            KeyInput::UndoDelete => {
                let action = self.projection.view.ui.handle_key(KeyInput::UndoDelete);
                if matches!(action, PickerAction::UndoDelete) {
                    self.submit_command(CaptureStorageCommand::UndoDelete)?;
                }
                Ok(true)
            }
            KeyInput::Space | KeyInput::ShiftSpace => {
                if let FocusTarget::LibraryAction(action) = current_focus {
                    self.activate_library_action(action)?;
                } else if let Some(id) = focused_id {
                    self.projection.view.library.toggle_selected(id);
                }
                Ok(true)
            }
            KeyInput::Tab | KeyInput::ShiftTab => {
                self.projection.reconcile_library_focus();
                let delta = if matches!(key, KeyInput::Tab) { 1 } else { -1 };
                let result_count = self.projection.view.library.results.len();
                let undo_available = self.projection.view.ui.picker.delete_undo_available;
                let confirmation_pending =
                    self.projection.view.library.clear_all_confirmation_pending;
                self.projection.view.ui.cycle_library_focus(
                    delta,
                    result_count,
                    undo_available,
                    confirmation_pending,
                );
                Ok(true)
            }
            KeyInput::ToggleLock => Ok(true),
            KeyInput::Escape => {
                self.handle_escape_input()?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// 激活当前获得焦点的 Library 维护动作
    ///
    /// @param action 待激活动作
    /// @return 动作处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道关闭或内部命令入队失败时返回
    pub fn activate_library_action(
        &mut self,
        action: LibraryActionTarget,
    ) -> Result<(), PortError> {
        let result = match action {
            LibraryActionTarget::ToggleSelection { index } => {
                self.handle_picker_pointer(PointerInput::ToggleSelection { index })
            }
            LibraryActionTarget::TogglePinned { index } => {
                self.handle_picker_pointer(PointerInput::TogglePinned { index })
            }
            LibraryActionTarget::DeleteResult { index } => {
                self.handle_picker_pointer(PointerInput::DeleteResult { index })
            }
            LibraryActionTarget::IgnoreSource { index } => {
                self.handle_picker_pointer(PointerInput::IgnoreSource { index })
            }
            LibraryActionTarget::DeleteSelected => {
                self.handle_picker_pointer(PointerInput::DeleteSelected)
            }
            LibraryActionTarget::UndoDelete => self.handle_picker_pointer(PointerInput::UndoDelete),
            LibraryActionTarget::ClearHistory => self.dispatch_tray(TrayCommand::ClearHistory),
            LibraryActionTarget::ClearAll => self.dispatch_tray(TrayCommand::RequestClearAll),
            LibraryActionTarget::ConfirmClearAll => {
                self.dispatch_tray(TrayCommand::ConfirmClearAll)
            }
            LibraryActionTarget::CancelClearAll => self.dispatch_tray(TrayCommand::CancelClearAll),
            LibraryActionTarget::Close => self.handle_picker_pointer(PointerInput::CloseClicked),
        };
        self.projection.reconcile_library_focus();
        result
    }

    /// 处理设置页、Library 或 Quick Picker 的鼠标输入
    ///
    /// @param pointer 鼠标输入
    /// @return 输入处理完成时返回 `Ok(())`
    /// @throws PortError 执行选择器动作或提交 actor 命令失败时返回
    fn handle_picker_pointer(&mut self, pointer: PointerInput) -> Result<(), PortError> {
        if self.projection.view.library_visible {
            match pointer {
                PointerInput::SelectResult { index } => {
                    let Some(id) = self
                        .projection
                        .view
                        .library
                        .results
                        .get(index)
                        .map(|record| record.id)
                    else {
                        return Ok(());
                    };
                    return self.submit_select(id, PasteMode::Default);
                }
                PointerInput::TogglePinned { index } => {
                    let Some(id) = self
                        .projection
                        .view
                        .library
                        .results
                        .get(index)
                        .map(|record| record.id)
                    else {
                        return Ok(());
                    };
                    return self.submit_command(CaptureStorageCommand::TogglePinned { id });
                }
                PointerInput::DeleteResult { index } => {
                    let Some(id) = self
                        .projection
                        .view
                        .library
                        .results
                        .get(index)
                        .map(|record| record.id)
                    else {
                        return Ok(());
                    };
                    return self.submit_command(CaptureStorageCommand::Delete { id });
                }
                PointerInput::ToggleSelection { index } => {
                    if let Some(id) = self
                        .projection
                        .view
                        .library
                        .results
                        .get(index)
                        .map(|record| record.id)
                    {
                        self.projection.view.library.toggle_selected(id);
                    }
                    return Ok(());
                }
                PointerInput::DeleteSelected => {
                    let ids = self.projection.view.library.selected_ids.clone();
                    if ids.is_empty() {
                        return Ok(());
                    }
                    return self.submit_command(CaptureStorageCommand::DeleteMany { ids });
                }
                PointerInput::UndoDelete => {
                    if self.projection.view.ui.picker.delete_undo_available {
                        return self.submit_command(CaptureStorageCommand::UndoDelete);
                    }
                    return Ok(());
                }
                PointerInput::IgnoreSource { index } => {
                    let process_name = self
                        .projection
                        .view
                        .library
                        .results
                        .get(index)
                        .and_then(|record| record.source_app.as_ref())
                        .map(|source| source.process_name.clone());
                    let Some(process_name) = process_name else {
                        return Ok(());
                    };
                    return self.submit_command(CaptureStorageCommand::SetSourceAppIgnored {
                        process_name,
                        ignored: true,
                    });
                }
                PointerInput::SetLibraryKindFilter(kind) => {
                    self.projection.view.library.set_kind_filter(kind);
                    let text = self.projection.view.library.search_text.clone();
                    self.queue_search_replace(text, u32::MAX);
                    self.projection.touch();
                    return Ok(());
                }
                PointerInput::SetLibraryPinnedFilter(filter) => {
                    self.projection.view.library.set_pinned_filter(filter);
                    let text = self.projection.view.library.search_text.clone();
                    self.queue_search_replace(text, u32::MAX);
                    self.projection.touch();
                    return Ok(());
                }
                PointerInput::ResetLibraryFilters => {
                    self.projection.view.library.reset_filters();
                    self.projection.view.ui.set_search_text(String::new());
                    self.queue_search_replace(String::new(), u32::MAX);
                    self.projection.touch();
                    return Ok(());
                }
                PointerInput::CloseClicked => return self.request_close_library(),
                PointerInput::ToggleLock => return Ok(()),
                _ => {}
            }
        }
        let action = self.projection.view.ui.handle_pointer(pointer);
        self.apply_picker_action(action)
    }

    /// 执行交互状态层产生的选择器动作
    ///
    /// @param action 键盘或鼠标产生的动作
    /// @return 动作对应的异步命令成功入队时返回 `Ok(())`
    /// @throws PortError 选择或历史操作命令入队失败时返回
    fn apply_picker_action(&mut self, action: PickerAction) -> Result<(), PortError> {
        match action {
            PickerAction::Noop | PickerAction::FocusChanged(_) => Ok(()),
            PickerAction::ToggleLock { .. } => Ok(()),
            PickerAction::LoadMore { offset } => {
                self.queue_search_append(offset);
                Ok(())
            }
            PickerAction::Close => self.request_close_quick_picker(),
            PickerAction::Select { id, mode } => self.submit_select(id, mode),
            PickerAction::TogglePinned { id } => {
                self.submit_command(CaptureStorageCommand::TogglePinned { id })
            }
            PickerAction::Delete { id } => {
                self.submit_command(CaptureStorageCommand::Delete { id })
            }
            PickerAction::UndoDelete => self.submit_command(CaptureStorageCommand::UndoDelete),
        }
    }

    /// 提交一次选择命令并建立本地挂起投影
    ///
    /// @param id 被选择的条目标识
    /// @param mode 剪贴板写回模式
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 命令入队失败时返回
    fn submit_select(&mut self, id: i64, mode: PasteMode) -> Result<(), PortError> {
        let request_id = self.allocate_request_id();
        self.projection
            .set_pending_selection(PendingSelectionProjection {
                request_id,
                id,
                generation: None,
                stage: SelectionStageProjection::AwaitingWriteback,
                writeback_confirmed: false,
            });
        if let Err(error) =
            self.submit_command_with_id(request_id, CaptureStorageCommand::Select { id, mode })
        {
            self.projection.clear_pending_selection_request(request_id);
            return Err(error);
        }
        Ok(())
    }

    /// 提交暂停或恢复采集命令并立即推进共享暂停门
    ///
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 命令入队失败时返回
    fn request_pause_capture(&mut self) -> Result<(), PortError> {
        let paused = !self.projection.view.capture_paused;
        let previous_gate_paused = self.pause_gate.snapshot().is_paused();
        self.pause_gate.set_paused(paused);
        let request_id = self.allocate_request_id();
        self.projection
            .set_pending_pause_request_id(Some(request_id));
        if let Err(error) =
            self.submit_command_with_id(request_id, CaptureStorageCommand::PauseCapture { paused })
        {
            self.projection.set_pending_pause_request_id(None);
            self.pause_gate.set_paused(previous_gate_paused);
            return Err(error);
        }
        Ok(())
    }

    /// 更新自动粘贴开关并通知 actor
    ///
    /// @param enabled 是否启用自动粘贴
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError 取消挂起选择或提交命令失败时返回
    fn request_set_auto_paste(&mut self, enabled: bool) -> Result<(), PortError> {
        self.projection.view.auto_paste_enabled = enabled;
        self.settings.auto_paste_enabled = enabled;
        if !enabled && self.projection.has_pending_selection() {
            self.cancel_selection_if_pending()?;
        }
        self.submit_command(CaptureStorageCommand::SetAutoPasteEnabled { enabled })?;
        self.persist_settings();
        Ok(())
    }

    /// 替换全局快捷键并按同步语义处理持久化与回滚
    ///
    /// @param shortcut 用户输入的快捷键描述
    /// @return 命令处理完成时返回 `Ok(())`
    /// @throws PortError actor 通道不可用时返回
    fn configure_hotkey(&mut self, shortcut: String) -> Result<(), PortError> {
        let shortcut = shortcut.trim();
        if self.hotkey.is_none() {
            self.record_ui_event(UiEvent::Error {
                code: ErrorCode::HotkeyUnavailable,
            });
            self.sync_registered_hotkey_projection();
            self.refresh_capabilities();
            return Ok(());
        }
        if shortcut.is_empty() {
            self.record_ui_event(UiEvent::Error {
                code: ErrorCode::HotkeyInvalid,
            });
            self.sync_registered_hotkey_projection();
            self.refresh_capabilities();
            return Ok(());
        }
        if self.registered_hotkey.as_deref() == Some(shortcut) {
            self.settings.hotkey = Some(shortcut.to_owned());
            let persisted = self.persist_settings();
            self.finish_hotkey_input_after_persist(shortcut, persisted);
            self.sync_registered_hotkey_projection();
            self.refresh_capabilities();
            return Ok(());
        }
        let previous = self.registered_hotkey.clone();
        /// 全局快捷键替换过程中一次注册或注销尝试的结果
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-29
        enum HotkeyOutcome {
            /// 注销旧快捷键失败
            UnregisterFailed(PortError),
            /// 新快捷键注册成功
            Registered,
            /// 新快捷键注册失败及旧快捷键是否已恢复
            RegisterFailed { error: PortError, restored: bool },
        }
        let outcome = {
            let hotkey = self.hotkey.as_mut().expect("快捷键端口存在性已在上方确认");
            if previous.is_some() {
                if let Err(error) = hotkey.unregister() {
                    HotkeyOutcome::UnregisterFailed(error)
                } else {
                    match hotkey.register(shortcut) {
                        Ok(()) => HotkeyOutcome::Registered,
                        Err(error) => {
                            let restored = previous
                                .as_ref()
                                .is_none_or(|previous| hotkey.register(previous).is_ok());
                            HotkeyOutcome::RegisterFailed { error, restored }
                        }
                    }
                }
            } else {
                match hotkey.register(shortcut) {
                    Ok(()) => HotkeyOutcome::Registered,
                    Err(error) => HotkeyOutcome::RegisterFailed {
                        error,
                        restored: false,
                    },
                }
            }
        };
        match outcome {
            HotkeyOutcome::UnregisterFailed(error) => {
                self.record_ui_event(UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                });
            }
            HotkeyOutcome::Registered => {
                self.registered_hotkey = Some(shortcut.to_owned());
                self.settings.hotkey = Some(shortcut.to_owned());
                let persisted = self.persist_settings();
                self.finish_hotkey_input_after_persist(shortcut, persisted);
            }
            HotkeyOutcome::RegisterFailed { error, restored } => {
                self.registered_hotkey = if restored { previous } else { None };
                self.record_ui_event(UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                });
            }
        }
        self.sync_registered_hotkey_projection();
        self.refresh_capabilities();
        Ok(())
    }

    /// 将内部实际注册的快捷键同步到界面投影
    fn sync_registered_hotkey_projection(&mut self) {
        self.projection.view.ui.registered_hotkey =
            self.registered_hotkey.clone().unwrap_or_default();
    }

    /// 完成快捷键录入并在持久化失败时保留错误提示
    ///
    /// 注册成功但设置文件写入失败时仍结束录入并显示新快捷键，同时保留先前的脱敏错误状态
    ///
    /// @param shortcut 已成功注册的快捷键描述
    /// @param persisted 设置是否已成功写入
    fn finish_hotkey_input_after_persist(&mut self, shortcut: &str, persisted: bool) {
        if persisted {
            self.projection.view.ui.finish_hotkey_input(shortcut);
        } else {
            self.projection.view.ui.registered_hotkey = shortcut.to_owned();
            self.projection.view.ui.hotkey_input_active = false;
            self.projection.view.ui.hotkey_draft.clear();
        }
    }

    /// 将当前内存设置写入已注入的存储并投影脱敏失败事件
    ///
    /// @return 写入成功或未注入存储时返回 `true`，写入失败时返回 `false`
    fn persist_settings(&mut self) -> bool {
        let Some(store) = self.settings_store.clone() else {
            return true;
        };
        if store.save(&self.settings).is_err() {
            self.record_ui_event(UiEvent::Error {
                code: ErrorCode::SettingsWriteFailed,
            });
            false
        } else {
            true
        }
    }

    /// 应用并记录一条界面事件
    ///
    /// @param event 需要进入投影与事件队列的事件
    fn record_ui_event(&mut self, event: UiEvent) {
        self.projection.apply_events(std::slice::from_ref(&event));
        self.ui_events.push(event);
    }

    /// 切换到设置页
    ///
    /// @return 命令成功入队或界面切换完成时返回 `Ok(())`
    /// @throws PortError 取消挂起操作或提交 actor 命令失败时返回
    fn request_open_settings(&mut self) -> Result<(), PortError> {
        self.cancel_selection_if_pending()?;
        self.cancel_clear_all_confirmation()?;
        self.projection.view.settings_visible = true;
        self.projection.view.quick_picker_visible = false;
        self.projection.view.library_visible = false;
        self.projection.view.ui.set_picker_locked(false);
        if matches!(self.projection.view.ui.focus(), FocusTarget::Lock) {
            self.projection.view.ui.picker.focused = FocusTarget::Search;
        }
        self.projection.view.ui.settings_focus_index = 0;
        self.refresh_capabilities();
        Ok(())
    }

    /// 取消等待确认的清空全部历史并立即清理界面状态
    ///
    /// @return 取消命令成功入队或无需取消时返回 `Ok(())`
    /// @throws PortError actor 通道关闭或内部命令入队失败时返回
    fn cancel_clear_all_confirmation(&mut self) -> Result<(), PortError> {
        let confirmation_pending = self.projection.view.library.clear_all_confirmation_pending
            || self.pending_request_clear_all_id.is_some();
        self.projection.view.library.clear_all_confirmation_pending = false;
        self.pending_request_clear_all_id = None;
        self.pending_confirm_clear_request_id = None;
        self.projection.reconcile_library_focus();
        if confirmation_pending {
            self.submit_command(CaptureStorageCommand::CancelClearAll)?;
        }
        Ok(())
    }

    /// 在打开表面前捕获当前前台窗口
    fn capture_foreground_before_open(&mut self) {
        if let Err(_error) = self.foreground.capture_current() {
            self.record_ui_event(UiEvent::Error {
                code: ErrorCode::ForegroundCaptureFailed,
            });
        }
    }

    /// 取消挂起选择与宿主线程前台恢复
    ///
    /// @return 取消命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 命令入队失败时返回
    fn cancel_selection_if_pending(&mut self) -> Result<(), PortError> {
        let had_pending = self.projection.has_pending_selection();
        self.cancel_pending_foreground_restore();
        if had_pending {
            self.submit_command(CaptureStorageCommand::CancelSelection)?;
        }
        Ok(())
    }

    /// 取消宿主线程当前等待的前台恢复
    fn cancel_pending_foreground_restore(&mut self) {
        if self.pending_foreground_restore.take().is_some() {
            self.foreground.cancel_restore_previous();
        }
    }

    /// 按代次取消宿主线程挂起的前台恢复
    ///
    /// @param generation 被取消的选择代次
    fn cancel_pending_foreground_restore_for_generation(&mut self, generation: u64) {
        let matches = self
            .pending_foreground_restore
            .as_ref()
            .is_some_and(|pending| {
                pending.kind == PendingForegroundRestoreKind::Selection
                    && pending.generation <= generation
            });
        if matches {
            self.cancel_pending_foreground_restore();
        }
    }

    /// 分配一个单调 actor 请求标识
    ///
    /// @return 新的请求标识
    fn allocate_request_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == 0 {
            self.next_request_id = 1;
        }
        self.next_request_id
    }

    /// 分配一个单调搜索查询标识
    ///
    /// @return 新的查询标识
    fn allocate_query_id(&mut self) -> u64 {
        self.next_query_id = self.next_query_id.wrapping_add(1);
        if self.next_query_id == 0 {
            self.next_query_id = 1;
        }
        self.next_query_id
    }

    /// 使用新请求标识提交 actor 命令
    ///
    /// @param command 待执行命令
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 命令入队失败时返回
    fn submit_command(&mut self, command: CaptureStorageCommand) -> Result<(), PortError> {
        let request_id = self.allocate_request_id();
        self.submit_command_with_id(request_id, command)
    }

    /// 使用指定请求标识提交 actor 命令
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param command 待执行命令
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws PortError actor 命令入队失败时返回
    fn submit_command_with_id(
        &mut self,
        request_id: u64,
        command: CaptureStorageCommand,
    ) -> Result<(), PortError> {
        self.submit_actor_input(CaptureStorageInput::Command {
            request_id,
            command,
        })
    }

    /// 向 actor 输入邮箱提交一条输入
    ///
    /// @param input 待提交输入
    /// @return 输入成功入队时返回 `Ok(())`
    /// @throws PortError actor 输入通道关闭或提交失败时返回
    fn submit_actor_input(&mut self, input: CaptureStorageInput) -> Result<(), PortError> {
        let result = match self.actor.as_ref() {
            Some(actor) => actor
                .submit(input)
                .map_err(|error| PortError::new(error.code, error.message)),
            None => Err(PortError::new(
                CAPTURE_STORAGE_ACTOR_ERROR_INPUT_CHANNEL_CLOSED,
                "捕获存储 actor 输入通道已关闭",
            )),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                self.report_error(error.clone());
                Err(error)
            }
        }
    }

    /// 尝试把一条剪贴板事件提交给 actor，并在捕获队列满时归还事件
    ///
    /// @param event 待提交的剪贴板 worker 事件
    /// @return 成功入队时返回 `Ok(None)`，捕获队列满时返回 `Ok(Some(event))`
    /// @throws PortError actor 输入通道关闭时返回
    fn try_submit_clipboard_event(
        &mut self,
        event: ClipboardWorkerEvent,
    ) -> Result<Option<ClipboardWorkerEvent>, PortError> {
        let submission = match self.actor.as_ref() {
            Some(actor) => actor.try_submit(CaptureStorageInput::Clipboard(event)),
            None => {
                let error = PortError::new(
                    CAPTURE_STORAGE_ACTOR_ERROR_INPUT_CHANNEL_CLOSED,
                    "捕获存储 actor 输入通道已关闭",
                );
                self.report_error(error.clone());
                return Err(error);
            }
        };
        match submission {
            Ok(()) => Ok(None),
            Err(CaptureStorageActorSubmitError::QueueFull { error, input }) => {
                if let CaptureStorageInput::Clipboard(event) = *input {
                    Ok(Some(event))
                } else {
                    let error = PortError::new(error.code, error.message);
                    self.report_error(error.clone());
                    Err(error)
                }
            }
            Err(CaptureStorageActorSubmitError::Closed(error)) => {
                let error = PortError::new(error.code, error.message);
                self.report_error(error.clone());
                Err(error)
            }
        }
    }

    /// 优先重试挂起槽中的剪贴板事件
    ///
    /// @return 挂起槽已清空时返回 `Ok(true)`，仍因队列满保留时返回 `Ok(false)`
    /// @throws PortError actor 输入通道关闭时返回
    fn retry_pending_clipboard_event(&mut self) -> Result<bool, PortError> {
        let Some(event) = self.pending_clipboard_event.take() else {
            return Ok(true);
        };
        match self.try_submit_clipboard_event(*event)? {
            None => Ok(true),
            Some(event) => {
                self.pending_clipboard_event = Some(Box::new(event));
                Ok(false)
            }
        }
    }

    /// 把内部错误投影到界面状态
    ///
    /// @param error 需要展示的稳定错误
    fn report_error(&mut self, error: PortError) {
        self.record_ui_event(UiEvent::Error {
            code: ErrorCode::from_code(&error.code),
        });
    }

    /// 排队一次替换当前结果的搜索
    ///
    /// @param text 搜索文本
    /// @param limit 单页上限
    fn queue_search_replace(&mut self, text: String, limit: u32) {
        if self.shutdown_requested {
            return;
        }
        let query_id = self.allocate_query_id();
        self.projection.set_active_query_id(query_id);
        let (kind, pinned_filter) = if self.projection.view.library_visible {
            (
                self.projection.view.library.kind_filter,
                self.projection.view.library.pinned_filter,
            )
        } else {
            (None, PinnedFilter::All)
        };
        self.pending_search = Some(SearchSpec {
            query_id,
            query: SearchQuery {
                text,
                offset: 0,
                limit,
                kind,
                pinned_filter,
            },
            mode: SearchExecutionMode::Replace,
        });
    }

    /// 排队一次追加当前页的搜索
    ///
    /// @param offset 下一页偏移
    fn queue_search_append(&mut self, offset: u32) {
        if self.shutdown_requested {
            return;
        }
        let query_id = match self.projection.current_query_id() {
            Some(query_id) => query_id,
            None => {
                let query_id = self.allocate_query_id();
                self.projection.set_active_query_id(query_id);
                query_id
            }
        };
        self.pending_search = Some(SearchSpec {
            query_id,
            query: SearchQuery {
                text: self.projection.view.ui.picker.search_text.clone(),
                offset,
                limit: 100,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            mode: SearchExecutionMode::Append,
        });
    }

    /// 按当前可见表面和搜索草稿排队刷新搜索
    fn queue_current_search_refresh(&mut self) {
        if self.shutdown_requested {
            return;
        }
        let (text, limit) = if self.projection.view.library_visible {
            (self.projection.view.library.search_text.clone(), u32::MAX)
        } else if self.projection.view.quick_picker_visible {
            let loaded = self.projection.view.ui.picker.results.len().max(100);
            let limit = loaded.min(u32::MAX as usize) as u32;
            (self.projection.view.ui.picker.search_text.clone(), limit)
        } else {
            return;
        };
        self.queue_search_replace(text, limit);
    }

    /// 在没有在途搜索时把待发搜索提交给 actor
    ///
    /// @param processed 当前 tick 已处理数量
    fn flush_pending_search(&mut self, processed: &mut usize) {
        if self.in_flight_search.is_some() {
            return;
        }
        let Some(spec) = self.pending_search.take() else {
            return;
        };
        let request_id = self.allocate_request_id();
        let query = spec.query.clone();
        let query_id = spec.query_id;
        let result = self.submit_command_with_id(
            request_id,
            CaptureStorageCommand::Search { query_id, query },
        );
        *processed += 1;
        if result.is_ok() {
            self.in_flight_search = Some(InFlightSearch { request_id, spec });
        }
    }

    /// 处理 actor 返回的搜索响应
    ///
    /// @param request_id 命令请求标识
    /// @param query_id 查询标识
    /// @param revision 结果对应的历史修订号
    /// @param result 搜索结果页或稳定错误
    fn handle_search_result(
        &mut self,
        request_id: u64,
        query_id: u64,
        revision: u64,
        result: Result<SearchPage, PortError>,
    ) {
        let Some(in_flight) = self.in_flight_search.take() else {
            return;
        };
        if in_flight.request_id != request_id {
            self.in_flight_search = Some(in_flight);
            return;
        }
        let spec = in_flight.spec;
        let query_matches =
            self.projection.current_query_id() == Some(query_id) && spec.query_id == query_id;
        let revision_matches = revision == self.projection.history_revision();
        let append_base_matches = spec.mode != SearchExecutionMode::Append
            || self.projection.applied_search().is_some_and(|applied| {
                applied.query_id == query_id && applied.revision == revision
            });
        if query_matches && revision_matches && append_base_matches {
            match result {
                Ok(page) => {
                    let removed_keys = self.projection.apply_search_page(
                        query_id,
                        revision,
                        spec.query,
                        spec.mode == SearchExecutionMode::Append,
                        page,
                    );
                    self.remove_thumbnail_cache_keys(&removed_keys);
                }
                Err(error) => self.report_error(error),
            }
        } else if query_matches && !revision_matches {
            let text = spec.query.text;
            let limit = if spec.mode == SearchExecutionMode::Append {
                let loaded = self.projection.view.ui.picker.results.len().max(100);
                loaded.min(u32::MAX as usize) as u32
            } else {
                spec.query.limit
            };
            self.queue_search_replace(text, limit);
        }
    }

    /// 处理 actor 返回的记录详情
    ///
    /// @param request_id 详情请求标识
    /// @param id 条目标识
    /// @param revision 读取详情时的历史修订号
    /// @param result 详情或稳定错误
    fn handle_record_details(
        &mut self,
        request_id: u64,
        id: i64,
        revision: u64,
        result: Result<Option<RecordDetails>, PortError>,
    ) {
        let Some(latest) = self.latest_detail_request else {
            return;
        };
        if latest.request_id != request_id {
            return;
        }
        self.latest_detail_request = None;
        let focused = focused_library_record_id(&self.projection.view);
        if latest.id != id
            || latest.revision != revision
            || revision != self.projection.history_revision()
            || focused != Some(id)
        {
            return;
        }
        match result {
            Ok(Some(details)) if details.record.id == id => {
                self.projection
                    .set_library_preview(LibraryPreviewProjection {
                        id,
                        revision,
                        representations: details.representations,
                    });
            }
            Ok(Some(_)) => {}
            Ok(None) => self.projection.clear_library_preview_if_matches(id),
            Err(error) => {
                self.projection.clear_library_preview_if_matches(id);
                self.report_error(error);
            }
        }
    }

    /// 在当前 Library 焦点变化或版本变化后确保存在最新详情请求
    ///
    /// @param processed 当前 tick 已处理数量
    fn ensure_library_detail_request(&mut self, processed: &mut usize) {
        if !self.projection.view.library_visible {
            self.latest_detail_request = None;
            return;
        }
        let focused = focused_library_record_id(&self.projection.view);
        self.projection
            .clear_library_preview_unless_focused(focused);
        let Some(id) = focused else {
            self.latest_detail_request = None;
            return;
        };
        let revision = self.projection.history_revision();
        if self
            .projection
            .library_preview()
            .is_some_and(|preview| preview.id == id && preview.revision == revision)
        {
            self.latest_detail_request = None;
            return;
        }
        if self
            .latest_detail_request
            .is_some_and(|request| request.id == id && request.revision == revision)
        {
            return;
        }
        let request_id = self.allocate_request_id();
        self.latest_detail_request = Some(DetailRequest {
            request_id,
            id,
            revision,
        });
        let result =
            self.submit_command_with_id(request_id, CaptureStorageCommand::GetRecordDetails { id });
        *processed += 1;
        if result.is_err() {
            self.latest_detail_request = None;
        }
    }

    /// 排空剪贴板 worker 完成事件并转交 actor
    ///
    /// 先重试单一挂起槽，只有重试成功后才继续按顺序拉取 worker 事件；actor 暂满时保留当前事件
    /// 并立即停止拉取，不向界面报告瞬时队列满
    ///
    /// @param processed 当前 tick 已处理数量
    fn drain_clipboard_worker_events(&mut self, processed: &mut usize) {
        if self.shutdown_requested {
            self.pending_clipboard_event = None;
            return;
        }
        if self.pending_clipboard_event.is_some() {
            match self.retry_pending_clipboard_event() {
                Ok(true) => *processed += 1,
                Ok(false) => return,
                Err(_) => {
                    *processed += 1;
                    return;
                }
            }
        }
        while *processed < ASYNC_HOST_MAX_PENDING_EVENTS {
            let received = match self.clipboard_worker.as_ref() {
                Some(worker) => worker.try_recv_event(),
                None => break,
            };
            let next = match received {
                Ok(event) => event,
                Err(error) => {
                    if !self.clipboard_event_closed_reported && !self.shutdown_requested {
                        self.clipboard_event_closed_reported = true;
                        self.report_error(PortError::new(error.code, error.message));
                        *processed += 1;
                    }
                    break;
                }
            };
            let Some(event) = next else {
                break;
            };
            match self.try_submit_clipboard_event(event) {
                Ok(None) => *processed += 1,
                Ok(Some(event)) => {
                    self.pending_clipboard_event = Some(Box::new(event));
                    break;
                }
                Err(_) => {
                    *processed += 1;
                    break;
                }
            }
        }
    }

    /// 排空自动粘贴效果线程结果并转交 actor
    ///
    /// @param processed 当前 tick 已处理数量
    fn drain_effect_worker_results(&mut self, processed: &mut usize) {
        while *processed < ASYNC_HOST_MAX_PENDING_EVENTS {
            let next = match self.effect_worker.as_ref() {
                Some(worker) => match worker.try_recv_result() {
                    Ok(result) => result,
                    Err(error) => {
                        if !self.effect_result_closed_reported && !self.shutdown_requested {
                            self.effect_result_closed_reported = true;
                            self.report_error(PortError::new(error.code, error.message));
                            *processed += 1;
                        }
                        break;
                    }
                },
                None => break,
            };
            let Some(result) = next else {
                break;
            };
            *processed += 1;
            let completion = match result {
                PasteEffectResult::Succeeded {
                    request_id,
                    selection_generation,
                } => Some(CaptureEffectCompletion::AutoPaste {
                    request_id,
                    generation: selection_generation,
                    result: Ok(()),
                }),
                PasteEffectResult::Failed {
                    request_id,
                    selection_generation,
                    error,
                } => Some(CaptureEffectCompletion::AutoPaste {
                    request_id,
                    generation: selection_generation,
                    result: Err(error),
                }),
                PasteEffectResult::Cancelled { .. } => None,
                PasteEffectResult::Skipped {
                    request_id,
                    selection_generation,
                } => Some(CaptureEffectCompletion::AutoPaste {
                    request_id,
                    generation: selection_generation,
                    result: Err(PortError::new(
                        ASYNC_HOST_ERROR_AUTO_PASTE_UNAVAILABLE,
                        "自动粘贴请求未执行",
                    )),
                }),
            };
            if let Some(completion) = completion {
                if self
                    .submit_actor_input(CaptureStorageInput::Effect(completion))
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    /// 排空 actor 输出并执行转发、效果与投影更新
    ///
    /// @param processed 当前 tick 已处理数量
    fn drain_actor_outputs(&mut self, processed: &mut usize) {
        while *processed < ASYNC_HOST_MAX_PENDING_EVENTS {
            let received = match self.actor.as_ref() {
                Some(actor) => actor.try_recv_output(),
                None => break,
            };
            let next = match received {
                Ok(output) => output,
                Err(error) => {
                    if !self.actor_output_closed_reported && !self.shutdown_requested {
                        self.actor_output_closed_reported = true;
                        self.report_error(PortError::new(error.code, error.message));
                        *processed += 1;
                    }
                    break;
                }
            };
            let Some(output) = next else {
                break;
            };
            *processed += 1;
            self.handle_actor_output(output);
        }
    }

    /// 处理一条 actor 输出
    ///
    /// @param output actor 发布的稳定输出
    fn handle_actor_output(&mut self, output: CaptureStorageOutput) {
        match output {
            CaptureStorageOutput::Ready {
                revision,
                paused,
                auto_paste_enabled,
                ignored_source_apps,
            } => {
                self.projection.view.capture_paused = paused;
                self.projection.view.auto_paste_enabled = auto_paste_enabled;
                self.projection
                    .view
                    .ui
                    .set_ignored_source_apps(ignored_source_apps);
                self.projection.touch();
                self.pause_gate.set_paused(paused);
                self.sync_actor_revision(revision);
                if self
                    .submit_command(CaptureStorageCommand::ResumeThumbnailGeneration)
                    .is_ok()
                {
                    self.thumbnail_recovery_in_flight = true;
                }
            }
            CaptureStorageOutput::StartupFailed { error } => {
                self.report_error(error);
            }
            CaptureStorageOutput::Committed(batch) => self.handle_committed_batch(batch),
            CaptureStorageOutput::CommandEvents {
                request_id,
                revision,
                events,
            } => {
                let has_error = events
                    .iter()
                    .any(|event| matches!(event, UiEvent::Error { .. }));
                self.ui_events.extend(events.iter().cloned());
                let outcome = self.projection.apply_command_events(request_id, &events);
                if self.pending_request_clear_all_id == Some(request_id) {
                    self.pending_request_clear_all_id = None;
                }
                if self.pending_confirm_clear_request_id == Some(request_id) {
                    if !has_error {
                        self.projection.view.library.clear_all_confirmation_pending = false;
                    }
                    self.pending_confirm_clear_request_id = None;
                }
                if self.pending_add_ignored_source_app_request_id == Some(request_id) {
                    if !has_error {
                        self.projection.view.ui.finish_ignored_source_app_input();
                    }
                    self.pending_add_ignored_source_app_request_id = None;
                }
                let revision_advanced = self.projection.advance_history_revision(revision);
                if revision_advanced {
                    self.latest_detail_request = None;
                }
                if revision_advanced || outcome.search_refresh_required {
                    self.queue_current_search_refresh();
                }
            }
            CaptureStorageOutput::SearchResult {
                request_id,
                query_id,
                revision,
                result,
            } => self.handle_search_result(request_id, query_id, revision, result),
            CaptureStorageOutput::RecordDetails {
                request_id,
                id,
                revision,
                result,
            } => self.handle_record_details(request_id, id, revision, result),
            CaptureStorageOutput::StateChanged {
                request_id,
                paused,
                revision,
                event,
            } => {
                let applied = self
                    .projection
                    .apply_state_changed(request_id, paused, &event);
                if applied {
                    self.pause_gate.set_paused(paused);
                    self.ui_events.push(event);
                }
                self.sync_actor_revision(revision);
            }
            CaptureStorageOutput::Error {
                request_id,
                revision,
                error,
            } => {
                if request_id.is_some() && self.pending_request_clear_all_id == request_id {
                    self.pending_request_clear_all_id = None;
                }
                if request_id.is_some() && self.pending_confirm_clear_request_id == request_id {
                    self.pending_confirm_clear_request_id = None;
                }
                if request_id.is_some()
                    && self.pending_add_ignored_source_app_request_id == request_id
                {
                    self.pending_add_ignored_source_app_request_id = None;
                }
                self.report_error(error);
                self.sync_actor_revision(revision);
            }
            CaptureStorageOutput::ClipboardCommand(command) => {
                self.forward_clipboard_command(command);
            }
            CaptureStorageOutput::EffectRequest {
                request_id,
                generation,
                effect,
            } => self.handle_effect_request(request_id, generation, effect),
            CaptureStorageOutput::EffectCancel { generation } => {
                if let Some(worker) = &self.effect_worker {
                    let _ = worker.cancel_generation(generation);
                }
                self.cancel_pending_foreground_restore_for_generation(generation);
                self.projection
                    .clear_selection_generation_if_matches(generation);
            }
            CaptureStorageOutput::SelectionCancelled {
                request_id,
                generation,
                revision,
            } => {
                self.projection
                    .clear_selection_if_matches(request_id, generation);
                self.cancel_pending_foreground_restore_for_generation(generation);
                self.sync_actor_revision(revision);
            }
            CaptureStorageOutput::SelectionSettled {
                request_id,
                id,
                revision,
                events,
            } => {
                let was_library_visible = self.projection.view.library_visible;
                self.ui_events.extend(events.iter().cloned());
                let outcome = self
                    .projection
                    .apply_selection_settled(request_id, id, &events);
                if was_library_visible && !self.projection.view.library_visible {
                    let _ = self.cancel_clear_all_confirmation();
                }
                if self
                    .pending_foreground_restore
                    .as_ref()
                    .is_some_and(|pending| {
                        pending.kind == PendingForegroundRestoreKind::Selection
                            && pending.request_id == request_id
                    })
                {
                    self.cancel_pending_foreground_restore();
                }
                let revision_advanced = self.projection.advance_history_revision(revision);
                if revision_advanced {
                    self.latest_detail_request = None;
                }
                if revision_advanced || outcome.search_refresh_required {
                    self.queue_current_search_refresh();
                }
            }
            CaptureStorageOutput::ThumbnailRecovery {
                request_id: _,
                revision,
                resumed: _,
                thumbnail_keys,
                errors,
                has_pending,
            } => {
                self.thumbnail_recovery_in_flight = false;
                self.thumbnail_recovery_pending = has_pending;
                let removed_keys = self
                    .projection
                    .apply_thumbnail_updates(&thumbnail_keys, &[]);
                self.remove_thumbnail_cache_keys(&removed_keys);
                if let Some(error) = errors.into_iter().next() {
                    self.report_error(error);
                }
                self.sync_actor_revision(revision);
            }
            CaptureStorageOutput::ShutdownComplete => {}
        }
    }

    /// 处理 actor 发布的提交批次
    ///
    /// @param batch 成功提交后的差值批次
    fn handle_committed_batch(&mut self, batch: CommittedBatch) {
        let request_id = batch.request_id;
        let has_error = batch
            .events
            .iter()
            .any(|event| matches!(event, UiEvent::Error { .. }));
        let committed_error_codes = batch
            .events
            .iter()
            .filter_map(|event| match event {
                UiEvent::Error { code } => Some(*code),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let thumbnail_errors = batch
            .thumbnail_errors
            .iter()
            .filter(|error| !committed_error_codes.contains(&ErrorCode::from_code(&error.code)))
            .cloned()
            .collect::<Vec<_>>();
        self.ui_events.extend(batch.events.iter().cloned());
        let outcome = self.projection.apply_committed_batch(batch);
        for error in thumbnail_errors {
            self.report_error(error);
        }
        self.remove_thumbnail_cache_keys(&outcome.removed_thumbnail_keys);
        if request_id.is_some() && self.pending_request_clear_all_id == request_id {
            self.pending_request_clear_all_id = None;
        }
        if request_id.is_some() && self.pending_confirm_clear_request_id == request_id {
            if !has_error {
                self.projection.view.library.clear_all_confirmation_pending = false;
            }
            self.pending_confirm_clear_request_id = None;
        }
        if request_id.is_some() && self.pending_add_ignored_source_app_request_id == request_id {
            if !has_error {
                self.projection.view.ui.finish_ignored_source_app_input();
                self.projection.touch();
            }
            self.pending_add_ignored_source_app_request_id = None;
        }
        if outcome.search_refresh_required {
            self.latest_detail_request = None;
            self.queue_current_search_refresh();
        }
    }

    /// 在 actor 输出的修订号领先时同步投影并刷新依赖
    ///
    /// @param revision actor 输出携带的历史修订号
    fn sync_actor_revision(&mut self, revision: u64) {
        if self.projection.advance_history_revision(revision) {
            self.latest_detail_request = None;
            self.queue_current_search_refresh();
        }
    }

    /// 把 actor 的剪贴板控制命令转发给剪贴板 worker
    ///
    /// @param command actor 生成的剪贴板控制命令
    fn forward_clipboard_command(&mut self, command: CaptureClipboardCommand) {
        let request_id = match &command {
            CaptureClipboardCommand::BeginWriteFence { request_id }
            | CaptureClipboardCommand::WriteWithinFence { request_id, .. }
            | CaptureClipboardCommand::CancelWriteFence { request_id } => Some(*request_id),
        };
        let outcome = match self.clipboard_worker.as_ref() {
            Some(worker) => match command {
                CaptureClipboardCommand::BeginWriteFence { request_id } => worker
                    .begin_write_fence(request_id)
                    .map_err(|error| error.code),
                CaptureClipboardCommand::WriteWithinFence {
                    request_id,
                    record,
                    representations,
                    mode,
                } => worker
                    .write_within_fence(request_id, *record, representations, mode)
                    .map_err(|error| error.code),
                CaptureClipboardCommand::CancelWriteFence { request_id } => worker
                    .cancel_write_fence(request_id)
                    .map_err(|error| error.code),
            },
            None => Err(CLIPBOARD_WORKER_ERROR_COMMAND_CHANNEL_CLOSED),
        };
        if let Err(code) = outcome {
            self.report_clipboard_command_failure(request_id, code);
        }
    }

    /// 把剪贴板命令入队失败反馈给 actor
    ///
    /// @param request_id 对应栅栏请求标识
    /// @param code 稳定协议错误代码
    fn report_clipboard_command_failure(&mut self, request_id: Option<u64>, code: &'static str) {
        let event = ClipboardWorkerEvent::ProtocolRejected { request_id, code };
        let _ = self.submit_actor_input(CaptureStorageInput::Clipboard(event));
    }

    /// 处理 actor 发出的平台效果请求
    ///
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    /// @param effect 平台效果请求
    fn handle_effect_request(
        &mut self,
        request_id: u64,
        generation: u64,
        effect: CaptureEffectRequest,
    ) {
        match effect {
            CaptureEffectRequest::RestoreForeground {
                id: _,
                auto_paste: _,
            } => {
                self.projection.mark_selection_stage(
                    request_id,
                    generation,
                    SelectionStageProjection::AwaitingForegroundRestore,
                );
                self.start_foreground_restore(request_id, generation);
            }
            CaptureEffectRequest::AutoPaste { id: _ } => {
                self.projection.mark_selection_stage(
                    request_id,
                    generation,
                    SelectionStageProjection::AwaitingAutoPaste,
                );
                self.submit_auto_paste_effect(request_id, generation);
            }
        }
    }

    /// 启动关闭 Quick Picker 后的原前台恢复
    ///
    /// 平台能力明确不可用时直接投影脱敏错误并唤醒宿主，与同步关闭路径保持一致
    fn start_close_picker_restore(&mut self) {
        if let Some(capabilities) = self.capabilities.as_ref() {
            if let CapabilityStatus::Unavailable { .. } = capabilities.snapshot().foreground_window
            {
                self.record_ui_event(UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                });
                return;
            }
        }
        self.begin_foreground_restore(PendingForegroundRestoreKind::ClosePicker, 0, 0);
    }

    /// 启动一次条目选择后的宿主线程前台恢复
    ///
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    fn start_foreground_restore(&mut self, request_id: u64, generation: u64) {
        self.begin_foreground_restore(
            PendingForegroundRestoreKind::Selection,
            request_id,
            generation,
        );
    }

    /// 发起平台前台恢复并按完成或挂起状态推进流程
    ///
    /// @param kind 本次恢复所属流程
    /// @param request_id 选择请求标识，关闭流程使用零
    /// @param generation 选择代次，关闭流程使用零
    fn begin_foreground_restore(
        &mut self,
        kind: PendingForegroundRestoreKind,
        request_id: u64,
        generation: u64,
    ) {
        if self.pending_foreground_restore.take().is_some() {
            self.foreground.cancel_restore_previous();
        }
        match self.foreground.begin_restore_previous() {
            Ok(ForegroundRestoreProgress::Completed) => {
                self.complete_foreground_restore(kind, request_id, generation, Ok(()));
            }
            Ok(ForegroundRestoreProgress::Pending) => {
                let driver = self.foreground.restore_driver();
                self.pending_foreground_restore = Some(PendingForegroundRestore {
                    kind,
                    request_id,
                    generation,
                    driver,
                });
            }
            Err(error) => {
                self.complete_foreground_restore(kind, request_id, generation, Err(error));
            }
        }
    }

    /// 轮询宿主线程挂起的前台恢复一次
    ///
    /// @param processed 当前 tick 已处理数量
    fn poll_pending_foreground_restore_once(&mut self, processed: &mut usize) {
        let Some(pending) = self.pending_foreground_restore.as_ref() else {
            return;
        };
        let kind = pending.kind;
        let request_id = pending.request_id;
        let generation = pending.generation;
        match self.foreground.poll_restore_previous() {
            Ok(ForegroundRestoreProgress::Pending) => {}
            Ok(ForegroundRestoreProgress::Completed) => {
                self.pending_foreground_restore = None;
                self.complete_foreground_restore(kind, request_id, generation, Ok(()));
                *processed += 1;
            }
            Err(error) => {
                self.pending_foreground_restore = None;
                self.complete_foreground_restore(kind, request_id, generation, Err(error));
                *processed += 1;
            }
        }
    }

    /// 按挂起来源分发前台恢复完成结果
    ///
    /// @param kind 本次恢复所属流程
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    /// @param result 平台恢复结果
    fn complete_foreground_restore(
        &mut self,
        kind: PendingForegroundRestoreKind,
        request_id: u64,
        generation: u64,
        result: Result<(), PortError>,
    ) {
        match kind {
            PendingForegroundRestoreKind::Selection => {
                self.submit_foreground_restore_completion(request_id, generation, result);
            }
            PendingForegroundRestoreKind::ClosePicker => {
                if let Err(_error) = result {
                    self.record_ui_event(UiEvent::Error {
                        code: ErrorCode::ForegroundRestoreFailed,
                    });
                }
            }
        }
    }

    /// 把前台恢复完成结果提交给 actor
    ///
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    /// @param result 前台恢复结果
    fn submit_foreground_restore_completion(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<(), PortError>,
    ) {
        let completion = CaptureEffectCompletion::ForegroundRestore {
            request_id,
            generation,
            result,
        };
        let _ = self.submit_actor_input(CaptureStorageInput::Effect(completion));
    }

    /// 把自动粘贴请求提交给效果线程
    ///
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    fn submit_auto_paste_effect(&mut self, request_id: u64, generation: u64) {
        let Some(worker) = self.effect_worker.as_ref() else {
            self.submit_auto_paste_completion(
                request_id,
                generation,
                Err(PortError::new(
                    ASYNC_HOST_ERROR_AUTO_PASTE_UNAVAILABLE,
                    ASYNC_HOST_ERROR_AUTO_PASTE_UNAVAILABLE,
                )),
            );
            return;
        };
        if let Err(error) = worker.submit(PasteEffectRequest::new(request_id, generation, true)) {
            self.submit_auto_paste_completion(
                request_id,
                generation,
                Err(PortError::new(error.code, error.code)),
            );
        }
    }

    /// 把自动粘贴完成结果提交给 actor
    ///
    /// @param request_id 选择请求标识
    /// @param generation 选择代次
    /// @param result 自动粘贴结果
    fn submit_auto_paste_completion(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<(), PortError>,
    ) {
        let completion = CaptureEffectCompletion::AutoPaste {
            request_id,
            generation,
            result,
        };
        let _ = self.submit_actor_input(CaptureStorageInput::Effect(completion));
    }

    /// 从共享缩略图缓存移除不再被引用的键
    ///
    /// @param keys 需要移除的缩略图键
    fn remove_thumbnail_cache_keys(&self, keys: &[String]) {
        for key in keys {
            self.thumbnail_cache.remove(key);
        }
    }
}

impl Drop for AsyncResidentHost {
    /// 在宿主释放时通知后台线程进入关闭流程并有界等待线程回收
    fn drop(&mut self) {
        self.request_shutdown();
        self.shutdown_workers_bounded();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_domain::{ClipKind, ClipRecord, SensitiveState};
    use lumaclip_application::capture_actor::CaptureStorageCore;
    use lumaclip_application::clipboard_worker::ClipboardPollResult;
    use lumaclip_application::fakes::{
        FakeCapabilities, FakeDeferredForeground, FakeGlobalHotkey, FakeHistory, FakeThumbnail,
    };
    use lumaclip_application::settings::{
        Locale as SettingsLocale, ThemeMode as SettingsThemeMode,
    };
    use lumaclip_application::{
        AutoPastePort, CaptureOutcome, ClipboardObservation, ClipboardObservationPort,
        ClipboardPort, ClipboardRepresentation, DeletedHistorySnapshot, HistoryPort,
        PlatformCapabilities, ThumbnailPort,
    };
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    /// 测试等待异步线程推进的超时时间
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// 隔离设置测试目录使用的进程内序号
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    static SETTINGS_TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 剪贴板成功写回的共享记录日志
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    type ClipboardWriteLog = Arc<Mutex<Vec<(i64, PasteMode)>>>;

    /// 构造用于投影与流程验证的普通文本历史条目
    ///
    /// @param id 条目标识
    /// @param text 文本内容
    /// @param created_at_ms 创建时间
    /// @return 普通文本历史条目
    fn sample_record(id: i64, text: &str, created_at_ms: i64) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: text.into(),
            plain_text: Some(text.into()),
            source_app: None,
            created_at_ms,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 构造初始壳视图
    ///
    /// @return 初始常驻壳视图
    fn initial_view() -> ShellView {
        ShellView {
            running: true,
            quick_picker_visible: false,
            quick_picker_empty: true,
            settings_visible: false,
            library_visible: false,
            capture_paused: false,
            auto_paste_enabled: true,
            auto_check_updates: false,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            update_state: UpdateState::Idle,
            update_in_place_supported: false,
            capabilities: PlatformCapabilities::available(),
            ui: UiState::default(),
            library: crate::LibraryState::default(),
        }
    }

    /// 构造带指定字段的提交批次
    ///
    /// @param revision 提交后的历史修订号
    /// @param request_id 触发提交的请求标识
    /// @param events 提交产生的事件
    /// @param thumbnail_keys 缩略图键更新
    /// @param invalidated_ids 失效条目标识
    /// @return 可用于投影测试的提交批次
    fn sample_batch(
        revision: u64,
        request_id: Option<u64>,
        events: Vec<UiEvent>,
        thumbnail_keys: Vec<ThumbnailKeyUpdate>,
        invalidated_ids: Vec<i64>,
    ) -> CommittedBatch {
        CommittedBatch {
            revision,
            request_id,
            events,
            thumbnail_keys,
            invalidated_ids,
            thumbnail_errors: Vec::new(),
        }
    }

    /// 构造空搜索条件
    ///
    /// @param limit 单页上限
    /// @return 空文本搜索条件
    fn empty_query(limit: u32) -> SearchQuery {
        SearchQuery {
            text: String::new(),
            offset: 0,
            limit,
            kind: None,
            pinned_filter: PinnedFilter::All,
        }
    }

    /// 永远返回空闲的剪贴板观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct IdleObserver;

    impl ClipboardObservationPort for IdleObserver {
        /// 返回没有新剪贴板观察的结果
        ///
        /// @return 始终返回 `None`
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            Ok(None)
        }
    }

    /// 按脚本返回有限观察并在脚本耗尽时通知测试的观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct ScriptedHostObserver {
        /// 待依次返回的剪贴板观察
        script: VecDeque<ClipboardObservation>,
        /// 全部脚本观察均已取出后通知测试
        ready: mpsc::Sender<()>,
        /// 是否已经发送脚本耗尽通知
        ready_sent: bool,
    }

    impl ClipboardObservationPort for ScriptedHostObserver {
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            if let Some(observation) = self.script.pop_front() {
                return Ok(Some(observation));
            }
            if !self.ready_sent {
                self.ready_sent = true;
                let _ = self.ready.send(());
            }
            Ok(None)
        }
    }

    /// 在每次捕获提交时等待测试放行的历史端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct GatedHostHistory {
        /// 委托处理实际历史语义的 fake
        inner: FakeHistory,
        /// 每次进入捕获时通知测试
        entered: mpsc::Sender<()>,
        /// 测试发送放行许可的接收端
        release: mpsc::Receiver<()>,
    }

    impl HistoryPort for GatedHostHistory {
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

    /// 使用自定义捕获预算与观察端口启动异步宿主
    ///
    /// @param core 捕获存储核心
    /// @param observer 剪贴板观察端口
    /// @param capture_queue_bytes actor 捕获输入队列字节预算
    /// @return 尚未注入额外控制器件的异步宿主
    fn spawn_host_with_capture_budget<O>(
        core: CaptureStorageCore,
        observer: O,
        capture_queue_bytes: usize,
    ) -> AsyncResidentHost
    where
        O: ClipboardObservationPort + 'static,
    {
        let pause_gate = ClipboardPauseGate::new();
        let core = core.with_pause_gate(pause_gate.clone());
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker = ClipboardIoWorker::spawn(observer, clipboard, pause_gate)
            .expect("测试剪贴板 worker 应可启动");
        let actor = CaptureStorageActor::spawn_with_capture_queue_budget(core, capture_queue_bytes)
            .expect("测试 actor 应可启动");
        AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        )
    }

    /// 构造一条已预检的合成剪贴板轮询完成事件
    ///
    /// @param op_id 操作序号
    /// @param text 观察文本
    /// @return 可投递给 actor 的轮询完成事件
    fn observed_clipboard_event(op_id: u64, text: &str) -> ClipboardWorkerEvent {
        let observation = ClipboardObservation::new(text, None, op_id as i64);
        let prepared = observation.prepare_capture();
        ClipboardWorkerEvent::PollCompleted {
            op_id,
            generation: 0,
            platform_revision: None,
            result: Ok(ClipboardPollResult::Observed {
                observation,
                prepared,
            }),
        }
    }

    /// 记录写回结果并支持预置失败的剪贴板端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct RecordingClipboard {
        /// 成功写回的条目标识与模式
        writes: ClipboardWriteLog,
        /// 每次写回返回的结果
        result: Result<(), PortError>,
    }

    impl RecordingClipboard {
        /// 创建每次写回都成功的剪贴板端口
        ///
        /// @return 剪贴板端口与共享写回记录
        fn succeeding() -> (Self, ClipboardWriteLog) {
            let writes = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    writes: Arc::clone(&writes),
                    result: Ok(()),
                },
                writes,
            )
        }
    }

    impl ClipboardPort for RecordingClipboard {
        /// 记录一次成功的写回请求并返回预置结果
        ///
        /// @param record 待写回的历史条目
        /// @param mode 平台写回模式
        /// @return 预置的写回结果
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            if self.result.is_ok() {
                self.writes
                    .lock()
                    .expect("写回记录锁不应失败")
                    .push((record.id, mode));
            }
            self.result.clone()
        }
    }

    /// 记录调用次数并支持预置结果的自动粘贴端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct RecordingAutoPaste {
        /// 自动粘贴调用次数
        calls: Arc<AtomicUsize>,
        /// 每次自动粘贴返回的结果
        result: Result<(), PortError>,
    }

    impl RecordingAutoPaste {
        /// 创建每次自动粘贴都成功的端口
        ///
        /// @return 自动粘贴端口与共享调用计数
        fn succeeding() -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    calls: Arc::clone(&calls),
                    result: Ok(()),
                },
                calls,
            )
        }

        /// 创建每次自动粘贴都失败的端口
        ///
        /// @param code 稳定错误代码
        /// @param message 错误说明
        /// @return 自动粘贴端口与共享调用计数
        fn failing(code: &str, message: &str) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    calls: Arc::clone(&calls),
                    result: Err(PortError::new(code, message)),
                },
                calls,
            )
        }
    }

    impl AutoPastePort for RecordingAutoPaste {
        /// 记录一次自动粘贴调用并返回预置结果
        ///
        /// @return 预置的自动粘贴结果
        fn paste(&mut self) -> Result<(), PortError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.clone()
        }
    }

    /// 在 worker 线程释放观察端口时置位的剪贴板观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct DropFlagObserver {
        /// 端口在线程内析构时置位的共享标记
        dropped: Arc<AtomicBool>,
    }

    impl ClipboardObservationPort for DropFlagObserver {
        /// 返回没有新剪贴板观察的结果
        ///
        /// @return 始终返回 `None`
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            Ok(None)
        }
    }

    impl Drop for DropFlagObserver {
        /// 在 worker 线程释放观察端口时记录标记
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// 在 worker 线程释放写回端口时置位的剪贴板端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct DropFlagClipboard {
        /// 端口在线程内析构时置位的共享标记
        dropped: Arc<AtomicBool>,
    }

    impl ClipboardPort for DropFlagClipboard {
        /// 返回写回失败，测试不执行真实平台写回
        ///
        /// @param _record 待写回的历史条目
        /// @param _mode 平台写回模式
        /// @return 始终返回稳定写回失败
        fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
            Err(PortError::new(
                "clipboard_unavailable",
                "测试剪贴板端口不执行写回",
            ))
        }
    }

    impl Drop for DropFlagClipboard {
        /// 在 worker 线程释放写回端口时记录标记
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// 在效果线程释放自动粘贴端口时置位的自动粘贴端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct DropFlagAutoPaste {
        /// 端口在线程内析构时置位的共享标记
        dropped: Arc<AtomicBool>,
    }

    impl AutoPastePort for DropFlagAutoPaste {
        /// 返回自动粘贴失败，测试不执行真实平台粘贴
        ///
        /// @return 始终返回稳定自动粘贴失败
        fn paste(&mut self) -> Result<(), PortError> {
            Err(PortError::new(
                "auto_paste_unavailable",
                "测试自动粘贴端口不执行粘贴",
            ))
        }
    }

    impl Drop for DropFlagAutoPaste {
        /// 在效果线程释放自动粘贴端口时记录标记
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// 在 actor 线程释放缩略图端口时置位的缩略图端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct DropFlagThumbnail {
        /// 端口在线程内析构时置位的共享标记
        dropped: Arc<AtomicBool>,
    }

    impl ThumbnailPort for DropFlagThumbnail {
        /// 忽略缩略图生成请求并返回成功
        ///
        /// @param _observation 普通剪切板观察结果
        /// @return 始终返回成功
        fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
            Ok(())
        }
    }

    impl Drop for DropFlagThumbnail {
        /// 在 actor 线程释放缩略图端口时记录标记
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// 异步宿主端到端测试夹具
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct TestHost {
        /// 被测异步宿主
        host: AsyncResidentHost,
        /// 共享观察状态的前台窗口端口
        foreground: FakeDeferredForeground,
        /// 剪贴板 worker 的成功写回记录
        clipboard_writes: ClipboardWriteLog,
        /// 自动粘贴端口的调用计数
        auto_paste_calls: Arc<AtomicUsize>,
    }

    /// 启动包含真实 actor 与剪贴板 worker 的异步宿主
    ///
    /// @param entries 预置历史条目及其内容表示
    /// @param foreground 共享观察状态的前台窗口端口
    /// @param auto_paste 可选自动粘贴端口
    /// @param auto_paste_enabled actor 的自动粘贴开关初始值
    /// @return 异步宿主测试夹具
    fn spawn_test_host(
        entries: Vec<(ClipRecord, ClipboardRepresentations)>,
        foreground: FakeDeferredForeground,
        auto_paste: Option<RecordingAutoPaste>,
        auto_paste_enabled: bool,
    ) -> TestHost {
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, clipboard_writes) = RecordingClipboard::succeeding();
        let clipboard_worker =
            ClipboardIoWorker::spawn(IdleObserver, clipboard, pause_gate.clone())
                .expect("测试剪贴板 worker 应可启动");
        let (effect_worker, auto_paste_calls) = match auto_paste {
            Some(auto_paste) => {
                let calls = Arc::clone(&auto_paste.calls);
                let worker = PasteEffectWorker::spawn(auto_paste).expect("测试效果线程应可启动");
                (Some(worker), calls)
            }
            None => (None, Arc::new(AtomicUsize::new(0))),
        };
        let core = CaptureStorageCore::new(FakeHistory::with_stored_entries(entries))
            .with_pause_gate(pause_gate.clone())
            .with_auto_paste_enabled(auto_paste_enabled);
        let actor = CaptureStorageActor::spawn(core).expect("测试 actor 应可启动");
        let mut view = initial_view();
        view.auto_paste_enabled = auto_paste_enabled;
        let host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            effect_worker,
            Box::new(foreground.clone()),
            ThumbnailCache::new(),
            ShellProjection::new(view),
        );
        TestHost {
            host,
            foreground,
            clipboard_writes,
            auto_paste_calls,
        }
    }

    /// 持续非阻塞驱动宿主直到条件成立或超时
    ///
    /// @param host 被测异步宿主
    /// @param condition 每轮 tick 后检查的终止条件
    /// @return 条件在超时前成立时返回 `true`
    fn pump_until(
        host: &mut AsyncResidentHost,
        mut condition: impl FnMut(&AsyncResidentHost) -> bool,
    ) -> bool {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            host.dispatch_pending();
            if condition(host) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// 在测试结束时自动清理的临时设置目录
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct TempSettingsDir {
        /// 本次测试独占的目录路径
        path: PathBuf,
    }

    impl TempSettingsDir {
        /// 创建进程内唯一的临时设置目录
        ///
        /// @return 临时设置目录
        fn new() -> Self {
            let sequence = SETTINGS_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "lumaclip-async-host-settings-{}-{}",
                std::process::id(),
                sequence
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("临时设置目录应可创建");
            Self { path }
        }

        /// 创建指向临时目录内设置文件的存储
        ///
        /// @return 隔离的设置存储
        fn store(&self) -> SettingsStore {
            SettingsStore::open_in_data_dir(&self.path)
        }

        /// 创建因父路径是普通文件而必定写入失败的设置存储
        ///
        /// @return 无法写入的设置存储
        fn blocking_store(&self) -> SettingsStore {
            let blocker = self.path.join("not-a-directory");
            fs::write(&blocker, b"blocked").expect("阻塞文件应可写入");
            SettingsStore::open_in_data_dir(blocker)
        }
    }

    impl Drop for TempSettingsDir {
        /// 清理测试创建的临时设置目录
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 可在测试中修改快照的共享平台能力 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct SharedFakeCapabilities {
        /// 与注入能力端口共享的状态
        inner: Arc<Mutex<FakeCapabilities>>,
    }

    impl SharedFakeCapabilities {
        /// 创建所有能力可用的共享 fake
        ///
        /// @return 可动态更新的能力端口
        fn available() -> Self {
            Self {
                inner: Arc::new(Mutex::new(FakeCapabilities::available())),
            }
        }

        /// 更新指定能力的可用状态
        ///
        /// @param capability 需要更新的能力名称
        /// @param status 新的能力状态
        fn set_status(&self, capability: &str, status: CapabilityStatus) {
            let mut fake = self.inner.lock().expect("能力 fake 锁不应失败");
            match capability {
                "clipboard" => fake.state.clipboard = status,
                "global_hotkey" => fake.state.global_hotkey = status,
                "auto_paste" => fake.state.auto_paste = status,
                "foreground_window" => fake.state.foreground_window = status,
                _ => panic!("未知能力名称: {capability}"),
            }
        }
    }

    impl CapabilitiesPort for SharedFakeCapabilities {
        /// 返回当前共享能力快照
        ///
        /// @return 当前平台能力快照
        fn snapshot(&self) -> PlatformCapabilities {
            self.inner
                .lock()
                .expect("能力 fake 锁不应失败")
                .state
                .clone()
        }
    }

    /// 构造带图片内容表示的历史条目
    ///
    /// @param id 条目标识
    /// @return 图片历史条目及其内容表示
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

    /// 验证提交批次推进修订号、更新缩略图键并请求刷新搜索
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn committed_batch_updates_revision_thumbnails_and_requests_refresh() {
        let mut projection = ShellProjection::new(initial_view());
        let record = sample_record(1, "first", 10);
        let outcome = projection.apply_committed_batch(sample_batch(
            1,
            None,
            vec![UiEvent::ClipboardAdded(record.clone())],
            vec![ThumbnailKeyUpdate {
                id: 1,
                key: Some("thumb-1".into()),
            }],
            Vec::new(),
        ));
        assert!(outcome.search_refresh_required);
        assert_eq!(projection.history_revision(), 1);
        assert_eq!(projection.thumbnail_key(1), Some("thumb-1"));
        assert_eq!(
            projection
                .view()
                .ui
                .picker
                .results
                .first()
                .map(|item| item.id),
            Some(1)
        );
        assert!(!projection.view().quick_picker_empty);

        let outcome = projection.apply_committed_batch(sample_batch(
            2,
            None,
            vec![UiEvent::ClipboardDeleted { id: 1 }],
            Vec::new(),
            vec![1],
        ));
        assert_eq!(outcome.removed_thumbnail_keys, vec!["thumb-1".to_string()]);
        assert_eq!(projection.thumbnail_key(1), None);
        assert_eq!(projection.history_revision(), 2);
        assert!(projection.view().quick_picker_empty);

        let stale = projection.apply_committed_batch(sample_batch(
            1,
            None,
            vec![UiEvent::ClipboardAdded(record)],
            vec![ThumbnailKeyUpdate {
                id: 1,
                key: Some("stale".into()),
            }],
            Vec::new(),
        ));
        assert!(!stale.search_refresh_required);
        assert_eq!(projection.history_revision(), 2);
        assert_eq!(projection.thumbnail_key(1), None);
    }

    /// 验证搜索结果替换、追加去重与空搜索缩略图键裁剪
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn search_projection_replaces_appends_and_trims_thumbnail_keys() {
        let mut projection = ShellProjection::new(initial_view());
        let query = empty_query(100);
        let record1 = sample_record(1, "first", 10);
        let record2 = sample_record(2, "second", 20);
        let record3 = sample_record(3, "third", 30);
        let record4 = sample_record(4, "fourth", 40);
        let page1 = SearchPage {
            total: 3,
            items: vec![record1.clone(), record2.clone()],
            next_offset: Some(2),
        };
        assert!(projection
            .apply_search_page(1, 0, query.clone(), false, page1)
            .is_empty());
        assert_eq!(
            projection.applied_search().map(|applied| applied.query_id),
            Some(1)
        );
        assert_eq!(projection.view().ui.picker.results.len(), 2);
        assert_eq!(projection.view().ui.picker.next_offset(), Some(2));
        assert!(!projection.view().quick_picker_empty);

        let page2 = SearchPage {
            total: 3,
            items: vec![record2.clone(), record3.clone()],
            next_offset: None,
        };
        projection.apply_search_page(1, 0, query.clone(), true, page2);
        assert_eq!(projection.view().ui.picker.results.len(), 3);
        assert_eq!(
            projection
                .applied_search()
                .map(|applied| applied.page.items.len()),
            Some(3)
        );
        assert_eq!(
            projection
                .applied_search()
                .and_then(|applied| applied.page.next_offset),
            None
        );

        let page3 = SearchPage {
            total: 4,
            items: vec![record4],
            next_offset: None,
        };
        projection.apply_search_page(2, 0, query.clone(), true, page3);
        assert_eq!(
            projection.applied_search().map(|applied| applied.query_id),
            Some(1)
        );
        assert_eq!(projection.view().ui.picker.results.len(), 3);

        projection.thumbnail_keys.insert(1, "k1".into());
        projection.thumbnail_keys.insert(2, "k2".into());
        projection.thumbnail_keys.insert(99, "k99".into());
        let full_page = SearchPage {
            total: 2,
            items: vec![record1, record2],
            next_offset: None,
        };
        let removed = projection.apply_search_page(3, 1, query.clone(), false, full_page);
        assert_eq!(removed, vec!["k99".to_string()]);
        assert_eq!(projection.thumbnail_key(1), Some("k1"));
        assert_eq!(projection.thumbnail_key(99), None);

        projection.thumbnail_keys.insert(99, "k99".into());
        projection.view.ui.set_search_text("filtered");
        let filtered_page = SearchPage {
            total: 1,
            items: vec![sample_record(1, "first", 10)],
            next_offset: None,
        };
        assert!(projection
            .apply_search_page(4, 1, query, false, filtered_page)
            .is_empty());
        assert_eq!(projection.thumbnail_key(99), Some("k99"));
    }

    /// 验证 Library 详情缓存只在焦点与修订号匹配时可见
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn library_preview_requires_matching_focus_and_revision() {
        let mut projection = ShellProjection::new(initial_view());
        projection.view.library_visible = true;
        projection.view.library.results = vec![
            sample_record(1, "first", 10),
            sample_record(2, "second", 20),
        ];
        projection.view.ui.set_library_focus(FocusTarget::Result(0));
        let representations = ClipboardRepresentations::from_plain_text("first");
        projection.set_library_preview(LibraryPreviewProjection {
            id: 1,
            revision: 0,
            representations: representations.clone(),
        });
        assert_eq!(
            projection.library_preview_representations(),
            Some(&representations)
        );

        projection.view.ui.set_library_focus(FocusTarget::Result(1));
        assert_eq!(projection.library_preview_representations(), None);
        projection.view.ui.set_library_focus(FocusTarget::Result(0));
        assert_eq!(
            projection.library_preview_representations(),
            Some(&representations)
        );

        assert!(projection.advance_history_revision(1));
        assert!(projection.library_preview().is_none());
        assert_eq!(projection.library_preview_representations(), None);

        projection.set_library_preview(LibraryPreviewProjection {
            id: 2,
            revision: 1,
            representations: ClipboardRepresentations::from_plain_text("second"),
        });
        projection.clear_library_preview_unless_focused(Some(1));
        assert!(projection.library_preview().is_none());
        projection.set_library_preview(LibraryPreviewProjection {
            id: 2,
            revision: 1,
            representations: ClipboardRepresentations::from_plain_text("second"),
        });
        projection.clear_library_preview_unless_focused(Some(2));
        assert!(projection.library_preview().is_some());
    }

    /// 验证暂停确认只接受与当前请求标识匹配的状态变化
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn pause_confirmation_requires_matching_request_id() {
        let mut projection = ShellProjection::new(initial_view());
        projection.set_pending_pause_request_id(Some(10));
        let paused_event = UiEvent::CaptureStateChanged { paused: true };
        assert!(!projection.apply_state_changed(9, true, &paused_event));
        assert!(!projection.view().capture_paused);
        assert_eq!(projection.pending_pause_request_id(), Some(10));

        assert!(projection.apply_state_changed(10, true, &paused_event));
        assert!(projection.view().capture_paused);
        assert_eq!(projection.pending_pause_request_id(), None);

        let resumed_event = UiEvent::CaptureStateChanged { paused: false };
        assert!(projection.apply_state_changed(11, false, &resumed_event));
        assert!(!projection.view().capture_paused);
    }

    /// 验证选择收尾只在写回确认且请求匹配时关闭界面
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn selection_settled_closes_only_after_writeback_confirmation() {
        let mut projection = ShellProjection::new(initial_view());
        projection.view.quick_picker_visible = true;
        projection.view.library_visible = true;
        projection.set_pending_selection(PendingSelectionProjection {
            request_id: 7,
            id: 1,
            generation: None,
            stage: SelectionStageProjection::AwaitingWriteback,
            writeback_confirmed: false,
        });
        projection.apply_committed_batch(sample_batch(
            1,
            Some(7),
            vec![UiEvent::ClipboardWriteCompleted { id: 1 }],
            Vec::new(),
            Vec::new(),
        ));
        assert!(projection
            .pending_selection()
            .is_some_and(|selection| selection.writeback_confirmed));
        assert!(projection.view().quick_picker_visible);

        let outcome =
            projection.apply_selection_settled(7, 1, &[UiEvent::PasteCompleted { id: 1 }]);
        assert!(!outcome.search_refresh_required);
        assert!(projection.pending_selection().is_none());
        assert!(!projection.view().quick_picker_visible);
        assert!(!projection.view().library_visible);
        assert_eq!(projection.last_writeback_id(), Some(1));

        projection.view.quick_picker_visible = true;
        projection.view.ui.picker.results = vec![
            sample_record(1, "first", 10),
            sample_record(2, "second", 20),
        ];
        projection.view.ui.picker.focused = FocusTarget::Result(1);
        projection.set_pending_selection(PendingSelectionProjection {
            request_id: 8,
            id: 2,
            generation: Some(1),
            stage: SelectionStageProjection::AwaitingAutoPaste,
            writeback_confirmed: true,
        });
        let outcome = projection.apply_selection_settled(
            8,
            2,
            &[UiEvent::PasteFailed {
                id: 2,
                reason: clipboard_domain::PasteFailureReason::AutoPasteUnavailable,
            }],
        );
        assert!(outcome.search_refresh_required);
        assert!(projection.pending_selection().is_none());
        assert!(projection.view().quick_picker_visible);
        assert!(!projection.view().library_visible);
        assert_eq!(projection.view().ui.focus(), FocusTarget::Result(1));
        assert!(projection.take_host_wake_request());

        projection.view.quick_picker_visible = true;
        projection.set_pending_selection(PendingSelectionProjection {
            request_id: 9,
            id: 3,
            generation: None,
            stage: SelectionStageProjection::AwaitingWriteback,
            writeback_confirmed: false,
        });
        let outcome = projection.apply_selection_settled(
            9,
            3,
            &[UiEvent::PasteFailed {
                id: 3,
                reason: clipboard_domain::PasteFailureReason::AutoPasteFailed,
            }],
        );
        assert!(!outcome.search_refresh_required);
        assert!(projection.pending_selection().is_none());
        assert!(projection.view().quick_picker_visible);

        projection.set_pending_selection(PendingSelectionProjection {
            request_id: 10,
            id: 2,
            generation: Some(2),
            stage: SelectionStageProjection::AwaitingAutoPaste,
            writeback_confirmed: true,
        });
        let outcome =
            projection.apply_selection_settled(9, 2, &[UiEvent::ClipboardWriteCompleted { id: 2 }]);
        assert!(!outcome.search_refresh_required);
        assert_eq!(
            projection
                .pending_selection()
                .map(|selection| selection.request_id),
            Some(10)
        );
        assert!(projection.view().quick_picker_visible);
    }

    /// 验证打开选择器、搜索、写回、前台恢复与自动粘贴的完整异步流程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_open_search_select_runs_full_pipeline() {
        let entries = vec![
            (
                sample_record(1, "first", 10),
                ClipboardRepresentations::from_plain_text("first"),
            ),
            (
                sample_record(2, "second", 20),
                ClipboardRepresentations::from_plain_text("second"),
            ),
        ];
        let (auto_paste, auto_paste_calls) = RecordingAutoPaste::succeeding();
        let mut fixture = spawn_test_host(
            entries,
            FakeDeferredForeground::new("editor"),
            Some(auto_paste),
            true,
        );

        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert!(fixture.host.view().quick_picker_visible);
        assert_eq!(fixture.foreground.capture_calls(), 1);
        assert!(pump_until(&mut fixture.host, |host| {
            host.applied_search()
                .is_some_and(|applied| applied.page.items.len() == 2)
        }));
        let selected_id = fixture.host.view().ui.picker.results[0].id;
        assert_eq!(selected_id, 2);

        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("移动焦点应成功");
        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交选择应成功");
        assert_eq!(fixture.host.pending_selection_id(), Some(selected_id));
        assert_eq!(
            fixture.host.projection().selection_stage(),
            Some(SelectionStageProjection::AwaitingWriteback)
        );

        assert!(pump_until(&mut fixture.host, |host| {
            host.has_pending_foreground_restore()
        }));
        assert_eq!(fixture.foreground.begin_calls(), 1);
        assert_eq!(
            fixture.foreground.pending_target().as_deref(),
            Some("editor")
        );
        assert!(fixture
            .clipboard_writes
            .lock()
            .expect("写回记录锁不应失败")
            .iter()
            .any(|(id, mode)| *id == selected_id && *mode == PasteMode::Default));
        assert!(fixture
            .host
            .pending_selection()
            .is_some_and(|selection| selection.writeback_confirmed));

        assert!(fixture.host.drive_pending_foreground_restore());
        assert_eq!(fixture.foreground.drive_calls(), 1);
        assert!(pump_until(&mut fixture.host, |host| {
            !host.has_pending_foreground_restore()
        }));
        assert!(pump_until(&mut fixture.host, |host| {
            !host.has_pending_selection()
        }));
        assert!(!fixture.host.view().quick_picker_visible);
        assert!(!fixture.host.view().library_visible);
        assert_eq!(auto_paste_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.host.projection().last_writeback_id(),
            Some(selected_id)
        );
        assert!(fixture
            .host
            .view()
            .ui
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains("自动粘贴命令已发送")));
        assert!(!fixture.host.take_host_wake_request());
    }

    /// 验证未接入效果线程时提交稳定自动粘贴不可用结果并保留选择器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_reports_auto_paste_unavailable_without_effect_worker() {
        let entries = vec![(
            sample_record(1, "only", 10),
            ClipboardRepresentations::from_plain_text("only"),
        )];
        let mut fixture =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.applied_search()
                .is_some_and(|applied| applied.page.items.len() == 1)
        }));
        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("移动焦点应成功");
        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交选择应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.has_pending_foreground_restore()
        }));
        assert!(fixture.host.drive_pending_foreground_restore());
        assert!(pump_until(&mut fixture.host, |host| {
            !host.has_pending_selection()
        }));

        assert!(fixture.host.view().quick_picker_visible);
        assert!(!fixture.host.view().library_visible);
        assert_eq!(fixture.auto_paste_calls.load(Ordering::SeqCst), 0);
        assert!(fixture.host.take_host_wake_request());
        let status = fixture
            .host
            .view()
            .ui
            .status_message
            .as_deref()
            .expect("自动粘贴不可用应显示状态提示");
        assert!(status.contains("自动粘贴失败"));
        assert!(status.contains("当前平台未接入自动粘贴后端"));
    }

    /// 验证新搜索输入后旧查询结果按查询标识丢弃
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_discards_stale_search_after_new_query() {
        let entries = vec![
            (
                sample_record(1, "first", 10),
                ClipboardRepresentations::from_plain_text("first"),
            ),
            (
                sample_record(2, "second", 20),
                ClipboardRepresentations::from_plain_text("second"),
            ),
        ];
        let mut fixture =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        fixture.host.dispatch_pending();
        let first_query_id = fixture
            .host
            .current_query_id()
            .expect("首次搜索应有查询标识");
        fixture
            .host
            .dispatch_input(ShellInput::TextInput("second".into()))
            .expect("输入搜索文本应成功");
        let second_query_id = fixture
            .host
            .current_query_id()
            .expect("更新搜索应有新的查询标识");
        assert_ne!(first_query_id, second_query_id);
        assert!(pump_until(&mut fixture.host, |host| {
            host.applied_search().is_some_and(|applied| {
                applied.query_id == second_query_id && applied.query.text == "second"
            })
        }));
        let applied = fixture
            .host
            .applied_search()
            .expect("最终应应用最新查询结果");
        assert_ne!(applied.query_id, first_query_id);
        assert_eq!(fixture.host.current_query_id(), Some(applied.query_id));
    }

    /// 验证历史修订号变化后重新查询并同步固定状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_refreshes_search_after_revision_change() {
        let entries = vec![
            (
                sample_record(1, "first", 10),
                ClipboardRepresentations::from_plain_text("first"),
            ),
            (
                sample_record(2, "second", 20),
                ClipboardRepresentations::from_plain_text("second"),
            ),
        ];
        let mut fixture =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        fixture.host.dispatch_pending();
        fixture
            .host
            .submit_command(CaptureStorageCommand::TogglePinned { id: 1 })
            .expect("切换固定命令应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.history_revision() >= 1
                && host.applied_search().is_some_and(|applied| {
                    applied.revision == host.history_revision()
                        && applied
                            .page
                            .items
                            .iter()
                            .any(|record| record.id == 1 && record.pinned)
                })
        }));
        assert_eq!(
            fixture
                .host
                .applied_search()
                .map(|applied| applied.revision),
            Some(fixture.host.history_revision())
        );
    }

    /// 验证 Library 焦点详情缓存加载并在修订号变化后刷新
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_loads_library_details_and_refreshes_after_revision_change() {
        let first_representations = ClipboardRepresentations::from_plain_text("first");
        let second_representations = ClipboardRepresentations::from_plain_text("second");
        let entries = vec![
            (sample_record(1, "first", 10), first_representations.clone()),
            (
                sample_record(2, "second", 20),
                second_representations.clone(),
            ),
        ];
        let mut fixture =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);
        fixture
            .host
            .request_open_library()
            .expect("打开 Library 应成功");
        assert!(fixture.host.view().library_visible);
        assert!(!fixture.host.view().quick_picker_visible);
        assert!(pump_until(&mut fixture.host, |host| {
            host.view().library.results.len() == 2 && host.applied_search().is_some()
        }));
        assert!(fixture.host.library_preview_representations().is_none());

        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("移动 Library 焦点应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.library_preview_representations().is_some()
        }));
        let focused_id = fixture.host.view().library.results[0].id;
        let expected = if focused_id == 1 {
            &first_representations
        } else {
            &second_representations
        };
        assert_eq!(
            fixture.host.library_preview_representations().as_ref(),
            Some(expected)
        );

        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::TogglePinned))
            .expect("切换 Library 固定状态应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.history_revision() >= 1
                && host
                    .applied_search()
                    .is_some_and(|applied| applied.revision == host.history_revision())
                && host
                    .projection()
                    .library_preview()
                    .is_some_and(|preview| preview.revision == host.history_revision())
                && host.library_preview_representations().is_some()
        }));
    }

    /// 验证暂停采集在 actor 确认前不改变界面状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_pause_waits_for_actor_confirmation() {
        let mut fixture = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        fixture
            .host
            .dispatch_tray(TrayCommand::PauseCapture)
            .expect("暂停采集命令应成功");
        assert!(fixture.host.pause_gate().snapshot().is_paused());
        assert!(fixture
            .host
            .projection()
            .pending_pause_request_id()
            .is_some());
        assert!(!fixture.host.view().capture_paused);
        assert!(pump_until(&mut fixture.host, |host| {
            host.view().capture_paused
        }));
        assert!(fixture
            .host
            .projection()
            .pending_pause_request_id()
            .is_none());

        fixture
            .host
            .dispatch_tray(TrayCommand::PauseCapture)
            .expect("恢复采集命令应成功");
        assert!(!fixture.host.pause_gate().snapshot().is_paused());
        assert!(pump_until(&mut fixture.host, |host| {
            !host.view().capture_paused
        }));
        assert!(fixture
            .host
            .projection()
            .pending_pause_request_id()
            .is_none());
    }

    /// 验证关闭请求与释放宿主不会阻塞调用线程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_shutdown_and_drop_do_not_block() {
        let fixture = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        let started = Instant::now();
        let TestHost { mut host, .. } = fixture;
        host.request_shutdown();
        assert!(!host.view().running);
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(host);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// 验证宿主在关闭开始且等待 worker 前只执行一次关闭通知
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_invokes_shutdown_hook_once_before_waiting_for_workers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_shutdown_hook(move || {
            hook_calls.fetch_add(1, Ordering::SeqCst);
        });

        host.request_shutdown();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        host.request_shutdown();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(host);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// 验证宿主释放会等待 actor、剪贴板 worker 与自动粘贴 worker 线程退出
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_drop_joins_actor_clipboard_and_effect_workers() {
        let actor_dropped = Arc::new(AtomicBool::new(false));
        let observer_dropped = Arc::new(AtomicBool::new(false));
        let clipboard_dropped = Arc::new(AtomicBool::new(false));
        let effect_dropped = Arc::new(AtomicBool::new(false));
        let pause_gate = ClipboardPauseGate::new();
        let clipboard_worker = ClipboardIoWorker::spawn(
            DropFlagObserver {
                dropped: Arc::clone(&observer_dropped),
            },
            DropFlagClipboard {
                dropped: Arc::clone(&clipboard_dropped),
            },
            pause_gate.clone(),
        )
        .expect("测试剪贴板 worker 应可启动");
        let effect_worker = PasteEffectWorker::spawn(DropFlagAutoPaste {
            dropped: Arc::clone(&effect_dropped),
        })
        .expect("测试效果线程应可启动");
        let core = CaptureStorageCore::new(FakeHistory::default())
            .with_pause_gate(pause_gate)
            .with_thumbnail(DropFlagThumbnail {
                dropped: Arc::clone(&actor_dropped),
            });
        let actor = CaptureStorageActor::spawn(core).expect("测试 actor 应可启动");
        let host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            Some(effect_worker),
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        );

        drop(host);

        assert!(actor_dropped.load(Ordering::SeqCst));
        assert!(observer_dropped.load(Ordering::SeqCst));
        assert!(clipboard_dropped.load(Ordering::SeqCst));
        assert!(effect_dropped.load(Ordering::SeqCst));
    }

    /// 验证剪贴板平台轮询阻塞时宿主释放仍在关闭时限内返回
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_drop_is_bounded_when_clipboard_poll_blocks() {
        /// 阻塞剪贴板轮询直到测试放行的观察端口
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-29
        struct BlockingObserver {
            entered: mpsc::Sender<()>,
            release: Arc<Mutex<mpsc::Receiver<()>>>,
        }

        impl ClipboardObservationPort for BlockingObserver {
            /// 通知已进入轮询并阻塞到测试释放
            ///
            /// @return 释放后返回没有新观察
            fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
                let _ = self.entered.send(());
                let guard = self.release.lock().expect("测试释放锁不应失败");
                let _ = guard.recv();
                Ok(None)
            }
        }

        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker = ClipboardIoWorker::spawn(
            BlockingObserver {
                entered: entered_sender,
                release: Arc::new(Mutex::new(release_receiver)),
            },
            clipboard,
            pause_gate.clone(),
        )
        .expect("测试剪贴板 worker 应可启动");
        let actor = CaptureStorageActor::spawn(
            CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate),
        )
        .expect("测试 actor 应可启动");
        let host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        );
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("剪贴板 worker 应进入阻塞轮询");

        let (done_sender, done_receiver) = mpsc::channel();
        let drop_thread = thread::spawn(move || {
            let started = Instant::now();
            drop(host);
            let _ = done_sender.send(started.elapsed());
        });
        let result = done_receiver.recv_timeout(Duration::from_secs(1));
        let _ = release_sender.send(());
        drop(release_sender);
        let elapsed = result.expect("宿主释放应在关闭时限内返回");
        drop_thread.join().expect("宿主释放线程不应 panic");
        assert!(elapsed < Duration::from_secs(1));
    }

    /// 验证 actor 捕获队列暂满时宿主暂存单条事件并在释放后按序无丢失投递
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn async_host_holds_clipboard_event_when_capture_queue_full_and_delivers_in_order() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHostHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let (ready_sender, ready_receiver) = mpsc::channel();
        let script = VecDeque::from([
            ClipboardObservation::new("capture2", None, 2),
            ClipboardObservation::new("capture3", None, 3),
            ClipboardObservation::new("capture4", None, 4),
        ]);
        let observer = ScriptedHostObserver {
            script,
            ready: ready_sender,
            ready_sent: false,
        };
        let mut host =
            spawn_host_with_capture_budget(CaptureStorageCore::new(history), observer, 8);
        ready_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("worker 应已产生三条待投递事件");

        host.dispatch_clipboard_event(observed_clipboard_event(1, "capture1"))
            .expect("首条捕获应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条捕获应进入处理");
        assert_eq!(
            host.actor
                .as_ref()
                .expect("宿主应持有 actor")
                .queued_capture_bytes(),
            0
        );

        host.dispatch_pending();
        assert!(matches!(
            host.pending_clipboard_event.as_deref(),
            Some(ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Observed { observation, .. }),
                ..
            }) if observation.plain_text() == "capture3"
        ));
        assert_eq!(
            host.actor
                .as_ref()
                .expect("宿主应持有 actor")
                .queued_capture_bytes(),
            8
        );
        assert!(host.ui_events.is_empty());

        release_sender.send(()).expect("应释放首条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第二条捕获应进入处理");
        host.dispatch_pending();
        assert!(matches!(
            host.pending_clipboard_event.as_deref(),
            Some(ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Observed { observation, .. }),
                ..
            }) if observation.plain_text() == "capture4"
        ));

        release_sender.send(()).expect("应释放第二条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第三条捕获应进入处理");
        host.dispatch_pending();
        assert!(host.pending_clipboard_event.is_none());

        release_sender.send(()).expect("应释放第三条捕获");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第四条捕获应进入处理");
        host.dispatch_pending();
        release_sender.send(()).expect("应释放第四条捕获");
        assert!(pump_until(&mut host, |host| host.history_revision() == 4));

        let actor = host.actor.as_ref().expect("宿主应持有 actor");
        assert_eq!(actor.queued_capture_bytes(), 0);
        assert!(actor.peak_capture_queue_bytes() <= 8);
        let events = host.take_ui_events();
        assert!(!events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Error { code }
                    if *code == ErrorCode::CaptureActorCaptureQueueFull
            )
        }));
        let delivered = events
            .into_iter()
            .filter_map(|event| match event {
                UiEvent::ClipboardAdded(record) => Some(record.preview),
                UiEvent::ClipboardUpdated(record) => Some(record.preview),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            delivered,
            vec!["capture1", "capture2", "capture3", "capture4"]
        );
    }

    /// 验证关闭时清理挂起剪贴板事件并在放行后快速完成有界回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn async_host_shutdown_clears_pending_clipboard_event_and_exits_bounded() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let history = GatedHostHistory {
            inner: FakeHistory::default(),
            entered: entered_sender,
            release: release_receiver,
        };
        let mut host =
            spawn_host_with_capture_budget(CaptureStorageCore::new(history), IdleObserver, 8);

        host.dispatch_clipboard_event(observed_clipboard_event(1, "capture1"))
            .expect("首条捕获应入队");
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首条捕获应进入处理");
        host.dispatch_clipboard_event(observed_clipboard_event(2, "capture2"))
            .expect("第二条捕获应占满预算");
        host.dispatch_clipboard_event(observed_clipboard_event(3, "capture3"))
            .expect("队列满时第三条捕获应进入挂起槽");
        assert!(host.pending_clipboard_event.is_some());
        assert!(host.ui_events.is_empty());

        host.request_shutdown();
        assert!(host.pending_clipboard_event.is_none());
        release_sender.send(()).expect("应释放首条捕获");
        release_sender.send(()).expect("应释放第二条捕获");
        let started = Instant::now();
        drop(host);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// 验证自动粘贴失败时保留选择器、刷新排序并请求宿主唤醒
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_host_auto_paste_failure_keeps_picker_and_wakes_host() {
        let entries = vec![(
            sample_record(1, "only", 10),
            ClipboardRepresentations::from_plain_text("only"),
        )];
        let (auto_paste, auto_paste_calls) = RecordingAutoPaste::failing(
            "auto_paste_failed",
            "未获得 macOS Accessibility 辅助功能权限",
        );
        let mut fixture = spawn_test_host(
            entries,
            FakeDeferredForeground::new("editor"),
            Some(auto_paste),
            true,
        );
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.applied_search()
                .is_some_and(|applied| applied.page.items.len() == 1)
        }));
        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("移动焦点应成功");
        fixture
            .host
            .dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交选择应成功");
        assert!(pump_until(&mut fixture.host, |host| {
            host.has_pending_foreground_restore()
        }));
        assert!(fixture.host.drive_pending_foreground_restore());
        assert!(pump_until(&mut fixture.host, |host| {
            !host.has_pending_selection()
        }));

        assert!(fixture.host.view().quick_picker_visible);
        assert!(!fixture.host.view().library_visible);
        assert_eq!(auto_paste_calls.load(Ordering::SeqCst), 1);
        assert!(fixture.host.take_host_wake_request());
        let status = fixture
            .host
            .view()
            .ui
            .status_message
            .as_deref()
            .expect("自动粘贴失败应显示状态提示");
        assert!(status.contains("自动粘贴失败"));
        assert!(status.contains("未获得 macOS Accessibility 辅助功能权限"));
    }

    /// 验证关闭快速选择器会挂起恢复、拒绝过期驱动结果并完成原前台恢复
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn close_quick_picker_restores_foreground_and_ignores_stale_generation() {
        let mut fixture = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        fixture
            .host
            .request_close_quick_picker()
            .expect("关闭快速选择器应成功");

        assert!(!fixture.host.view().quick_picker_visible);
        assert_eq!(fixture.foreground.begin_calls(), 1);
        assert_eq!(
            fixture.foreground.pending_target().as_deref(),
            Some("editor")
        );
        assert!(fixture.host.has_pending_foreground_restore());
        assert!(!fixture
            .host
            .apply_foreground_restore_drive_result(1, Ok(())));
        assert!(fixture.host.has_pending_foreground_restore());
        assert_eq!(fixture.foreground.drive_calls(), 0);

        assert!(fixture.host.drive_pending_foreground_restore());
        assert_eq!(fixture.foreground.drive_calls(), 1);
        assert!(!fixture.host.has_pending_foreground_restore());
        assert!(!fixture.host.take_host_wake_request());
        assert!(fixture.host.take_ui_events().is_empty());
    }

    /// 验证关闭快速选择器的恢复失败只投影错误并唤醒宿主，不阻塞关闭
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn close_quick_picker_restore_failure_reports_error_and_wakes_host() {
        let mut fixture = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        fixture
            .host
            .request_open_quick_picker()
            .expect("打开快速选择器应成功");
        fixture
            .host
            .request_close_quick_picker()
            .expect("关闭快速选择器应成功");
        fixture.foreground.fail_next_drive(PortError::new(
            "foreground_restore_failed",
            "原前台应用恢复失败",
        ));

        assert!(fixture.host.drive_pending_foreground_restore());
        assert!(!fixture.host.view().quick_picker_visible);
        assert!(!fixture.host.has_pending_foreground_restore());
        assert_eq!(fixture.foreground.cancel_calls(), 1);
        assert_eq!(
            fixture.host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::ForegroundRestoreFailed,
            }]
        );
        assert!(fixture.host.take_host_wake_request());
    }

    /// 验证能力明确不可用时关闭快速选择器直接报告恢复失败
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn close_quick_picker_reports_unavailable_foreground_without_restore_attempt() {
        let capabilities = SharedFakeCapabilities::available();
        capabilities.set_status(
            "foreground_window",
            CapabilityStatus::Unavailable {
                reason:
                    lumaclip_application::CapabilityUnavailableReason::ForegroundRestoreUnavailable,
            },
        );
        let TestHost {
            mut host,
            foreground,
            ..
        } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_capabilities(capabilities);
        host.request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert!(host.take_ui_events().is_empty());

        host.request_close_quick_picker()
            .expect("关闭快速选择器应成功");

        assert!(!host.view().quick_picker_visible);
        assert_eq!(foreground.begin_calls(), 0);
        assert!(!host.has_pending_foreground_restore());
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::ForegroundRestoreFailed,
            }]
        );
        assert!(host.take_host_wake_request());
    }

    /// 验证主题、语言与减少动效设置更新投影并持久化到设置文件
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn settings_persist_theme_locale_and_reduced_motion() {
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_settings_store(store.clone(), AppSettings::default());

        host.dispatch_tray(TrayCommand::SetTheme(ThemeMode::Dark))
            .expect("设置主题应成功");
        host.dispatch_tray(TrayCommand::SetLocale(Locale::EnUs))
            .expect("设置语言应成功");
        host.dispatch_tray(TrayCommand::SetReducedMotion { enabled: true })
            .expect("设置减少动效应成功");

        assert_eq!(host.view().ui.theme_mode, ThemeMode::Dark);
        assert_eq!(host.view().ui.locale, Locale::EnUs);
        assert!(host.view().ui.motion.reduced);
        assert_eq!(host.settings.theme, SettingsThemeMode::Dark);
        assert_eq!(host.settings.locale, SettingsLocale::EnUs);
        assert!(host.settings.reduced_motion);
        let loaded = store.load();
        assert!(!loaded.is_degraded());
        assert_eq!(loaded.settings.theme, SettingsThemeMode::Dark);
        assert_eq!(loaded.settings.locale, SettingsLocale::EnUs);
        assert!(loaded.settings.reduced_motion);
        assert!(host.take_ui_events().is_empty());
    }

    /// 验证关闭自动粘贴会同步投影、actor 与设置文件且选择流程不再触发粘贴
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn auto_paste_toggle_updates_actor_and_settings_file() {
        let entries = vec![(
            sample_record(1, "only", 10),
            ClipboardRepresentations::from_plain_text("only"),
        )];
        let (auto_paste, auto_paste_calls) = RecordingAutoPaste::succeeding();
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let TestHost {
            mut host,
            clipboard_writes,
            ..
        } = spawn_test_host(
            entries,
            FakeDeferredForeground::new("editor"),
            Some(auto_paste),
            true,
        );
        host = host.with_settings_store(store.clone(), AppSettings::default());

        host.dispatch_tray(TrayCommand::SetAutoPaste { enabled: false })
            .expect("关闭自动粘贴应成功");
        assert!(!host.view().auto_paste_enabled);
        assert!(!host.settings.auto_paste_enabled);
        assert!(!store.load().settings.auto_paste_enabled);

        host.request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert!(pump_until(&mut host, |host| {
            host.applied_search()
                .is_some_and(|applied| applied.page.items.len() == 1)
        }));
        host.dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("移动焦点应成功");
        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交选择应成功");
        assert!(pump_until(&mut host, |host| {
            host.has_pending_foreground_restore()
        }));
        assert!(host.drive_pending_foreground_restore());
        assert!(pump_until(&mut host, |host| {
            !host.has_pending_selection()
        }));

        assert_eq!(auto_paste_calls.load(Ordering::SeqCst), 0);
        assert!(clipboard_writes
            .lock()
            .expect("写回记录锁不应失败")
            .iter()
            .any(|(id, _)| *id == 1));
        assert!(!host.view().quick_picker_visible);
    }

    /// 验证设置写入失败时保留内存值并投影脱敏错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn settings_write_failure_keeps_memory_value_and_reports_sanitized_error() {
        let temp = TempSettingsDir::new();
        let store = temp.blocking_store();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_settings_store(store, AppSettings::default());

        host.dispatch_tray(TrayCommand::SetTheme(ThemeMode::Light))
            .expect("主题更新应保留在内存中");

        assert_eq!(host.view().ui.theme_mode, ThemeMode::Light);
        assert_eq!(host.settings.theme, SettingsThemeMode::Light);
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::SettingsWriteFailed,
            }]
        );
        assert!(host
            .view()
            .ui
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains(ErrorCode::SettingsWriteFailed.as_str())));
    }

    /// 验证更换快捷键会注销旧值、注册新值并同步投影与设置文件
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn hotkey_replacement_updates_registration_projection_and_settings() {
        let old = "Ctrl+Alt+L";
        let new = "Ctrl+Alt+K";
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let initial = AppSettings {
            hotkey: Some(old.into()),
            ..Default::default()
        };
        store.save(&initial).expect("初始设置应可保存");
        let hotkey = FakeGlobalHotkey::default();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_settings_store(store.clone(), initial)
            .with_hotkey(hotkey.clone(), Some(old.into()));
        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");

        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: new.into(),
        })
        .expect("更换快捷键应成功");

        assert_eq!(*hotkey.unregisters.lock().expect("注销记录锁不应失败"), 1);
        assert_eq!(
            *hotkey.registrations.lock().expect("注册记录锁不应失败"),
            vec![new.to_string()]
        );
        assert_eq!(host.registered_hotkey.as_deref(), Some(new));
        assert_eq!(host.view().ui.registered_hotkey, new);
        assert!(!host.view().ui.hotkey_input_active);
        assert!(host.view().ui.hotkey_draft.is_empty());
        assert_eq!(host.settings.hotkey.as_deref(), Some(new));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some(new));
        assert!(host.take_ui_events().is_empty());
    }

    /// 验证新快捷键注册失败时会恢复旧快捷键并报告稳定错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn hotkey_registration_failure_restores_previous_shortcut() {
        let old = "Ctrl+Alt+L";
        let new = "Ctrl+Alt+K";
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let initial = AppSettings {
            hotkey: Some(old.into()),
            ..Default::default()
        };
        store.save(&initial).expect("初始设置应可保存");
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
            Ok(()),
        ]);
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_settings_store(store.clone(), initial)
            .with_hotkey(hotkey.clone(), Some(old.into()));

        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: new.into(),
        })
        .expect("快捷键冲突应作为事件报告");

        assert_eq!(*hotkey.unregisters.lock().expect("注销记录锁不应失败"), 1);
        assert_eq!(
            *hotkey.registrations.lock().expect("注册记录锁不应失败"),
            vec![new.to_string(), old.to_string()]
        );
        assert_eq!(host.registered_hotkey.as_deref(), Some(old));
        assert_eq!(host.view().ui.registered_hotkey, old);
        assert_eq!(host.settings.hotkey.as_deref(), Some(old));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some(old));
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyConflict,
            }]
        );
    }

    /// 验证新快捷键注册失败且旧快捷键恢复失败时清除已注册投影并保留录入草稿
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn hotkey_registration_and_restore_failure_clears_registered_projection() {
        let old = "Ctrl+Alt+L";
        let new = "Ctrl+Alt+K";
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let initial = AppSettings {
            hotkey: Some(old.into()),
            ..Default::default()
        };
        store.save(&initial).expect("初始设置应可保存");
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
            Err(PortError::new(
                "hotkey_registration_failed",
                "无法恢复原快捷键",
            )),
        ]);
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_settings_store(store.clone(), initial)
            .with_hotkey(hotkey.clone(), Some(old.into()));
        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");
        host.dispatch_input(ShellInput::TextInput(new.into()))
            .expect("输入快捷键应成功");

        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("注册与恢复失败应作为事件报告");

        assert_eq!(*hotkey.unregisters.lock().expect("注销记录锁不应失败"), 1);
        assert_eq!(
            *hotkey.registrations.lock().expect("注册记录锁不应失败"),
            vec![new.to_string(), old.to_string()]
        );
        assert_eq!(host.registered_hotkey, None);
        assert_eq!(host.view().ui.registered_hotkey, "");
        assert!(host.view().ui.hotkey_input_active);
        assert_eq!(host.view().ui.hotkey_draft, new);
        assert_eq!(host.settings.hotkey.as_deref(), Some(old));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some(old));
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyConflict,
            }]
        );

        host.dispatch_input(ShellInput::Key(KeyInput::Escape))
            .expect("取消录入应成功");
        assert!(!host.view().ui.hotkey_input_active);
        assert!(host.view().ui.hotkey_draft.is_empty());
        assert_eq!(host.view().ui.registered_hotkey, "");
        assert_eq!(host.registered_hotkey, None);
        assert_eq!(host.settings.hotkey.as_deref(), Some(old));
    }

    /// 验证快捷键注册成功但设置写入失败时保留新注册值并保留错误提示
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn hotkey_persistence_failure_keeps_registration_and_error_status() {
        let old = "Ctrl+Alt+L";
        let new = "Ctrl+Alt+K";
        let temp = TempSettingsDir::new();
        let store = temp.blocking_store();
        let initial = AppSettings {
            hotkey: Some(old.into()),
            ..Default::default()
        };
        let hotkey = FakeGlobalHotkey::default();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_settings_store(store, initial)
            .with_hotkey(hotkey.clone(), Some(old.into()));
        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");
        host.dispatch_input(ShellInput::TextInput(new.into()))
            .expect("输入快捷键应成功");
        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("确认快捷键应完成注册");

        assert_eq!(host.registered_hotkey.as_deref(), Some(new));
        assert_eq!(host.settings.hotkey.as_deref(), Some(new));
        assert_eq!(host.view().ui.registered_hotkey, new);
        assert!(!host.view().ui.hotkey_input_active);
        assert!(host.view().ui.hotkey_draft.is_empty());
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::SettingsWriteFailed,
            }]
        );
        let status = host
            .view()
            .ui
            .status_message
            .as_deref()
            .expect("写入失败应保留状态提示");
        assert!(status.contains(ErrorCode::SettingsWriteFailed.as_str()));
        assert!(!status.contains("全局快捷键已更新"));
    }

    /// 验证空快捷键返回稳定错误且不调用平台注册端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn empty_hotkey_reports_invalid_without_registering() {
        let old = "Ctrl+Alt+L";
        let hotkey = FakeGlobalHotkey::default();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_hotkey(hotkey.clone(), Some(old.into()));
        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");
        host.dispatch_input(ShellInput::TextInput("   ".into()))
            .expect("输入空白快捷键应成功");

        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("空快捷键应作为事件报告");

        assert!(host.view().ui.hotkey_input_active);
        assert_eq!(*hotkey.unregisters.lock().expect("注销记录锁不应失败"), 0);
        assert!(hotkey
            .registrations
            .lock()
            .expect("注册记录锁不应失败")
            .is_empty());
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyInvalid,
            }]
        );
    }

    /// 验证相同快捷键不重新注册，只补齐缺失的设置持久化
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn unchanged_hotkey_only_persists_settings() {
        let shortcut = "Ctrl+Alt+L";
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let hotkey = FakeGlobalHotkey::default();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_settings_store(store.clone(), AppSettings::default())
            .with_hotkey(hotkey.clone(), Some(shortcut.into()));
        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");

        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: shortcut.into(),
        })
        .expect("相同快捷键应只持久化设置");

        assert_eq!(*hotkey.unregisters.lock().expect("注销记录锁不应失败"), 0);
        assert!(hotkey
            .registrations
            .lock()
            .expect("注册记录锁不应失败")
            .is_empty());
        assert_eq!(host.settings.hotkey.as_deref(), Some(shortcut));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some(shortcut));
        assert!(!host.view().ui.hotkey_input_active);
        assert!(host.take_ui_events().is_empty());
    }

    /// 验证打开三个表面与更换快捷键后都会读取最新能力快照
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn capability_refresh_reads_latest_snapshot_on_surface_changes_and_hotkey_update() {
        let capabilities = SharedFakeCapabilities::available();
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host
            .with_hotkey(FakeGlobalHotkey::default(), None)
            .with_capabilities(capabilities.clone());

        let auto_paste_unavailable = CapabilityStatus::Unavailable {
            reason:
                lumaclip_application::CapabilityUnavailableReason::AutoPastePermissionUnavailable,
        };
        capabilities.set_status("auto_paste", auto_paste_unavailable);
        host.request_open_quick_picker()
            .expect("打开快速选择器应成功");
        assert_eq!(host.view().capabilities, capabilities.snapshot());
        assert_eq!(host.view().capabilities.auto_paste, auto_paste_unavailable);

        let clipboard_unavailable = CapabilityStatus::Unavailable {
            reason:
                lumaclip_application::CapabilityUnavailableReason::ClipboardPermissionUnavailable,
        };
        capabilities.set_status("clipboard", clipboard_unavailable);
        host.request_open_library().expect("打开 Library 应成功");
        assert_eq!(host.view().capabilities, capabilities.snapshot());
        assert_eq!(host.view().capabilities.clipboard, clipboard_unavailable);

        let foreground_unavailable = CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::ForegroundRestoreUnavailable,
        };
        capabilities.set_status("foreground_window", foreground_unavailable);
        host.dispatch_tray(TrayCommand::OpenSettings)
            .expect("打开设置应成功");
        assert_eq!(host.view().capabilities, capabilities.snapshot());
        assert_eq!(
            host.view().capabilities.foreground_window,
            foreground_unavailable
        );

        let hotkey_unavailable = CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::HotkeyUnavailable,
        };
        capabilities.set_status("global_hotkey", hotkey_unavailable);
        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: "Ctrl+Alt+K".into(),
        })
        .expect("更换快捷键应成功");
        assert_eq!(host.view().capabilities, capabilities.snapshot());
        assert_eq!(host.view().capabilities.global_hotkey, hotkey_unavailable);
    }

    /// 验证外部服务事件进入投影与可消费事件队列且只取走一次
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn apply_service_event_projects_and_exposes_event_once() {
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        let revision = host.projection_revision();
        let event = UiEvent::Error {
            code: ErrorCode::SettingsReadFailed,
        };

        host.apply_service_event(event.clone());

        assert!(host.projection_revision() > revision);
        assert_eq!(host.take_ui_events(), vec![event]);
        assert!(host.take_ui_events().is_empty());
        assert!(host
            .view()
            .ui
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains("settings_read_failed")));
    }

    /// 验证从已加载设置构造投影时正确映射主题、语言、动效与快捷键
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn projection_from_settings_maps_ui_and_registration_state() {
        let settings = AppSettings {
            auto_paste_enabled: false,
            theme: SettingsThemeMode::Dark,
            locale: SettingsLocale::EnUs,
            reduced_motion: true,
            hotkey: Some("Ctrl+Alt+L".into()),
            auto_check_updates: true,
        };
        let capabilities = PlatformCapabilities::available();

        let projection =
            ShellProjection::from_settings(&settings, capabilities.clone(), Some("Ctrl+Alt+L"));

        assert!(projection.view().running);
        assert!(!projection.view().auto_paste_enabled);
        assert_eq!(projection.view().ui.theme_mode, ThemeMode::Dark);
        assert_eq!(projection.view().ui.locale, Locale::EnUs);
        assert!(projection.view().ui.motion.reduced);
        assert_eq!(projection.view().ui.registered_hotkey, "Ctrl+Alt+L");
        assert_eq!(projection.view().capabilities, capabilities);
    }

    /// 验证后台启动阶段写入共享队列的事件会在下一次 tick 进入投影与事件出口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn shared_startup_events_drain_into_projection_and_ui_events() {
        let queue = Arc::new(Mutex::new(vec![UiEvent::Error {
            code: ErrorCode::HistoryReadFailed,
        }]));
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_shared_events(Arc::clone(&queue));

        host.dispatch_pending();

        assert!(queue.lock().expect("共享事件锁不应失败").is_empty());
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HistoryReadFailed,
            }]
        );
        assert!(host.take_ui_events().is_empty());
        assert_eq!(
            host.view().ui.status_message.as_deref(),
            Some("无法读取剪切板历史")
        );
    }

    /// 验证 actor 启动闭包写入的恢复事件由宿主异步消费且不残留
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn actor_startup_events_are_consumed_without_residue() {
        let queue = Arc::new(Mutex::new(Vec::new()));
        let actor_queue = Arc::clone(&queue);
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker =
            ClipboardIoWorker::spawn(IdleObserver, clipboard, pause_gate.clone())
                .expect("测试剪贴板 worker 应可启动");
        let actor = CaptureStorageActor::spawn_with(move || {
            actor_queue
                .lock()
                .expect("共享事件队列锁不应失败")
                .push(UiEvent::Error {
                    code: ErrorCode::HistoryReadFailed,
                });
            Ok(CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate))
        })
        .expect("测试 actor 应可启动");
        let mut host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        )
        .with_shared_events(Arc::clone(&queue));

        assert!(pump_until(&mut host, |host| {
            host.view().ui.status_message.as_deref() == Some("无法读取剪切板历史")
        }));
        assert!(queue.lock().expect("共享事件队列锁不应失败").is_empty());
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HistoryReadFailed,
            }]
        );

        host.dispatch_pending();
        assert!(host.take_ui_events().is_empty());
        assert!(queue.lock().expect("共享事件队列锁不应失败").is_empty());
    }

    /// 验证 actor 就绪后宿主无需人工命令即可自动推进全部缩略图恢复
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn thumbnail_recovery_advances_automatically_until_complete() {
        let entries = vec![image_entry(1), image_entry(2)];
        let expected_keys = entries
            .iter()
            .map(|(_, representations)| {
                ThumbnailCache::key_for_representations(representations)
                    .expect("图片条目应具有缩略图缓存键")
            })
            .collect::<Vec<_>>();
        let thumbnail = FakeThumbnail::default();
        let observations = Arc::clone(&thumbnail.observations);
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker =
            ClipboardIoWorker::spawn(IdleObserver, clipboard, pause_gate.clone())
                .expect("测试剪贴板 worker 应可启动");
        let core = CaptureStorageCore::new(FakeHistory::with_stored_entries(entries))
            .with_pause_gate(pause_gate)
            .with_thumbnail(thumbnail)
            .with_thumbnail_recovery_budget(1, usize::MAX);
        let actor = CaptureStorageActor::spawn_with(move || Ok(core))
            .expect("测试 actor 应可启动并发布就绪输出");
        let mut host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        );

        assert!(pump_until(&mut host, |host| {
            host.projection().thumbnail_keys().len() == 2 && !host.has_pending_thumbnail_recovery()
        }));

        assert_eq!(observations.lock().expect("缩略图观察锁不应失败").len(), 2);
        for key in expected_keys {
            assert!(host
                .projection()
                .thumbnail_keys()
                .values()
                .any(|projected| projected == &key));
        }
        assert!(!host.has_pending_thumbnail_recovery());
        assert!(host.take_ui_events().is_empty());
    }

    /// 按脚本返回缩略图调度结果的测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct ScriptedHostThumbnail {
        /// 实时捕获调度按顺序消费的结果
        schedule_results: Arc<Mutex<VecDeque<Result<(), PortError>>>>,
        /// 恢复调度按顺序消费的结果
        recovery_results: Arc<Mutex<VecDeque<Result<(), PortError>>>>,
    }

    impl ScriptedHostThumbnail {
        /// 创建按脚本返回调度结果的缩略图端口
        ///
        /// @param schedule_results 实时捕获调度结果脚本
        /// @param recovery_results 恢复调度结果脚本
        /// @return 新的缩略图测试端口
        fn new(
            schedule_results: Vec<Result<(), PortError>>,
            recovery_results: Vec<Result<(), PortError>>,
        ) -> Self {
            Self {
                schedule_results: Arc::new(Mutex::new(schedule_results.into())),
                recovery_results: Arc::new(Mutex::new(recovery_results.into())),
            }
        }
    }

    impl ThumbnailPort for ScriptedHostThumbnail {
        /// 忽略同步缩略图生成请求
        ///
        /// @param _observation 普通剪贴板观察结果
        /// @return 始终返回成功
        fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
            Ok(())
        }

        /// 按脚本返回实时捕获的缩略图调度结果
        ///
        /// @param _observation 普通剪贴板观察结果
        /// @return 脚本中的下一个调度结果
        fn schedule(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
            self.schedule_results
                .lock()
                .expect("缩略图调度脚本锁不应失败")
                .pop_front()
                .unwrap_or(Ok(()))
        }

        /// 按脚本返回恢复阶段的缩略图调度结果
        ///
        /// @param _observation 需要恢复的剪贴板观察结果
        /// @return 脚本中的下一个恢复结果
        fn schedule_recovery(
            &mut self,
            _observation: &ClipboardObservation,
        ) -> Result<(), PortError> {
            self.recovery_results
                .lock()
                .expect("缩略图恢复脚本锁不应失败")
                .pop_front()
                .unwrap_or(Ok(()))
        }
    }

    /// 使用自定义缩略图端口启动异步宿主
    ///
    /// @param entries 预置历史条目及其内容表示
    /// @param thumbnail 注入的缩略图端口
    /// @return 使用真实 actor 与剪贴板 worker 的异步宿主
    fn spawn_host_with_thumbnail<T>(
        entries: Vec<(ClipRecord, ClipboardRepresentations)>,
        thumbnail: T,
    ) -> AsyncResidentHost
    where
        T: ThumbnailPort + 'static,
    {
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker =
            ClipboardIoWorker::spawn(IdleObserver, clipboard, pause_gate.clone())
                .expect("测试剪贴板 worker 应可启动");
        let core = CaptureStorageCore::new(FakeHistory::with_stored_entries(entries))
            .with_pause_gate(pause_gate)
            .with_thumbnail(thumbnail);
        let actor = CaptureStorageActor::spawn(core).expect("测试 actor 应可启动");
        AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        )
    }

    /// 验证撤销删除后的缩略图恢复失败会进入界面事件与状态提示且只报告一次
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_reports_thumbnail_recovery_failure_after_undo_delete() {
        let thumbnail = ScriptedHostThumbnail::new(
            Vec::new(),
            vec![Err(PortError::new("thumbnail_queue_full", "恢复队列已满"))],
        );
        let mut host = spawn_host_with_thumbnail(vec![image_entry(1)], thumbnail);
        host.submit_command(CaptureStorageCommand::Delete { id: 1 })
            .expect("删除图片条目应成功入队");
        assert!(pump_until(&mut host, |host| {
            host.view().ui.picker.delete_undo_available
        }));
        let _ = host.take_ui_events();

        host.submit_command(CaptureStorageCommand::UndoDelete)
            .expect("撤销删除应成功入队");
        assert!(pump_until(&mut host, |host| {
            host.history_revision() == 2 && !host.view().ui.picker.delete_undo_available
        }));
        host.dispatch_pending();

        let events = host.take_ui_events();
        let errors = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ThumbnailQueueFull
                )
            })
            .count();
        assert_eq!(errors, 1, "撤销恢复的缩略图失败必须可见且不得重复报告");
        assert!(events.iter().any(|event| {
            matches!(event, UiEvent::ClipboardRestored(record) if record.id == 1)
        }));
        let status = host
            .view()
            .ui
            .status_message
            .as_deref()
            .expect("缩略图恢复失败应更新界面状态提示");
        assert_eq!(status, "缩略图队列已满");
    }

    /// 验证捕获路径已发出缩略图错误事件时异步宿主不会因降级列表重复上报
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_does_not_duplicate_capture_thumbnail_error() {
        let thumbnail = ScriptedHostThumbnail::new(
            vec![Err(PortError::new(
                "thumbnail_schedule_failed",
                "缩略图后台队列已满",
            ))],
            Vec::new(),
        );
        let mut host = spawn_host_with_thumbnail(Vec::new(), thumbnail);
        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }]),
            None,
            1,
        );
        let prepared = observation.prepare_capture();
        host.dispatch_clipboard_event(ClipboardWorkerEvent::PollCompleted {
            op_id: 1,
            generation: 0,
            platform_revision: None,
            result: Ok(ClipboardPollResult::Observed {
                observation,
                prepared,
            }),
        })
        .expect("投递图片捕获事件应成功");
        assert!(pump_until(&mut host, |host| host.history_revision() == 1));
        host.dispatch_pending();

        let events = host.take_ui_events();
        let errors = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ThumbnailScheduleFailed
                )
            })
            .count();
        assert_eq!(
            errors, 1,
            "捕获路径已经发出错误事件时不得由 thumbnail_errors 再重复报告"
        );
        assert!(events
            .iter()
            .any(|event| { matches!(event, UiEvent::ClipboardAdded(record) if record.id == 1) }));
        let status = host
            .view()
            .ui
            .status_message
            .as_deref()
            .expect("缩略图捕获失败应更新界面状态提示");
        assert_eq!(status, "无法调度缩略图生成");
    }

    /// 验证未注入快捷键端口时配置空或非空快捷键都报告不可用且不修改界面与设置
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn unavailable_hotkey_port_reports_hotkey_unavailable_without_finishing_input() {
        let temp = TempSettingsDir::new();
        let store = temp.store();
        let initial = AppSettings {
            hotkey: Some("Ctrl+Alt+L".into()),
            ..Default::default()
        };
        store.save(&initial).expect("初始设置应可保存");
        let TestHost { mut host, .. } = spawn_test_host(
            Vec::new(),
            FakeDeferredForeground::new("editor"),
            None,
            true,
        );
        host = host.with_settings_store(store.clone(), initial);
        host.registered_hotkey = Some("Ctrl+Alt+L".into());
        host.projection.view.ui.registered_hotkey = "Ctrl+Alt+L".into();

        host.dispatch_tray(TrayCommand::BeginHotkeyInput)
            .expect("开始快捷键录入应成功");
        host.dispatch_input(ShellInput::TextInput("Ctrl+Alt+K".into()))
            .expect("输入快捷键应成功");
        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: "Ctrl+Alt+K".into(),
        })
        .expect("未注入端口应以事件报告不可用");

        assert!(host.view().ui.hotkey_input_active);
        assert_eq!(host.view().ui.hotkey_draft, "Ctrl+Alt+K");
        assert_eq!(host.view().ui.registered_hotkey, "Ctrl+Alt+L");
        assert_eq!(host.registered_hotkey.as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(host.settings.hotkey.as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyUnavailable,
            }]
        );

        host.dispatch_tray(TrayCommand::ConfigureHotkey {
            shortcut: "   ".into(),
        })
        .expect("空输入在未注入端口时仍应以事件报告不可用");
        assert!(host.view().ui.hotkey_input_active);
        assert_eq!(host.view().ui.hotkey_draft, "Ctrl+Alt+K");
        assert_eq!(host.view().ui.registered_hotkey, "Ctrl+Alt+L");
        assert_eq!(host.settings.hotkey.as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(
            host.take_ui_events(),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyUnavailable,
            }]
        );
    }

    /// 验证异步宿主在清空确认态下按 Escape 先取消确认并保留 Library 与历史
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_escape_cancels_clear_all_confirmation_before_closing_library() {
        let entries = vec![(
            sample_record(1, "keep", 10),
            ClipboardRepresentations::from_plain_text("keep"),
        )];
        let TestHost { mut host, .. } =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);
        host.request_open_library().expect("打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 1
        }));
        host.dispatch_tray(TrayCommand::RequestClearAll)
            .expect("请求清空全部历史应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.clear_all_confirmation_pending
        }));
        let _ = host.take_ui_events();

        host.dispatch_input(ShellInput::Escape)
            .expect("Escape 应取消确认");

        assert!(host.view().library_visible);
        assert!(!host.view().library.clear_all_confirmation_pending);
        assert!(pump_until(&mut host, |host| {
            host.ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::ClearAllConfirmationCancelled))
        }));
        let _ = host.take_ui_events();

        host.dispatch_tray(TrayCommand::ConfirmClearAll)
            .expect("迟到的确认应作为错误事件返回");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ClearAllConfirmationRequired
                )
            })
        }));
        let events = host.take_ui_events();
        assert!(!events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));
        assert_eq!(host.view().library.results.len(), 1);
    }

    /// 验证异步宿主关闭或切换页面时会取消核心清空确认，防止误触清空历史
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn async_host_close_and_surface_switch_cancel_clear_all_confirmation() {
        let entries = vec![(
            sample_record(1, "keep", 10),
            ClipboardRepresentations::from_plain_text("keep"),
        )];
        let TestHost { mut host, .. } =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);

        host.request_open_library().expect("打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 1
        }));
        host.dispatch_tray(TrayCommand::RequestClearAll)
            .expect("请求清空全部历史应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.clear_all_confirmation_pending
        }));
        host.request_close_library().expect("关闭 Library 应成功");
        assert!(!host.view().library_visible);
        assert!(!host.view().library.clear_all_confirmation_pending);
        assert!(pump_until(&mut host, |host| {
            host.ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::ClearAllConfirmationCancelled))
        }));
        let _ = host.take_ui_events();
        host.dispatch_tray(TrayCommand::ConfirmClearAll)
            .expect("关闭后的迟到确认应被拒绝");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ClearAllConfirmationRequired
                )
            })
        }));
        let events = host.take_ui_events();
        assert!(!events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));

        host.request_open_library()
            .expect("重新打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 1
        }));
        host.dispatch_tray(TrayCommand::RequestClearAll)
            .expect("请求清空全部历史应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.clear_all_confirmation_pending
        }));
        host.request_open_quick_picker()
            .expect("切换到 Quick Picker 应成功");
        assert!(host.view().quick_picker_visible);
        assert!(!host.view().library.clear_all_confirmation_pending);
        assert!(pump_until(&mut host, |host| {
            host.ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::ClearAllConfirmationCancelled))
        }));
        let _ = host.take_ui_events();
        host.dispatch_tray(TrayCommand::ConfirmClearAll)
            .expect("切换后的迟到确认应被拒绝");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ClearAllConfirmationRequired
                )
            })
        }));
        let events = host.take_ui_events();
        assert!(!events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));

        host.request_open_library()
            .expect("重新打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 1
        }));
        host.dispatch_tray(TrayCommand::RequestClearAll)
            .expect("请求清空全部历史应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.clear_all_confirmation_pending
        }));
        host.request_open_library()
            .expect("再次打开 Library 应取消确认");
        assert!(!host.view().library.clear_all_confirmation_pending);
        assert!(pump_until(&mut host, |host| {
            host.ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::ClearAllConfirmationCancelled))
        }));
        let _ = host.take_ui_events();
        host.dispatch_tray(TrayCommand::ConfirmClearAll)
            .expect("重复打开后的迟到确认应被拒绝");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ClearAllConfirmationRequired
                )
            })
        }));
        let _ = host.take_ui_events();

        host.dispatch_tray(TrayCommand::RequestClearAll)
            .expect("请求清空全部历史应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.clear_all_confirmation_pending
        }));
        host.dispatch_tray(TrayCommand::OpenSettings)
            .expect("切换到设置页应成功");
        assert!(!host.view().library.clear_all_confirmation_pending);
        assert!(pump_until(&mut host, |host| {
            host.ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::ClearAllConfirmationCancelled))
        }));
        let _ = host.take_ui_events();
        host.dispatch_tray(TrayCommand::ConfirmClearAll)
            .expect("设置页上的迟到确认应被拒绝");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::ClearAllConfirmationRequired
                )
            })
        }));
        let events = host.take_ui_events();
        assert!(!events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));

        host.request_open_library()
            .expect("最后重新打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 1
        }));
    }

    /// 验证 AsyncResidentHost 中 Library 筛选条件在开关窗与切页后保留并支持一键重置
    #[test]
    fn async_host_library_filters_persist_across_close_reopen_and_reset() {
        let mut text_item = sample_record(1, "note", 10);
        text_item.kind = clipboard_domain::ClipKind::Text;
        let mut html_pinned = sample_record(2, "rich", 20);
        html_pinned.kind = clipboard_domain::ClipKind::Html;
        html_pinned.pinned = true;
        let mut html_unpinned = sample_record(3, "rich two", 30);
        html_unpinned.kind = clipboard_domain::ClipKind::Html;
        let entries = vec![
            (text_item, ClipboardRepresentations::from_plain_text("note")),
            (
                html_pinned,
                ClipboardRepresentations::new([
                    lumaclip_application::ClipboardRepresentation::Html("<p>rich</p>".into()),
                ]),
            ),
            (
                html_unpinned,
                ClipboardRepresentations::new([
                    lumaclip_application::ClipboardRepresentation::Html("<p>rich two</p>".into()),
                ]),
            ),
        ];
        let TestHost { mut host, .. } =
            spawn_test_host(entries, FakeDeferredForeground::new("editor"), None, true);

        host.request_open_library().expect("打开 Library 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 3
        }));

        host.dispatch_input(ShellInput::Pointer(PointerInput::SetLibraryKindFilter(
            Some(clipboard_domain::ClipKind::Html),
        )))
        .expect("设置类型筛选应成功");
        host.dispatch_input(ShellInput::Pointer(PointerInput::SetLibraryPinnedFilter(
            PinnedFilter::PinnedOnly,
        )))
        .expect("设置固定筛选应成功");
        assert!(pump_until(&mut host, |host| {
            host.view()
                .library
                .results
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
                == vec![2]
        }));

        // 关闭并重开 Library 后筛选条件仍保留
        host.request_close_library().expect("关闭 Library 应成功");
        host.request_open_library().expect("重开 Library 应成功");
        assert_eq!(
            host.view().library.kind_filter,
            Some(clipboard_domain::ClipKind::Html)
        );
        assert_eq!(host.view().library.pinned_filter, PinnedFilter::PinnedOnly);
        assert!(pump_until(&mut host, |host| {
            host.view()
                .library
                .results
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
                == vec![2]
        }));

        // 切到 Quick Picker 仍返回全部历史，不继承 Library 筛选
        host.request_open_quick_picker()
            .expect("打开 Quick Picker 应成功");
        assert!(pump_until(&mut host, |host| {
            host.view().ui.picker.results.len() == 3
        }));

        // 回到 Library 一键重置恢复全部结果
        host.request_open_library().expect("回到 Library 应成功");
        host.dispatch_input(ShellInput::Pointer(PointerInput::ResetLibraryFilters))
            .expect("重置筛选应成功");
        assert_eq!(host.view().library.kind_filter, None);
        assert_eq!(host.view().library.pinned_filter, PinnedFilter::All);
        assert_eq!(host.view().library.search_text, "");
        assert!(pump_until(&mut host, |host| {
            host.view().library.results.len() == 3
        }));
    }

    #[test]
    fn async_host_syncs_ignored_source_apps_on_ready_and_manages_rules() {
        let pause_gate = ClipboardPauseGate::new();
        let (clipboard, _) = RecordingClipboard::succeeding();
        let clipboard_worker =
            ClipboardIoWorker::spawn(IdleObserver, clipboard, pause_gate.clone())
                .expect("测试剪贴板 worker 应可启动");
        let actor_pause_gate = pause_gate.clone();
        let actor = CaptureStorageActor::spawn_with(move || {
            Ok(
                CaptureStorageCore::new(FakeHistory::with_ignored_source_apps([
                    "Zoom",
                    "1Password",
                ]))
                .with_pause_gate(actor_pause_gate),
            )
        })
        .expect("测试 actor 应可启动");
        let mut host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            ThumbnailCache::new(),
            ShellProjection::new(initial_view()),
        );

        assert!(pump_until(&mut host, |host| {
            host.view().ui.ignored_source_apps == vec!["1password", "zoom"]
        }));

        host.dispatch_tray(TrayCommand::BeginIgnoredSourceAppInput)
            .expect("进入忽略应用录入应成功");
        host.dispatch_input(ShellInput::TextInput("   ".into()))
            .expect("更新草案应成功");
        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交空值应入队");
        assert!(pump_until(&mut host, |host| {
            host.ui_events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Error { code } if *code == ErrorCode::SourceAppInvalid
                )
            })
        }));
        assert!(host.view().ui.ignored_source_app_input_active);
        assert_eq!(
            host.view().ui.status_message.as_deref(),
            Some("来源应用标识无效")
        );

        host.dispatch_input(ShellInput::TextInput(
            "\"/Applications/Bitwarden.app\" --hidden".into(),
        ))
        .expect("更新草案应成功");
        host.dispatch_input(ShellInput::Key(KeyInput::Enter))
            .expect("提交有效来源应用应入队");
        assert!(pump_until(&mut host, |host| {
            host.view().ui.ignored_source_apps == vec!["1password", "bitwarden.app", "zoom"]
                && !host.view().ui.ignored_source_app_input_active
                && host.view().ui.ignored_source_app_draft.is_empty()
        }));

        host.dispatch_tray(TrayCommand::SetSourceAppIgnored {
            process_name: "bitwarden.app".into(),
            ignored: false,
        })
        .expect("取消忽略应入队");
        assert!(pump_until(&mut host, |host| {
            host.view().ui.ignored_source_apps == vec!["1password", "zoom"]
        }));
    }
}
