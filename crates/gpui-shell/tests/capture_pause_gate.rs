//! 暂停采集门与代次机制的确定性回归测试
//!
//! 使用可手动推进的假剪切板队列验证暂停期间与跨暂停边界的内容不会在恢复后补录，
//! 同时验证暂停期间仍会推进平台变化令牌，且恢复后的新复制可以正常保存

use clipboard_domain::{ClipKind, ClipRecord, PasteMode, SensitiveState};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
#[cfg(target_os = "macos")]
use lumaclip_application::macos::{
    native::{MacPasteboardMainThread, MacPasteboardMainThreadBackend},
    MacClipboardCapabilities, MacClipboardSnapshot, MacTextCapture,
};
use lumaclip_application::{
    ApplicationService, ClipboardObservation, ClipboardObservationPoll,
    ClipboardObservationPollError, ClipboardObservationPort, ClipboardPort,
    ClipboardRepresentations, PortError, CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
};
use lumaclip_gpui_shell::{
    CapturePollOutcome, CaptureRelay, GpuiResidentShell, KeyInput, ResidentEvent, ResidentRuntime,
    ResidentRuntimeHandle, ShellInput, TrayCommand,
};
use std::collections::VecDeque;
use std::sync::mpsc;
#[cfg(target_os = "macos")]
use std::sync::{Arc, Mutex};
use std::thread;
#[cfg(target_os = "macos")]
use std::thread::ThreadId;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;

/// 可手动推入剪切板变化的确定性假观察源
///
/// 每次成功调用 `next_observation` 都会弹出队首观察，等价于平台变化令牌被推进一次
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct FakeClipboardQueue {
    pending: VecDeque<Result<ClipboardObservationPoll, ClipboardObservationPollError>>,
    polls: usize,
}

impl FakeClipboardQueue {
    /// 使用初始观察列表创建假队列
    ///
    /// @param observations 按顺序排队的剪切板观察
    /// @return 确定性假观察源
    fn new(observations: impl IntoIterator<Item = ClipboardObservation>) -> Self {
        Self {
            pending: observations
                .into_iter()
                .map(|observation| Ok(ClipboardObservationPoll::Observed(observation)))
                .collect(),
            polls: 0,
        }
    }

    /// 向队尾追加一次新的剪切板变化
    ///
    /// @param observation 新的剪切板观察
    fn push(&mut self, observation: ClipboardObservation) {
        self.pending
            .push_back(Ok(ClipboardObservationPoll::Observed(observation)));
    }

    /// 推入一次已被平台消费但没有可投递观察的变化
    fn push_discarded(&mut self) {
        self.pending
            .push_back(Ok(ClipboardObservationPoll::Discarded));
    }

    /// 推入一次平台在观察到变化后返回的错误
    ///
    /// @param error 观察端口错误
    fn push_error(&mut self, error: ClipboardObservationPollError) {
        self.pending.push_back(Err(error));
    }

    /// 返回尚未被平台端口消费的观察数量
    ///
    /// @return 队列中剩余观察数
    fn remaining(&self) -> usize {
        self.pending.len()
    }

    /// 返回平台端口被轮询的总次数
    ///
    /// @return `next_observation` 调用次数
    fn polls(&self) -> usize {
        self.polls
    }
}

impl ClipboardObservationPort for FakeClipboardQueue {
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        match self.poll_observation() {
            Ok(ClipboardObservationPoll::Observed(observation)) => Ok(Some(observation)),
            Ok(ClipboardObservationPoll::Idle | ClipboardObservationPoll::Discarded) => Ok(None),
            Err(error) => Err(error.error),
        }
    }

    fn poll_observation(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        self.polls += 1;
        self.pending
            .pop_front()
            .unwrap_or(Ok(ClipboardObservationPoll::Idle))
    }
}

/// 从已打开的选择器选择唯一的历史条目
///
/// @param runtime 常驻运行时
/// @return 选择操作产生的 UI 事件
fn select_only_record(runtime: &mut ResidentRuntime) -> Vec<clipboard_domain::UiEvent> {
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)))
}

/// 创建用于写回抑制回归的纯文本历史条目
///
/// @param id 条目标识
/// @param text 纯文本内容
/// @param created_at_ms 创建时间
/// @return 可预置到 fake 历史的条目
fn text_record(id: i64, text: &str, created_at_ms: i64) -> ClipRecord {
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

/// 创建使用确定性 fake 端口的常驻运行时
///
/// @return 常驻运行时及其事件发送端
fn build_runtime() -> (ResidentRuntime, ResidentRuntimeHandle) {
    let service = ApplicationService::new(
        FakeHistory::default(),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    ResidentRuntime::channel(GpuiResidentShell::new(service))
}

/// 创建预置历史条目的常驻运行时，用于验证选择写回与后续采集
///
/// @param record 预置的历史条目
/// @return 常驻运行时及其事件发送端
fn build_runtime_with_record(record: ClipRecord) -> (ResidentRuntime, ResidentRuntimeHandle) {
    let representations =
        ClipboardRepresentations::from_plain_text(record.plain_text.clone().unwrap_or_default());
    let service = ApplicationService::new(
        FakeHistory::with_stored_entries([(record, representations)]),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    ResidentRuntime::channel(GpuiResidentShell::new(service))
}

/// 打开快速选择器以便从视图直接观察历史保存结果
///
/// @param runtime 常驻运行时
fn open_picker(runtime: &mut ResidentRuntime) {
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
}

/// 读取当前快速选择器中的条目预览序列
///
/// @param runtime 常驻运行时
/// @return 按当前最近排序排列的预览文本
fn picker_previews(runtime: &ResidentRuntime) -> Vec<String> {
    runtime
        .view()
        .ui
        .picker
        .results
        .iter()
        .map(|record| record.preview.clone())
        .collect()
}

/// 暂停前已入队但尚未消费的观察值在暂停恢复后不得补录
#[test]
fn queued_observation_before_pause_is_dropped_after_pause_resume_cycle() {
    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source =
        FakeClipboardQueue::new([ClipboardObservation::new("queued-before-pause", None, 10)]);

    assert_eq!(
        relay.poll_once(&mut source).expect("假队列不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(source.remaining(), 0);

    // 模拟原生轮询先同步处理暂停与恢复，再消费待处理队列
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert_eq!(runtime.dispatch_pending(), 1);
    assert!(picker_previews(&runtime).is_empty());
    assert_eq!(runtime.dispatch_pending(), 0);
}

/// 暂停期间产生的观察值即使先入队或稍后到达，恢复后也不得补录
#[test]
fn observation_produced_during_pause_is_dropped_after_resume() {
    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert!(runtime.view().capture_paused);

    source.push(ClipboardObservation::new("during-pause", None, 20));
    assert_eq!(
        relay.poll_once(&mut source).expect("暂停期间轮询仍应成功"),
        CapturePollOutcome::Dropped
    );
    assert_eq!(source.remaining(), 0);
    assert_eq!(source.polls(), 1);

    // 模拟采集线程尚未及时观察到暂停，却已把暂停期间的观察送入队列
    handle
        .send(ResidentEvent::Capture(ClipboardObservation::new(
            "raced-during-pause",
            None,
            21,
        )))
        .expect("运行时通道应可接收观察值");

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert!(!runtime.view().capture_paused);
    assert_eq!(runtime.dispatch_pending(), 1);
    assert!(picker_previews(&runtime).is_empty());

    // 恢复后的对齐轮询不应重读暂停期间的旧内容
    assert_eq!(
        relay.poll_once(&mut source).expect("对齐轮询不应报错"),
        CapturePollOutcome::Idle
    );
    assert!(picker_previews(&runtime).is_empty());
}

/// 采集线程休眠跨过暂停与恢复时，对齐轮询必须丢弃可能来自暂停窗口的旧内容
#[test]
fn stale_observation_across_sleep_pause_resume_is_dropped() {
    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));

    let mut source = FakeClipboardQueue::new([ClipboardObservation::new(
        "pause-window-or-boundary",
        None,
        50,
    )]);
    assert_eq!(
        relay.poll_once(&mut source).expect("对齐轮询不应报错"),
        CapturePollOutcome::Dropped
    );
    assert_eq!(source.remaining(), 0);
    assert!(picker_previews(&runtime).is_empty());
}

/// 恢复后产生的新复制在完成对齐后可以正常保存
#[test]
fn new_copy_after_resume_is_saved() {
    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    source.push(ClipboardObservation::new("during-pause", None, 30));
    assert_eq!(
        relay.poll_once(&mut source).expect("暂停期间轮询不应报错"),
        CapturePollOutcome::Dropped
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert_eq!(
        relay.poll_once(&mut source).expect("恢复对齐不应报错"),
        CapturePollOutcome::Idle
    );

    source.push(ClipboardObservation::new("after-resume", None, 40));
    assert_eq!(
        relay.poll_once(&mut source).expect("恢复后轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(picker_previews(&runtime), vec!["after-resume".to_owned()]);
}

/// 采集线程休眠跨过暂停恢复后，新代次内产生的新复制仍可保存
#[test]
fn new_copy_after_resume_is_saved_after_sleep_reconciliation() {
    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([ClipboardObservation::new(
        "pause-window-or-boundary",
        None,
        60,
    )]);

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert_eq!(
        relay.poll_once(&mut source).expect("对齐轮询不应报错"),
        CapturePollOutcome::Dropped
    );
    assert!(picker_previews(&runtime).is_empty());

    source.push(ClipboardObservation::new("stable-after-resume", None, 70));
    assert_eq!(
        relay.poll_once(&mut source).expect("恢复后轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        picker_previews(&runtime),
        vec!["stable-after-resume".to_owned()]
    );
}

/// 暂停期间选择条目写回被采集门丢弃后，恢复后外部复制相同内容仍必须入库
#[test]
fn paused_select_dropped_writeback_does_not_suppress_identical_copy_after_resume() {
    let record = ClipRecord {
        id: 7,
        kind: ClipKind::Text,
        preview: "same-content".into(),
        plain_text: Some("same-content".into()),
        source_app: None,
        created_at_ms: 10,
        last_used_at_ms: None,
        pinned: false,
        sensitive: SensitiveState::Normal,
    };
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate.clone(), handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert!(runtime.view().capture_paused);
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    let select_events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));
    assert!(
        select_events
            .iter()
            .any(|event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == 7)),
        "暂停期间选择仍应完成剪切板写回：{select_events:?}"
    );

    // 暂停期间自身写回产生的变化被采集门丢弃，未进入应用服务
    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("暂停期间轮询不应报错"),
        CapturePollOutcome::Dropped
    );
    let processed = runtime.dispatch_pending();
    assert_eq!(processed, 0);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "暂停期间自身写回变化不得入库"
    );

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    assert_eq!(
        relay.poll_once(&mut source).expect("恢复对齐轮询不应报错"),
        CapturePollOutcome::Idle
    );

    // 恢复后外部复制与历史条目完全相同的内容必须重新入库
    source.push(ClipboardObservation::new("same-content", None, 300));
    assert_eq!(
        relay.poll_once(&mut source).expect("恢复后轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    let processed = runtime.dispatch_pending();
    assert_eq!(processed, 1, "外部复制相同内容应投递到常驻运行时");
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        300,
        "恢复后外部复制相同内容必须更新历史条目"
    );
}

/// 平台消费了仅不支持类型的变化后必须清除旧写回抑制
#[test]
fn unsupported_platform_change_allows_identical_external_copy() {
    let record = text_record(8, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    let select_events = select_only_record(&mut runtime);
    assert!(select_events.iter().any(
        |event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == 8)
    ));

    source.push_discarded();
    assert_eq!(
        relay.poll_once(&mut source).expect("平台丢弃变化不应报错"),
        CapturePollOutcome::Discarded
    );
    assert_eq!(
        runtime.dispatch_pending(),
        1,
        "平台丢弃信号必须在主线程清除写回抑制"
    );

    source.push(ClipboardObservation::new("same-content", None, 300));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        300,
        "不支持类型变化之后的外部相同复制仍必须入库"
    );
}

/// 平台在超限变化后返回错误时必须清除旧写回抑制
#[test]
fn oversize_platform_error_allows_identical_external_copy() {
    let record = text_record(9, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    select_only_record(&mut runtime);

    source.push_error(ClipboardObservationPollError {
        error: PortError::new(
            CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
            "剪切板对象超过单项大小限制",
        ),
        change_observed: true,
    });
    let error = relay
        .poll_once(&mut source)
        .expect_err("超限错误必须继续向上层传播");
    assert_eq!(error.code, CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    assert_eq!(
        runtime.dispatch_pending(),
        1,
        "超限错误也必须先发送主线程抑制失效事件"
    );

    source.push(ClipboardObservation::new("same-content", None, 400));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        400,
        "超限错误之后的外部相同复制仍必须入库"
    );
}

/// 无变化轮询不得清除刚设置的写回抑制，自身写回仍只抑制一次
#[test]
fn idle_poll_preserves_suppressed_writeback_for_own_writeback_once() {
    let record = text_record(10, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    select_only_record(&mut runtime);

    assert_eq!(
        relay.poll_once(&mut source).expect("空闲轮询不应报错"),
        CapturePollOutcome::Idle
    );
    assert_eq!(
        runtime.dispatch_pending(),
        0,
        "空闲轮询不得向主线程投递抑制失效事件"
    );

    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "自身写回产生的一次变化必须继续被抑制"
    );

    source.push(ClipboardObservation::new("same-content", None, 200));
    assert_eq!(
        relay.poll_once(&mut source).expect("后续复制应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        200,
        "抑制只应覆盖自身写回后的第一次匹配变化"
    );
}

/// 旧代次的丢弃信号不得误清暂停恢复后新设置的写回抑制
#[test]
fn stale_discard_generation_does_not_clear_new_suppression() {
    let record = text_record(11, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate.clone(), handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    select_only_record(&mut runtime);
    let current_generation = gate.snapshot().generation();
    handle
        .send(ResidentEvent::CaptureDiscarded {
            generation: current_generation.wrapping_sub(1),
            sequence: gate.sequence(),
            revision: None,
        })
        .expect("旧代次丢弃事件应可入队");
    assert_eq!(runtime.dispatch_pending(), 1);

    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "旧代次丢弃信号不得清除当前代次的写回抑制"
    );
}

/// 选择前已入队的丢弃事件不得清除选择后设置的新写回抑制
#[test]
fn discarded_before_select_does_not_clear_new_suppression() {
    let record = text_record(12, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    // 采集线程先消费一次平台变化并把丢弃事件送入通道，主线程尚未派发
    source.push_discarded();
    assert_eq!(
        relay.poll_once(&mut source).expect("丢弃轮询不应报错"),
        CapturePollOutcome::Discarded
    );

    // 主线程随后处理选择写回并设置新的写回抑制
    let select_events = select_only_record(&mut runtime);
    assert!(select_events.iter().any(
        |event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == 12)
    ));

    // 迟到的旧丢弃事件仍会被消费，但不得清除刚设置的抑制
    assert_eq!(runtime.dispatch_pending(), 1);

    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "选择前入队的丢弃事件之后，自身写回仍应被抑制一次"
    );

    source.push(ClipboardObservation::new("same-content", None, 200));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        200,
        "自身写回抑制只应消耗一次，后续真实复制必须入库"
    );
}

/// 选择前已入队的同内容观察不得消耗选择后设置的新写回抑制
#[test]
fn captured_before_select_does_not_consume_new_suppression() {
    let record = text_record(13, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    // 旧观察先入队，主线程尚未处理
    source.push(ClipboardObservation::new("same-content", None, 50));
    assert_eq!(
        relay.poll_once(&mut source).expect("旧观察轮询不应报错"),
        CapturePollOutcome::Forwarded
    );

    // 主线程随后选择同一条目并设置新的写回抑制
    let select_events = select_only_record(&mut runtime);
    assert!(select_events.iter().any(
        |event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == 13)
    ));

    // 旧观察仍按自身内容保存，但不得消耗新的写回抑制
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 50);

    // 自身写回产生的同内容观察必须被抑制一次
    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        50,
        "选择前入队的同内容观察不得消耗新的写回抑制"
    );

    source.push(ClipboardObservation::new("same-content", None, 300));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        300,
        "抑制只覆盖自身写回产生的一次观察"
    );
}

/// 选择前已入队的不同内容观察不得清除选择后设置的新写回抑制
#[test]
fn captured_before_select_with_other_content_preserves_new_suppression() {
    let record = text_record(14, "selected-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);

    source.push(ClipboardObservation::new("stale-content", None, 40));
    assert_eq!(
        relay.poll_once(&mut source).expect("旧观察轮询不应报错"),
        CapturePollOutcome::Forwarded
    );

    let select_events = select_only_record(&mut runtime);
    assert!(select_events.iter().any(
        |event| matches!(event, clipboard_domain::UiEvent::ClipboardWriteCompleted { id } if *id == 14)
    ));

    // 旧观察照常保存，但不得清除刚设置的新抑制
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 40);

    source.push(ClipboardObservation::new("selected-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].preview,
        "stale-content",
        "自身写回必须继续被抑制，最近条目不得变成写回内容"
    );

    source.push(ClipboardObservation::new("selected-content", None, 300));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制轮询不应报错"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].preview,
        "selected-content",
        "抑制消耗后真实复制相同内容必须重新入库"
    );
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 300);
}

/// 轮询阻塞期间执行选择写回，返回的旧丢弃事件不得清除新写回抑制
#[test]
fn blocking_poll_discard_before_select_preserves_new_suppression() {
    /// 首次轮询会阻塞到测试线程放行并返回丢弃结果的观察源
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct BlockingDiscardSource {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl ClipboardObservationPort for BlockingDiscardSource {
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            Ok(None)
        }

        fn poll_observation(
            &mut self,
        ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
            self.entered.send(()).expect("应能通知轮询已开始");
            self.release.recv().expect("应能等待放行旧轮询");
            Ok(ClipboardObservationPoll::Discarded)
        }
    }

    let record = text_record(15, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker_gate = gate.clone();
    let worker_handle = handle.clone();
    let worker = thread::spawn(move || {
        let mut relay = CaptureRelay::new(worker_gate, worker_handle);
        let mut source = BlockingDiscardSource {
            entered: entered_tx,
            release: release_rx,
        };
        relay.poll_once(&mut source)
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("轮询线程应进入阻塞端口");
    select_only_record(&mut runtime);
    release_tx.send(()).expect("应能放行轮询线程");
    assert_eq!(
        worker.join().expect("轮询线程不应 panic"),
        Ok(CapturePollOutcome::Discarded)
    );
    assert_eq!(runtime.dispatch_pending(), 1);

    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);
    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "阻塞轮询返回的旧丢弃事件不得清除新抑制"
    );

    source.push(ClipboardObservation::new("same-content", None, 200));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 200);
}

/// 轮询阻塞期间执行选择写回，返回的旧观察不得消耗新写回抑制
#[test]
fn blocking_poll_old_capture_before_select_preserves_new_suppression() {
    /// 首次轮询会阻塞到测试线程放行并返回旧观察的观察源
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct BlockingObservedSource {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        observation: ClipboardObservation,
    }

    impl ClipboardObservationPort for BlockingObservedSource {
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            Ok(None)
        }

        fn poll_observation(
            &mut self,
        ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
            self.entered.send(()).expect("应能通知轮询已开始");
            self.release.recv().expect("应能等待放行旧轮询");
            Ok(ClipboardObservationPoll::Observed(self.observation.clone()))
        }
    }

    let record = text_record(16, "same-content", 10);
    let (mut runtime, handle) = build_runtime_with_record(record);
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker_gate = gate.clone();
    let worker_handle = handle.clone();
    let worker = thread::spawn(move || {
        let mut relay = CaptureRelay::new(worker_gate, worker_handle);
        let mut source = BlockingObservedSource {
            entered: entered_tx,
            release: release_rx,
            observation: ClipboardObservation::new("same-content", None, 50),
        };
        relay.poll_once(&mut source)
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("轮询线程应进入阻塞端口");
    select_only_record(&mut runtime);
    release_tx.send(()).expect("应能放行轮询线程");
    assert_eq!(
        worker.join().expect("轮询线程不应 panic"),
        Ok(CapturePollOutcome::Forwarded)
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 50);

    let mut relay = CaptureRelay::new(gate, handle.clone());
    let mut source = FakeClipboardQueue::new([]);
    source.push(ClipboardObservation::new("same-content", None, 100));
    assert_eq!(
        relay.poll_once(&mut source).expect("自身写回应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        50,
        "阻塞轮询返回的旧观察不得消耗新抑制"
    );

    source.push(ClipboardObservation::new("same-content", None, 300));
    assert_eq!(
        relay.poll_once(&mut source).expect("外部复制应可轮询"),
        CapturePollOutcome::Forwarded
    );
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(runtime.view().ui.picker.results[0].created_at_ms, 300);
}

/// 平台精确变化版本优先于序号，迟到旧版本不得清除或消耗新抑制
#[test]
fn exact_platform_revision_isolates_overlapping_writeback_events() {
    /// 写回后始终报告固定平台变化版本的测试剪贴板端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct RevisionClipboard;

    impl ClipboardPort for RevisionClipboard {
        fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
            Ok(())
        }

        fn last_write_revision(&self) -> Option<u64> {
            Some(41)
        }
    }

    let record = text_record(17, "same-content", 10);
    let representations =
        ClipboardRepresentations::from_plain_text(record.plain_text.clone().unwrap_or_default());
    let service = ApplicationService::new(
        FakeHistory::with_stored_entries([(record, representations)]),
        RevisionClipboard,
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    let (mut runtime, handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));
    open_picker(&mut runtime);
    let gate = handle.capture_gate();
    select_only_record(&mut runtime);

    // 旧版本即使携带更大的共享序号，也不得清除版本 41 的写回抑制
    handle
        .send(ResidentEvent::CaptureDiscarded {
            generation: gate.snapshot().generation(),
            sequence: gate.sequence().wrapping_add(100),
            revision: Some(40),
        })
        .expect("旧版本丢弃事件应可入队");
    assert_eq!(runtime.dispatch_pending(), 1);

    let generation = gate.snapshot().generation();
    handle
        .send(ResidentEvent::Captured {
            observation: ClipboardObservation::new("same-content", None, 100),
            generation,
            sequence: 0,
            revision: Some(41),
        })
        .expect("自身写回观察应可入队");
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        10,
        "匹配的平台版本必须抑制自身写回，即使序号看起来更旧"
    );

    handle
        .send(ResidentEvent::Captured {
            observation: ClipboardObservation::new("same-content", None, 300),
            generation,
            sequence: 0,
            revision: Some(42),
        })
        .expect("后续外部复制应可入队");
    assert_eq!(runtime.dispatch_pending(), 1);
    assert_eq!(
        runtime.view().ui.picker.results[0].created_at_ms,
        300,
        "抑制只覆盖匹配的平台版本一次"
    );
}

/// 通过 macOS owned 客户端轮询时，暂停与恢复门仍必须丢弃旧代次观察
#[cfg(target_os = "macos")]
#[test]
fn pause_resume_consumes_snapshot_through_main_thread_clipboard_bridge() {
    /// 通过共享快照队列记录轮询线程的 macOS 主线程后端
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct SharedQueueBackend {
        snapshots: Arc<Mutex<VecDeque<MacClipboardSnapshot>>>,
        poll_threads: Arc<Mutex<Vec<ThreadId>>>,
    }

    impl MacPasteboardMainThreadBackend for SharedQueueBackend {
        fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
            self.poll_threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(thread::current().id());
            Ok(self
                .snapshots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front())
        }

        fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
            Ok(())
        }

        fn write_representations(
            &mut self,
            _representations: &lumaclip_application::ClipboardRepresentations,
            _mode: clipboard_domain::PasteMode,
        ) -> Result<(), PortError> {
            Ok(())
        }

        fn capabilities(&self) -> MacClipboardCapabilities {
            MacClipboardCapabilities::available()
        }
    }

    let (mut runtime, handle) = build_runtime();
    open_picker(&mut runtime);
    let snapshots = Arc::new(Mutex::new(VecDeque::new()));
    let poll_threads = Arc::new(Mutex::new(Vec::new()));
    let mut server = MacPasteboardMainThread::with_backend_on_current_thread(SharedQueueBackend {
        snapshots: Arc::clone(&snapshots),
        poll_threads: Arc::clone(&poll_threads),
    })
    .expect("测试线程应能作为注入后端的所有者");
    let owner_thread = thread::current().id();
    let client = server.client();
    runtime.set_main_thread_tick(move || server.service_pending());
    let gate = handle.capture_gate();
    let (command_sender, command_receiver) = mpsc::channel::<()>();
    let (result_sender, result_receiver) = mpsc::channel::<Result<CapturePollOutcome, PortError>>();
    let worker = thread::spawn(move || {
        let mut relay = CaptureRelay::new(gate, handle);
        let mut capture = MacTextCapture::new(client);
        while command_receiver.recv().is_ok() {
            if result_sender.send(relay.poll_once(&mut capture)).is_err() {
                break;
            }
        }
    });

    /// 在主线程派发期间驱动一次后台桥接轮询并等待结果
    ///
    /// @param runtime 常驻运行时
    /// @param command_sender 通知后台采集线程开始轮询的发送端
    /// @param result_receiver 接收后台轮询结果的接收端
    /// @return 后台轮询结果及本轮在主线程处理的常驻事件数量
    /// @throws 后台轮询超时或返回错误时 panic
    fn poll_on_worker(
        runtime: &mut ResidentRuntime,
        command_sender: &mpsc::Sender<()>,
        result_receiver: &mpsc::Receiver<Result<CapturePollOutcome, PortError>>,
    ) -> (CapturePollOutcome, usize) {
        command_sender.send(()).expect("后台采集线程应仍在等待命令");
        let mut processed_events = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            processed_events += runtime.dispatch_pending();
            if let Ok(result) = result_receiver.try_recv() {
                return (result.expect("主线程桥接轮询不应失败"), processed_events);
            }
            assert!(
                Instant::now() < deadline,
                "后台 owned 客户端未在限定时间内完成轮询"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    let mut processed_events = 0usize;
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    snapshots
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(MacClipboardSnapshot::text(
            2,
            "during-pause-bridge",
            None,
            10,
        ));
    let (outcome, processed) = poll_on_worker(&mut runtime, &command_sender, &result_receiver);
    processed_events += processed;
    assert_eq!(
        outcome,
        CapturePollOutcome::Dropped,
        "暂停期间通过桥接产生的快照必须被消费并丢弃"
    );
    assert!(picker_previews(&runtime).is_empty());

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::PauseCapture));
    let (outcome, processed) = poll_on_worker(&mut runtime, &command_sender, &result_receiver);
    processed_events += processed;
    assert_eq!(
        outcome,
        CapturePollOutcome::Idle,
        "恢复后的首次对齐轮询不得补录暂停期间的快照"
    );
    assert!(picker_previews(&runtime).is_empty());
    assert_eq!(
        processed_events, 0,
        "暂停期间和恢复对齐期间不应向常驻运行时投递观察事件"
    );

    snapshots
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(MacClipboardSnapshot::text(
            3,
            "after-resume-bridge",
            None,
            20,
        ));
    let (outcome, processed) = poll_on_worker(&mut runtime, &command_sender, &result_receiver);
    processed_events += processed;
    assert_eq!(
        outcome,
        CapturePollOutcome::Forwarded,
        "恢复后产生的新内容应正常进入常驻事件通道"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while picker_previews(&runtime).is_empty() {
        processed_events += runtime.dispatch_pending();
        assert!(
            Instant::now() < deadline,
            "新观察值未在限定时间内进入常驻运行时"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(processed_events >= 1);
    assert_eq!(
        picker_previews(&runtime),
        vec!["after-resume-bridge".to_owned()]
    );

    drop(command_sender);
    worker.join().expect("后台采集线程不应 panic");
    let poll_threads = poll_threads
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(poll_threads.len(), 3);
    assert!(
        poll_threads.iter().all(|thread| *thread == owner_thread),
        "主线程注入后端不得在后台线程被调用：{poll_threads:?}"
    );
}
