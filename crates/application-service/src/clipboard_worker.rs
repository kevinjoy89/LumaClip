use crate::{
    ClipboardObservation, ClipboardObservationPoll, ClipboardObservationPollError,
    ClipboardObservationPort, ClipboardPort, ClipboardRepresentations, PortError, PreparedCapture,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 命令未先建立写回栅栏时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_WRITE_WITHOUT_FENCE: &str = "clipboard_worker_write_without_fence";

/// 写回请求标识与当前栅栏不匹配时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_WRITE_REQUEST_MISMATCH: &str =
    "clipboard_worker_write_request_mismatch";

/// 已有写回栅栏时重复建立栅栏返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_FENCE_ALREADY_ACTIVE: &str =
    "clipboard_worker_fence_already_active";

/// 未建立写回栅栏时取消栅栏返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_CANCEL_WITHOUT_FENCE: &str =
    "clipboard_worker_cancel_without_fence";

/// 取消写回栅栏的请求标识不匹配时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_CANCEL_REQUEST_MISMATCH: &str =
    "clipboard_worker_cancel_request_mismatch";

/// 写回栅栏生效期间发起新轮询时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_POLL_DURING_FENCE: &str = "clipboard_worker_poll_during_fence";

/// 命令通道已经关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_COMMAND_CHANNEL_CLOSED: &str =
    "clipboard_worker_command_channel_closed";

/// 完成事件通道已经关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_EVENT_CHANNEL_CLOSED: &str =
    "clipboard_worker_event_channel_closed";

/// 工作线程异常退出时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_THREAD_PANIC: &str = "clipboard_worker_thread_panic";

/// 工作线程无法启动时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_ERROR_THREAD_SPAWN: &str = "clipboard_worker_thread_spawn";

/// 线程级完成事件通道的固定容量
///
/// 与单项 16 MiB 上限共同约束尚未消费事件的粗略内存占用，同时为提交中的上层保留背压
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const CLIPBOARD_WORKER_EVENT_CAPACITY: usize = 4;

/// 空闲轮询之间的等待间隔
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const CLIPBOARD_WORKER_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 平台轮询持续失败时的重试退避
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const CLIPBOARD_WORKER_ERROR_POLL_BACKOFF: Duration = Duration::from_millis(500);

/// 工作线程名称
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const CLIPBOARD_WORKER_THREAD_NAME: &str = "lumaclip-clipboard-io";

/// 平台轮询与写回共享的操作序号
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub type ClipboardOpId = u64;

/// 暂停门的不可变快照
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardPauseSnapshot {
    /// 快照对应的暂停状态
    paused: bool,
    /// 快照对应的暂停代次
    generation: u64,
}

impl ClipboardPauseSnapshot {
    /// 返回快照是否处于暂停状态
    ///
    /// @return `true` 表示暂停采集
    pub fn is_paused(self) -> bool {
        self.paused
    }

    /// 返回快照对应的暂停代次
    ///
    /// @return 每次暂停状态变化时推进的代次
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// 暂停门中表示暂停状态的高位
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const PAUSE_GATE_PAUSED_BIT: u64 = 1 << 63;

/// 暂停门中保存代次的低位掩码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const PAUSE_GATE_GENERATION_MASK: u64 = PAUSE_GATE_PAUSED_BIT - 1;

/// 在界面与剪贴板 worker 之间共享的低开销暂停门
///
/// 暂停状态与代次打包在单个原子整数中，读取快照时不会观察到二者撕裂
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, Default)]
pub struct ClipboardPauseGate {
    /// 打包保存暂停标志与代次的原子状态
    state: Arc<AtomicU64>,
}

impl ClipboardPauseGate {
    /// 创建初始为运行中且代次为零的暂停门
    ///
    /// @return 新的暂停门
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取当前暂停状态与代次的原子快照
    ///
    /// @return 当前暂停门快照
    pub fn snapshot(&self) -> ClipboardPauseSnapshot {
        let packed = self.state.load(Ordering::Acquire);
        ClipboardPauseSnapshot {
            paused: packed & PAUSE_GATE_PAUSED_BIT != 0,
            generation: packed & PAUSE_GATE_GENERATION_MASK,
        }
    }

    /// 更新暂停状态并仅在状态真正变化时推进代次
    ///
    /// @param paused `true` 表示暂停采集
    /// @return 暂停状态发生变化时返回 `true`
    pub fn set_paused(&self, paused: bool) -> bool {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            let current_paused = current & PAUSE_GATE_PAUSED_BIT != 0;
            if current_paused == paused {
                return false;
            }
            let next_generation =
                (current & PAUSE_GATE_GENERATION_MASK).wrapping_add(1) & PAUSE_GATE_GENERATION_MASK;
            let next_state = next_generation | if paused { PAUSE_GATE_PAUSED_BIT } else { 0 };
            match self.state.compare_exchange_weak(
                current,
                next_state,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }
}

/// 平台观察被脱敏丢弃的原因
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardDiscardReason {
    /// 暂停期间消费的变化
    Paused,
    /// 恢复后首次保守轮询或轮询期间跨代次的变化
    GenerationChanged,
    /// 平台明确返回没有可投递观察
    Platform,
    /// 观察不包含任何内容表示
    Empty,
    /// 平台敏感状态或正文敏感扫描命中
    Sensitive,
    /// 观察超过单项大小限制
    SizeLimit,
}

/// 单次稳定轮询后的可投递结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPollResult {
    /// 平台暂无变化
    Idle,
    /// 变化已被消费但只产生脱敏丢弃结果
    Discarded {
        /// 脱敏丢弃原因
        reason: ClipboardDiscardReason,
    },
    /// 已通过预检并可供上层处理的观察
    Observed {
        /// 已写回规范化来源应用元数据的观察
        observation: ClipboardObservation,
        /// 在采集侧完成的预检结果
        prepared: PreparedCapture,
    },
}

/// 成功写回后交给上层建立抑制的令牌
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritebackSuppressionToken {
    /// 本次实际写回分配的操作序号
    pub op_id: ClipboardOpId,
    /// 平台返回的写回后变化版本
    pub write_revision: Option<u64>,
    /// 用于匹配自身写回观察的有效表示集合
    pub representations: ClipboardRepresentations,
}

/// 写回抑制状态机对单条后续事件的明确决策
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritebackSuppressionDecision {
    /// 当前没有等待消费的写回抑制
    Inactive,
    /// 事件早于当前写回且不会清除或消耗新抑制
    PredatesWrite,
    /// 事件匹配当前自身写回并被抑制一次
    Suppressed,
    /// 事件代表新的外部变化且已清除当前抑制
    External,
}

/// 成功写回后的自身观察抑制状态机
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WritebackSuppression {
    /// 当前抑制生命周期阶段
    state: WritebackSuppressionState,
}

/// 写回抑制状态机的内部生命周期阶段
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum WritebackSuppressionState {
    /// 尚未建立写回抑制或抑制已被显式清除
    #[default]
    Inactive,
    /// 等待消费的写回令牌
    Armed(WritebackSuppressionToken),
    /// 写回后首次匹配已经消费，后续不早于写回的事件均为外部变化
    Consumed {
        /// 已消费令牌对应的写回操作序号
        op_id: ClipboardOpId,
    },
}

impl WritebackSuppression {
    /// 创建没有活动抑制的状态机
    ///
    /// @return 新的写回抑制状态机
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用一次成功写回令牌建立或替换当前抑制
    ///
    /// 写回失败路径不得调用该入口
    ///
    /// @param token 成功写回产生的抑制令牌
    pub fn arm(&mut self, token: WritebackSuppressionToken) {
        self.state = WritebackSuppressionState::Armed(token);
    }

    /// 清除当前写回抑制
    ///
    /// @return 被清除的抑制令牌，没有活动抑制时返回 `None`
    pub fn clear(&mut self) -> Option<WritebackSuppressionToken> {
        match std::mem::take(&mut self.state) {
            WritebackSuppressionState::Armed(token) => Some(token),
            WritebackSuppressionState::Inactive | WritebackSuppressionState::Consumed { .. } => {
                None
            }
        }
    }

    /// 返回当前活动的写回抑制令牌
    ///
    /// @return 存在活动抑制时返回令牌引用
    pub fn active_token(&self) -> Option<&WritebackSuppressionToken> {
        match &self.state {
            WritebackSuppressionState::Armed(token) => Some(token),
            WritebackSuppressionState::Inactive | WritebackSuppressionState::Consumed { .. } => {
                None
            }
        }
    }

    /// 使用一条可投递观察推进写回抑制状态
    ///
    /// 精确平台版本对优先于内容匹配，无精确版本对时仅抑制第一次匹配观察
    ///
    /// @param op_id 观察对应的平台操作序号
    /// @param observation_revision 观察携带的平台变化版本
    /// @param representations 观察携带的内容表示集合
    /// @return 本次观察的抑制决策
    pub fn observe(
        &mut self,
        op_id: ClipboardOpId,
        observation_revision: Option<u64>,
        representations: &ClipboardRepresentations,
    ) -> WritebackSuppressionDecision {
        let decision = match &self.state {
            WritebackSuppressionState::Inactive => WritebackSuppressionDecision::Inactive,
            WritebackSuppressionState::Consumed { op_id: write_op_id } => {
                if op_id < *write_op_id {
                    WritebackSuppressionDecision::PredatesWrite
                } else {
                    WritebackSuppressionDecision::External
                }
            }
            WritebackSuppressionState::Armed(token) => {
                if op_id < token.op_id {
                    return WritebackSuppressionDecision::PredatesWrite;
                }
                match (token.write_revision, observation_revision) {
                    (Some(expected), Some(actual)) => {
                        if expected == actual {
                            WritebackSuppressionDecision::Suppressed
                        } else {
                            WritebackSuppressionDecision::External
                        }
                    }
                    _ => {
                        let plain_text_fallback = token.representations.plain_text()
                            == Some(representations.plain_text().unwrap_or(""));
                        if token.representations == *representations || plain_text_fallback {
                            WritebackSuppressionDecision::Suppressed
                        } else {
                            WritebackSuppressionDecision::External
                        }
                    }
                }
            }
        };
        if let WritebackSuppressionState::Armed(token) = &self.state {
            if decision == WritebackSuppressionDecision::Suppressed {
                self.state = WritebackSuppressionState::Consumed { op_id: token.op_id };
            } else if decision == WritebackSuppressionDecision::External {
                self.state = WritebackSuppressionState::Inactive;
            }
        }
        decision
    }

    /// 使用平台丢弃事件推进写回抑制状态
    ///
    /// 晚于写回的丢弃事件会清除抑制，早于写回的事件不会影响新抑制
    ///
    /// @param op_id 丢弃事件对应的平台操作序号
    /// @param revision 丢弃事件携带的平台变化版本
    /// @return 本次丢弃事件的抑制决策
    pub fn discard(
        &mut self,
        op_id: ClipboardOpId,
        revision: Option<u64>,
    ) -> WritebackSuppressionDecision {
        let _ = revision;
        self.clear_if_after_write(op_id)
    }

    /// 使用已观察到变化的平台错误推进写回抑制状态
    ///
    /// 晚于写回的已观察变化错误会清除抑制，早于写回的错误不会影响新抑制
    ///
    /// @param op_id 错误事件对应的平台操作序号
    /// @param revision 错误事件携带的平台变化版本
    /// @return 本次错误事件的抑制决策
    pub fn change_observed_error(
        &mut self,
        op_id: ClipboardOpId,
        revision: Option<u64>,
    ) -> WritebackSuppressionDecision {
        let _ = revision;
        self.clear_if_after_write(op_id)
    }

    /// 对不携带可投递内容的写回后事件清除当前抑制
    ///
    /// @param op_id 事件的平台操作序号
    /// @return 没有抑制时为 Inactive，早于写回时为 PredatesWrite，其余为 External
    fn clear_if_after_write(&mut self, op_id: ClipboardOpId) -> WritebackSuppressionDecision {
        match &self.state {
            WritebackSuppressionState::Inactive => WritebackSuppressionDecision::Inactive,
            WritebackSuppressionState::Consumed { op_id: write_op_id } => {
                if op_id < *write_op_id {
                    WritebackSuppressionDecision::PredatesWrite
                } else {
                    WritebackSuppressionDecision::External
                }
            }
            WritebackSuppressionState::Armed(token) => {
                if op_id < token.op_id {
                    return WritebackSuppressionDecision::PredatesWrite;
                }
                self.state = WritebackSuppressionState::Inactive;
                WritebackSuppressionDecision::External
            }
        }
    }
}

/// 串行剪贴板 worker 发出的完成与控制事件
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardWorkerEvent {
    /// 一次平台轮询已经完成
    PollCompleted {
        /// 本次平台轮询分配的操作序号
        op_id: ClipboardOpId,
        /// 轮询完成时对齐的暂停门代次
        generation: u64,
        /// 轮询完成后读取的平台变化版本
        platform_revision: Option<u64>,
        /// 稳定轮询结果或保留失败上下文的平台错误
        result: Result<ClipboardPollResult, ClipboardObservationPollError>,
    },
    /// 写回栅栏已经建立且当前没有在途轮询
    WriteFenceReady {
        /// 当前生效的栅栏请求标识
        request_id: u64,
    },
    /// 栅栏内写回成功并附带抑制令牌
    WriteCompleted {
        /// 对应的栅栏请求标识
        request_id: u64,
        /// 上层据此建立写回抑制的令牌
        token: WritebackSuppressionToken,
    },
    /// 栅栏内写回失败且不产生抑制令牌
    WriteFailed {
        /// 对应的栅栏请求标识
        request_id: u64,
        /// 本次平台写回分配的操作序号
        op_id: ClipboardOpId,
        /// 平台返回的稳定错误
        error: PortError,
    },
    /// 写回栅栏已被取消并释放
    WriteFenceCancelled {
        /// 被取消的栅栏请求标识
        request_id: u64,
    },
    /// 工作线程已完成关闭
    ShutdownCompleted,
    /// 控制命令违反当前协议且未触达平台端口
    ProtocolRejected {
        /// 可关联到命令的请求标识
        request_id: Option<u64>,
        /// 稳定协议错误代码
        code: &'static str,
    },
}

/// 剪贴板 worker 句柄与线程管理错误
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardWorkerError {
    /// 稳定错误代码
    pub code: &'static str,
    /// 面向调用方的错误说明
    pub message: String,
}

impl ClipboardWorkerError {
    /// 创建新的 worker 错误
    ///
    /// @param code 稳定错误代码
    /// @param message 错误说明
    /// @return 新的 worker 错误
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ClipboardWorkerError {
    /// 按稳定错误代码和说明格式化错误
    ///
    /// @param formatter 格式化写入目标
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ClipboardWorkerError {}

/// 可单线程确定性驱动的剪贴板 I/O 核心
///
/// 核心同时拥有观察端口与写回端口，所有实际平台访问共享单调递增的操作序号
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct ClipboardWorkerCore<O, W> {
    /// 平台观察端口
    observer: O,
    /// 平台写回端口
    clipboard: W,
    /// 与界面共享的暂停门
    pause_gate: ClipboardPauseGate,
    /// 下一次平台访问将分配的操作序号
    next_op_id: ClipboardOpId,
    /// 上一次轮询后对齐到的暂停门代次
    aligned_generation: u64,
    /// 当前生效的写回栅栏请求标识
    active_fence: Option<u64>,
}

impl<O, W> ClipboardWorkerCore<O, W>
where
    O: ClipboardObservationPort,
    W: ClipboardPort,
{
    /// 创建串行剪贴板 I/O 核心
    ///
    /// @param observer 平台观察端口
    /// @param clipboard 平台写回端口
    /// @param pause_gate 与界面共享的暂停门
    /// @return 新的剪贴板 I/O 核心
    pub fn new(observer: O, clipboard: W, pause_gate: ClipboardPauseGate) -> Self {
        let aligned_generation = pause_gate.snapshot().generation();
        Self {
            observer,
            clipboard,
            pause_gate,
            next_op_id: 0,
            aligned_generation,
            active_fence: None,
        }
    }

    /// 执行一次平台轮询并完成暂停门对齐与隐私预检
    ///
    /// @return 携带操作序号、平台版本与脱敏结果的轮询完成事件
    pub fn poll_once(&mut self) -> ClipboardWorkerEvent {
        if let Some(request_id) = self.active_fence {
            return ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(request_id),
                code: CLIPBOARD_WORKER_ERROR_POLL_DURING_FENCE,
            };
        }

        let op_id = self.allocate_op_id();
        let before = self.pause_gate.snapshot();
        let conservative_discard =
            before.is_paused() || before.generation() != self.aligned_generation;
        let polled = self.observer.poll_observation();
        let platform_revision = self.observer.last_consumed_revision();
        let after = self.pause_gate.snapshot();
        self.aligned_generation = after.generation();
        let stable_generation = !conservative_discard
            && !after.is_paused()
            && before.generation() == after.generation();

        let result = match polled {
            Ok(ClipboardObservationPoll::Idle) => Ok(ClipboardPollResult::Idle),
            Ok(ClipboardObservationPoll::Discarded) => Ok(ClipboardPollResult::Discarded {
                reason: if stable_generation {
                    ClipboardDiscardReason::Platform
                } else {
                    discard_reason(before, after)
                },
            }),
            Ok(ClipboardObservationPoll::Observed(observation)) => {
                if stable_generation {
                    Ok(prepare_stable_observation(observation))
                } else {
                    Ok(ClipboardPollResult::Discarded {
                        reason: discard_reason(before, after),
                    })
                }
            }
            Err(error) => Err(ClipboardObservationPollError {
                error: error.error,
                change_observed: error.change_observed && stable_generation,
            }),
        };

        ClipboardWorkerEvent::PollCompleted {
            op_id,
            generation: after.generation(),
            platform_revision,
            result,
        }
    }

    /// 建立写回栅栏并阻止新的平台轮询
    ///
    /// @param request_id 本次栅栏的请求标识
    /// @return 栅栏就绪事件或协议拒绝事件
    pub fn begin_write_fence(&mut self, request_id: u64) -> ClipboardWorkerEvent {
        if self.active_fence.is_some() {
            return ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(request_id),
                code: CLIPBOARD_WORKER_ERROR_FENCE_ALREADY_ACTIVE,
            };
        }
        self.active_fence = Some(request_id);
        ClipboardWorkerEvent::WriteFenceReady { request_id }
    }

    /// 在当前写回栅栏内执行一次平台写回
    ///
    /// 无论写回成功还是失败都会释放栅栏，只有成功路径返回抑制令牌
    ///
    /// @param request_id 与当前栅栏匹配的请求标识
    /// @param record 待写回的历史条目
    /// @param representations 待写回的内容表示
    /// @param mode 平台写回模式
    /// @return 写回完成、写回失败或协议拒绝事件
    pub fn write_within_fence(
        &mut self,
        request_id: u64,
        record: ClipRecord,
        representations: ClipboardRepresentations,
        mode: PasteMode,
    ) -> ClipboardWorkerEvent {
        match self.active_fence {
            None => {
                return ClipboardWorkerEvent::ProtocolRejected {
                    request_id: Some(request_id),
                    code: CLIPBOARD_WORKER_ERROR_WRITE_WITHOUT_FENCE,
                };
            }
            Some(active_request_id) if active_request_id != request_id => {
                return ClipboardWorkerEvent::ProtocolRejected {
                    request_id: Some(request_id),
                    code: CLIPBOARD_WORKER_ERROR_WRITE_REQUEST_MISMATCH,
                };
            }
            Some(_) => {}
        }

        let op_id = self.allocate_op_id();
        let write_result = self
            .clipboard
            .write_representations(&record, &representations, mode);
        self.active_fence = None;
        match write_result {
            Ok(()) => {
                let write_revision = self.clipboard.last_write_revision();
                let effective_representations = if representations.is_empty() {
                    ClipboardRepresentations::from_plain_text(
                        record.plain_text.clone().unwrap_or_default(),
                    )
                } else {
                    representations
                };
                ClipboardWorkerEvent::WriteCompleted {
                    request_id,
                    token: WritebackSuppressionToken {
                        op_id,
                        write_revision,
                        representations: effective_representations,
                    },
                }
            }
            Err(error) => ClipboardWorkerEvent::WriteFailed {
                request_id,
                op_id,
                error,
            },
        }
    }

    /// 取消当前写回栅栏并恢复后续轮询资格
    ///
    /// @param request_id 与当前栅栏匹配的请求标识
    /// @return 栅栏取消事件或协议拒绝事件
    pub fn cancel_write_fence(&mut self, request_id: u64) -> ClipboardWorkerEvent {
        match self.active_fence {
            None => ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(request_id),
                code: CLIPBOARD_WORKER_ERROR_CANCEL_WITHOUT_FENCE,
            },
            Some(active_request_id) if active_request_id != request_id => {
                ClipboardWorkerEvent::ProtocolRejected {
                    request_id: Some(request_id),
                    code: CLIPBOARD_WORKER_ERROR_CANCEL_REQUEST_MISMATCH,
                }
            }
            Some(_) => {
                self.active_fence = None;
                ClipboardWorkerEvent::WriteFenceCancelled { request_id }
            }
        }
    }

    /// 生成核心退出完成事件并释放可能存在的栅栏
    ///
    /// @return 关闭完成事件
    pub fn shutdown(&mut self) -> ClipboardWorkerEvent {
        self.active_fence = None;
        ClipboardWorkerEvent::ShutdownCompleted
    }

    /// 返回当前生效的写回栅栏请求标识
    ///
    /// @return 栅栏生效时返回请求标识，否则返回 `None`
    pub fn active_fence_request_id(&self) -> Option<u64> {
        self.active_fence
    }

    /// 返回下一次平台访问将分配的操作序号
    ///
    /// @return 下一个操作序号
    pub fn next_op_id(&self) -> ClipboardOpId {
        self.next_op_id.wrapping_add(1)
    }

    /// 返回与核心共享的暂停门句柄
    ///
    /// @return 暂停门句柄
    pub fn pause_gate(&self) -> ClipboardPauseGate {
        self.pause_gate.clone()
    }

    /// 为下一次实际平台访问分配单调递增的操作序号
    ///
    /// @return 新分配的操作序号
    fn allocate_op_id(&mut self) -> ClipboardOpId {
        self.next_op_id = self.next_op_id.wrapping_add(1);
        self.next_op_id
    }
}

/// 根据轮询前后暂停门快照确定脱敏丢弃原因
///
/// @param before 轮询开始前的暂停门快照
/// @param after 轮询完成后的暂停门快照
/// @return 暂停或跨代次丢弃原因
fn discard_reason(
    before: ClipboardPauseSnapshot,
    after: ClipboardPauseSnapshot,
) -> ClipboardDiscardReason {
    if before.is_paused() || after.is_paused() {
        ClipboardDiscardReason::Paused
    } else {
        ClipboardDiscardReason::GenerationChanged
    }
}

/// 在稳定代次内完成观察预检并写回规范化来源应用
///
/// @param observation 平台返回的原始观察
/// @return 脱敏丢弃结果或包含预检结果的观察
fn prepare_stable_observation(mut observation: ClipboardObservation) -> ClipboardPollResult {
    let prepared = observation.prepare_capture();
    observation.source_app = prepared.source_app.clone();
    if observation.sensitive != SensitiveState::Normal || prepared.contains_sensitive_content {
        return ClipboardPollResult::Discarded {
            reason: ClipboardDiscardReason::Sensitive,
        };
    }
    if prepared.exceeds_size_limit {
        return ClipboardPollResult::Discarded {
            reason: ClipboardDiscardReason::SizeLimit,
        };
    }
    if observation.representations.is_empty() {
        return ClipboardPollResult::Discarded {
            reason: ClipboardDiscardReason::Empty,
        };
    }
    ClipboardPollResult::Observed {
        observation,
        prepared,
    }
}

/// 线程级 worker 句柄接收的控制命令
///
/// @author LumaClip Contributors
/// @since 2026-12-27
enum ClipboardWorkerCommand {
    /// 请求建立写回栅栏
    BeginWriteFence {
        /// 本次栅栏的请求标识
        request_id: u64,
    },
    /// 在当前栅栏内执行一次写回
    WriteWithinFence {
        /// 与当前栅栏匹配的请求标识
        request_id: u64,
        /// 待写回的历史条目
        record: Box<ClipRecord>,
        /// 待写回的内容表示
        representations: ClipboardRepresentations,
        /// 平台写回模式
        mode: PasteMode,
    },
    /// 请求取消当前写回栅栏
    CancelWriteFence {
        /// 与当前栅栏匹配的请求标识
        request_id: u64,
    },
    /// 请求完成当前平台调用后退出
    Shutdown,
}

/// 单批命令处理后的线程流程决定
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandFlow {
    /// 继续轮询或等待下一条命令
    Continue,
    /// 退出工作线程
    Exit,
}

/// 拥有平台端口并运行在独立线程中的串行剪贴板 I/O worker 句柄
///
/// 命令发送端采用无界通道避免调用方阻塞，完成事件通道保持有界背压
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct ClipboardIoWorker {
    /// 向工作线程投递控制命令的无界发送端
    commands: mpsc::Sender<ClipboardWorkerCommand>,
    /// 接收工作线程完成事件的有界接收端
    events: Receiver<ClipboardWorkerEvent>,
    /// 与工作线程共享的暂停门句柄
    pause_gate: ClipboardPauseGate,
    /// 后台工作线程的加入句柄
    thread: Option<JoinHandle<()>>,
}

impl ClipboardIoWorker {
    /// 启动串行剪贴板 I/O 工作线程
    ///
    /// @param observer 平台观察端口
    /// @param clipboard 平台写回端口
    /// @param pause_gate 与界面共享的暂停门
    /// @return 启动成功时返回 worker 句柄，否则返回稳定错误
    /// @throws ClipboardWorkerError 工作线程无法启动时返回
    pub fn spawn<O, W>(
        observer: O,
        clipboard: W,
        pause_gate: ClipboardPauseGate,
    ) -> Result<Self, ClipboardWorkerError>
    where
        O: ClipboardObservationPort + 'static,
        W: ClipboardPort + 'static,
    {
        let core = ClipboardWorkerCore::new(observer, clipboard, pause_gate.clone());
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::sync_channel(CLIPBOARD_WORKER_EVENT_CAPACITY);
        let thread = thread::Builder::new()
            .name(CLIPBOARD_WORKER_THREAD_NAME.to_owned())
            .spawn(move || run_clipboard_worker(core, command_receiver, event_sender))
            .map_err(|error| {
                ClipboardWorkerError::new(
                    CLIPBOARD_WORKER_ERROR_THREAD_SPAWN,
                    format!("无法启动剪贴板工作线程: {error}"),
                )
            })?;
        Ok(Self {
            commands: command_sender,
            events: event_receiver,
            pause_gate,
            thread: Some(thread),
        })
    }

    /// 返回与工作线程共享的暂停门句柄
    ///
    /// @return 暂停门句柄
    pub fn pause_gate(&self) -> ClipboardPauseGate {
        self.pause_gate.clone()
    }

    /// 向工作线程发送建立写回栅栏命令
    ///
    /// @param request_id 本次栅栏的请求标识
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程命令通道关闭时返回
    pub fn begin_write_fence(&self, request_id: u64) -> Result<(), ClipboardWorkerError> {
        self.send_command(ClipboardWorkerCommand::BeginWriteFence { request_id })
    }

    /// 向工作线程发送栅栏内写回命令
    ///
    /// @param request_id 与当前栅栏匹配的请求标识
    /// @param record 待写回的历史条目
    /// @param representations 待写回的内容表示
    /// @param mode 平台写回模式
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程命令通道关闭时返回
    pub fn write_within_fence(
        &self,
        request_id: u64,
        record: ClipRecord,
        representations: ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), ClipboardWorkerError> {
        self.send_command(ClipboardWorkerCommand::WriteWithinFence {
            request_id,
            record: Box::new(record),
            representations,
            mode,
        })
    }

    /// 向工作线程发送取消写回栅栏命令
    ///
    /// @param request_id 与当前栅栏匹配的请求标识
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程命令通道关闭时返回
    pub fn cancel_write_fence(&self, request_id: u64) -> Result<(), ClipboardWorkerError> {
        self.send_command(ClipboardWorkerCommand::CancelWriteFence { request_id })
    }

    /// 请求工作线程在完成当前平台调用后退出
    ///
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程命令通道关闭时返回
    pub fn request_shutdown(&self) -> Result<(), ClipboardWorkerError> {
        self.send_command(ClipboardWorkerCommand::Shutdown)
    }

    /// 非阻塞地尝试接收下一条 worker 完成事件
    ///
    /// @return 暂无事件时返回 `Ok(None)`，有事件时返回 `Ok(Some(event))`
    /// @throws ClipboardWorkerError 完成事件通道关闭时返回
    pub fn try_recv_event(&self) -> Result<Option<ClipboardWorkerEvent>, ClipboardWorkerError> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(ClipboardWorkerError::new(
                CLIPBOARD_WORKER_ERROR_EVENT_CHANNEL_CLOSED,
                "剪贴板 worker 完成事件通道已关闭",
            )),
        }
    }

    /// 在给定超时时间内接收下一条 worker 完成事件
    ///
    /// @param timeout 等待完成事件的最长时间
    /// @return 超时返回 `Ok(None)`，有事件时返回 `Ok(Some(event))`
    /// @throws ClipboardWorkerError 完成事件通道关闭时返回
    pub fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ClipboardWorkerEvent>, ClipboardWorkerError> {
        match self.events.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(ClipboardWorkerError::new(
                CLIPBOARD_WORKER_ERROR_EVENT_CHANNEL_CLOSED,
                "剪贴板 worker 完成事件通道已关闭",
            )),
        }
    }

    /// 等待工作线程退出
    ///
    /// 调用方应先发送关闭命令；本方法会先释放事件与命令通道，避免工作线程因
    /// 完成事件队列已满而无法观察到接收端关闭；仍在进行的平台调用返回后线程退出
    ///
    /// @return 工作线程正常退出时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程发生 panic 时返回
    pub fn join(mut self) -> Result<(), ClipboardWorkerError> {
        let thread = self.thread.take();
        drop(self.events);
        drop(self.commands);
        let Some(thread) = thread else {
            return Ok(());
        };
        thread.join().map_err(|_| {
            ClipboardWorkerError::new(
                CLIPBOARD_WORKER_ERROR_THREAD_PANIC,
                "剪贴板工作线程异常退出",
            )
        })
    }

    /// 将控制命令写入无界命令通道
    ///
    /// @param command 待发送的控制命令
    /// @return 命令成功入队时返回 `Ok(())`
    /// @throws ClipboardWorkerError 工作线程命令通道关闭时返回
    fn send_command(&self, command: ClipboardWorkerCommand) -> Result<(), ClipboardWorkerError> {
        self.commands.send(command).map_err(|_| {
            ClipboardWorkerError::new(
                CLIPBOARD_WORKER_ERROR_COMMAND_CHANNEL_CLOSED,
                "剪贴板 worker 命令通道已关闭",
            )
        })
    }
}

/// 在后台线程中串行驱动剪贴板 I/O 核心
///
/// @param core 串行剪贴板 I/O 核心
/// @param commands 控制命令接收端
/// @param events 有界完成事件发送端
fn run_clipboard_worker<O, W>(
    mut core: ClipboardWorkerCore<O, W>,
    commands: Receiver<ClipboardWorkerCommand>,
    events: SyncSender<ClipboardWorkerEvent>,
) where
    O: ClipboardObservationPort,
    W: ClipboardPort,
{
    loop {
        if process_pending_commands(&mut core, &commands, &events) == CommandFlow::Exit {
            return;
        }

        if core.active_fence_request_id().is_some() {
            match commands.recv() {
                Ok(command) => {
                    if handle_command(&mut core, &events, command) == CommandFlow::Exit {
                        return;
                    }
                }
                Err(_) => return,
            }
            continue;
        }

        let event = core.poll_once();
        let wait = match &event {
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle | ClipboardPollResult::Discarded { .. }),
                ..
            } => Some(CLIPBOARD_WORKER_IDLE_POLL_INTERVAL),
            ClipboardWorkerEvent::PollCompleted { result: Err(_), .. } => {
                Some(CLIPBOARD_WORKER_ERROR_POLL_BACKOFF)
            }
            _ => None,
        };
        if events.send(event).is_err() {
            return;
        }
        if process_pending_commands(&mut core, &commands, &events) == CommandFlow::Exit {
            return;
        }
        if core.active_fence_request_id().is_some() {
            continue;
        }

        if let Some(wait) = wait {
            match commands.recv_timeout(wait) {
                Ok(command) => {
                    if handle_command(&mut core, &events, command) == CommandFlow::Exit {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// 排空当前已经入队的全部控制命令
///
/// @param core 串行剪贴板 I/O 核心
/// @param commands 控制命令接收端
/// @param events 完成事件发送端
/// @return 继续运行或退出线程的流程决定
fn process_pending_commands<O, W>(
    core: &mut ClipboardWorkerCore<O, W>,
    commands: &Receiver<ClipboardWorkerCommand>,
    events: &SyncSender<ClipboardWorkerEvent>,
) -> CommandFlow
where
    O: ClipboardObservationPort,
    W: ClipboardPort,
{
    loop {
        match commands.try_recv() {
            Ok(command) => {
                if handle_command(core, events, command) == CommandFlow::Exit {
                    return CommandFlow::Exit;
                }
            }
            Err(TryRecvError::Empty) => return CommandFlow::Continue,
            Err(TryRecvError::Disconnected) => return CommandFlow::Exit,
        }
    }
}

/// 处理单条控制命令并发送对应事件
///
/// @param core 串行剪贴板 I/O 核心
/// @param events 完成事件发送端
/// @param command 待处理控制命令
/// @return 继续运行或退出线程的流程决定
fn handle_command<O, W>(
    core: &mut ClipboardWorkerCore<O, W>,
    events: &SyncSender<ClipboardWorkerEvent>,
    command: ClipboardWorkerCommand,
) -> CommandFlow
where
    O: ClipboardObservationPort,
    W: ClipboardPort,
{
    let (event, exit_after_send) = match command {
        ClipboardWorkerCommand::BeginWriteFence { request_id } => {
            (core.begin_write_fence(request_id), false)
        }
        ClipboardWorkerCommand::WriteWithinFence {
            request_id,
            record,
            representations,
            mode,
        } => (
            core.write_within_fence(request_id, *record, representations, mode),
            false,
        ),
        ClipboardWorkerCommand::CancelWriteFence { request_id } => {
            (core.cancel_write_fence(request_id), false)
        }
        ClipboardWorkerCommand::Shutdown => (core.shutdown(), true),
    };
    if events.send(event).is_err() || exit_after_send {
        CommandFlow::Exit
    } else {
        CommandFlow::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClipboardRepresentation, MAX_CLIPBOARD_OBJECT_BYTES};
    use clipboard_domain::{ClipKind, ClipRecord, PasteMode, SensitiveState, SourceApp};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    /// 线程测试等待同步屏障的宽松失败兜底时间
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// 单次脚本化轮询的返回值与平台版本
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ScriptedPoll {
        /// 平台轮询结果
        result: Result<ClipboardObservationPoll, ClipboardObservationPollError>,
        /// 本次轮询读取到的平台变化版本
        revision: Option<u64>,
    }

    /// 按脚本返回结果的观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ScriptedObservationPort {
        /// 待执行的轮询脚本
        script: VecDeque<ScriptedPoll>,
        /// 最近一次轮询携带的平台版本
        last_revision: Option<u64>,
        /// 实际被调用的轮询次数
        calls: usize,
        /// 首次轮询期间执行的暂停门变更
        gate_toggle: Option<(ClipboardPauseGate, bool)>,
    }

    impl ScriptedObservationPort {
        /// 使用轮询脚本创建假观察端口
        ///
        /// @param script 按顺序执行的轮询结果
        /// @return 新的假观察端口
        fn new(script: impl IntoIterator<Item = ScriptedPoll>) -> Self {
            Self {
                script: script.into_iter().collect(),
                last_revision: None,
                calls: 0,
                gate_toggle: None,
            }
        }

        /// 配置首次轮询期间切换暂停门，用于模拟跨代次变化
        ///
        /// @param gate 需要在轮询期间变更的暂停门
        /// @param return_to_running 是否在轮询期间恢复为运行中
        /// @return 配置后的假观察端口
        fn with_gate_toggle(mut self, gate: ClipboardPauseGate, return_to_running: bool) -> Self {
            self.gate_toggle = Some((gate, return_to_running));
            self
        }
    }

    impl ClipboardObservationPort for ScriptedObservationPort {
        /// 返回脚本中的下一条观察结果
        ///
        /// @return 有变化时返回观察结果，没有变化时返回 `None`
        /// @throws PortError 平台读取失败时返回
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            match self.poll_observation().map_err(|error| error.error)? {
                ClipboardObservationPoll::Observed(observation) => Ok(Some(observation)),
                ClipboardObservationPoll::Idle | ClipboardObservationPoll::Discarded => Ok(None),
            }
        }

        /// 按脚本执行一次轮询并记录平台版本
        ///
        /// @return 脚本给出的轮询结果
        /// @throws ClipboardObservationPollError 脚本给出平台错误时返回
        fn poll_observation(
            &mut self,
        ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
            self.calls += 1;
            let poll = self.script.pop_front().unwrap_or(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            });
            self.last_revision = poll.revision;
            if let Some((gate, return_to_running)) = self.gate_toggle.take() {
                gate.set_paused(true);
                if return_to_running {
                    gate.set_paused(false);
                }
            }
            poll.result
        }

        /// 返回最近一次轮询携带的平台版本
        ///
        /// @return 最近一次轮询的平台版本
        fn last_consumed_revision(&self) -> Option<u64> {
            self.last_revision
        }
    }

    /// 按脚本返回结果的写回端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ScriptedClipboardPort {
        /// 每次写回成功时记录的结果与版本
        script: VecDeque<Result<Option<u64>, PortError>>,
        /// 已记录的全部写回请求
        writes: Vec<(i64, ClipboardRepresentations, PasteMode)>,
        /// 最近一次写回后的平台版本
        last_revision: Option<u64>,
    }

    impl ScriptedClipboardPort {
        /// 使用写回脚本创建假写回端口
        ///
        /// @param script 按顺序执行的写回结果
        /// @return 新的假写回端口
        fn new(script: impl IntoIterator<Item = Result<Option<u64>, PortError>>) -> Self {
            Self {
                script: script.into_iter().collect(),
                writes: Vec::new(),
                last_revision: None,
            }
        }
    }

    impl ClipboardPort for ScriptedClipboardPort {
        /// 记录纯文本写回请求
        ///
        /// @param record 待写回条目
        /// @param mode 写回模式
        /// @return 写回成功时返回 `Ok(())`
        /// @throws PortError 写回失败时返回
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            self.write_representations(
                record,
                &ClipboardRepresentations::from_plain_text(
                    record.plain_text.clone().unwrap_or_default(),
                ),
                mode,
            )
        }

        /// 记录多表示写回请求并返回脚本结果
        ///
        /// @param record 待写回条目
        /// @param representations 待写回的内容表示
        /// @param mode 写回模式
        /// @return 写回成功时返回 `Ok(())`
        /// @throws PortError 写回失败时返回
        fn write_representations(
            &mut self,
            record: &ClipRecord,
            representations: &ClipboardRepresentations,
            mode: PasteMode,
        ) -> Result<(), PortError> {
            self.writes.push((record.id, representations.clone(), mode));
            let result = self.script.pop_front().unwrap_or(Ok(None));
            match result {
                Ok(revision) => {
                    self.last_revision = revision;
                    Ok(())
                }
                Err(error) => {
                    self.last_revision = None;
                    Err(error)
                }
            }
        }

        /// 返回最近一次成功写回后的平台版本
        ///
        /// @return 最近一次写回后的平台版本
        fn last_write_revision(&self) -> Option<u64> {
            self.last_revision
        }
    }

    /// 创建测试用剪贴板条目
    ///
    /// @param id 条目标识
    /// @param plain_text 纯文本正文
    /// @return 测试用剪贴板条目
    fn record(id: i64, plain_text: &str) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: plain_text.to_owned(),
            plain_text: Some(plain_text.to_owned()),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 由测试逐次释放的观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ControlledObservationPort {
        /// 每次进入轮询时通知测试的发送端
        started: mpsc::Sender<()>,
        /// 测试释放每次轮询时发送的结果
        responses: mpsc::Receiver<ScriptedPoll>,
        /// 最近一次轮询携带的平台版本
        last_revision: Option<u64>,
    }

    impl ClipboardObservationPort for ControlledObservationPort {
        /// 返回下一次由测试释放的观察结果
        ///
        /// @return 有变化时返回观察结果，没有变化时返回 `None`
        /// @throws PortError 平台读取失败时返回
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            match self.poll_observation().map_err(|error| error.error)? {
                ClipboardObservationPoll::Observed(observation) => Ok(Some(observation)),
                ClipboardObservationPoll::Idle | ClipboardObservationPoll::Discarded => Ok(None),
            }
        }

        /// 通知测试轮询已开始并阻塞到测试释放结果
        ///
        /// @return 测试释放的轮询结果
        /// @throws ClipboardObservationPollError 测试释放平台错误时返回
        fn poll_observation(
            &mut self,
        ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
            let _ = self.started.send(());
            let poll = self.responses.recv().unwrap_or(ScriptedPoll {
                result: Err(ClipboardObservationPollError {
                    error: PortError::new("fake_observer_closed", "测试观察端口已关闭"),
                    change_observed: false,
                }),
                revision: None,
            });
            self.last_revision = poll.revision;
            poll.result
        }

        /// 返回最近一次轮询携带的平台版本
        ///
        /// @return 最近一次轮询的平台版本
        fn last_consumed_revision(&self) -> Option<u64> {
            self.last_revision
        }
    }

    /// 由测试释放写回结果并统计调用次数的写回端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ControlledClipboardPort {
        /// 每次写回开始时通知测试的发送端
        started: mpsc::Sender<i64>,
        /// 测试释放写回结果的接收端
        results: mpsc::Receiver<Result<Option<u64>, PortError>>,
        /// 实际进入平台写回端口的次数
        write_count: Arc<AtomicUsize>,
        /// 最近一次写回后的平台版本
        last_revision: Option<u64>,
    }

    /// 测试控制的写回端口及其同步通道
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct ControlledClipboardHarness {
        /// 注入 worker 的写回端口
        port: ControlledClipboardPort,
        /// 每次写回开始通知的接收端
        started: mpsc::Receiver<i64>,
        /// 释放写回结果的发送端
        results: mpsc::Sender<Result<Option<u64>, PortError>>,
        /// 实际进入平台写回端口的次数
        write_count: Arc<AtomicUsize>,
    }

    impl ClipboardPort for ControlledClipboardPort {
        /// 记录纯文本写回请求
        ///
        /// @param record 待写回条目
        /// @param mode 写回模式
        /// @return 写回成功时返回 `Ok(())`
        /// @throws PortError 写回失败时返回
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            self.write_representations(
                record,
                &ClipboardRepresentations::from_plain_text(
                    record.plain_text.clone().unwrap_or_default(),
                ),
                mode,
            )
        }

        /// 通知测试写回已开始并等待测试释放结果
        ///
        /// @param record 待写回条目
        /// @param _representations 待写回的内容表示
        /// @param _mode 写回模式
        /// @return 写回成功时返回 `Ok(())`
        /// @throws PortError 写回失败时返回
        fn write_representations(
            &mut self,
            record: &ClipRecord,
            _representations: &ClipboardRepresentations,
            _mode: PasteMode,
        ) -> Result<(), PortError> {
            self.write_count.fetch_add(1, Ordering::SeqCst);
            let _ = self.started.send(record.id);
            let result = self.results.recv().unwrap_or(Err(PortError::new(
                "fake_clipboard_closed",
                "测试写回端口已关闭",
            )));
            match result {
                Ok(revision) => {
                    self.last_revision = revision;
                    Ok(())
                }
                Err(error) => {
                    self.last_revision = None;
                    Err(error)
                }
            }
        }

        /// 返回最近一次成功写回后的平台版本
        ///
        /// @return 最近一次写回后的平台版本
        fn last_write_revision(&self) -> Option<u64> {
            self.last_revision
        }
    }

    /// 等待一次平台轮询进入阻塞点
    ///
    /// @param started 轮询开始通知的接收端
    fn wait_poll_started(started: &mpsc::Receiver<()>) {
        started
            .recv_timeout(TEST_TIMEOUT)
            .expect("等待轮询开始超时");
    }

    /// 从 worker 句柄接收一条事件并等待宽松兜底时间
    ///
    /// @param worker 正在运行的 worker 句柄
    /// @return 收到的完成或控制事件
    fn recv_event(worker: &ClipboardIoWorker) -> ClipboardWorkerEvent {
        worker
            .recv_event_timeout(TEST_TIMEOUT)
            .expect("接收事件时通道意外断开")
            .expect("等待 worker 事件超时")
    }

    /// 创建一组由测试控制的观察端口与释放端
    ///
    /// @return 观察端口、轮询开始接收端和轮询结果发送端
    fn controlled_observer() -> (
        ControlledObservationPort,
        mpsc::Receiver<()>,
        mpsc::Sender<ScriptedPoll>,
    ) {
        let (started_tx, started_rx) = mpsc::channel();
        let (responses_tx, responses_rx) = mpsc::channel();
        (
            ControlledObservationPort {
                started: started_tx,
                responses: responses_rx,
                last_revision: None,
            },
            started_rx,
            responses_tx,
        )
    }

    /// 创建一组由测试控制的写回端口与释放端
    ///
    /// @return 写回端口、写回开始接收端、写回结果发送端和写回计数
    fn controlled_clipboard() -> ControlledClipboardHarness {
        let (started_tx, started_rx) = mpsc::channel();
        let (results_tx, results_rx) = mpsc::channel();
        let write_count = Arc::new(AtomicUsize::new(0));
        ControlledClipboardHarness {
            port: ControlledClipboardPort {
                started: started_tx,
                results: results_rx,
                write_count: write_count.clone(),
                last_revision: None,
            },
            started: started_rx,
            results: results_tx,
            write_count,
        }
    }

    /// 验证栅栏等待在途轮询完成并在栅栏期间阻止新轮询
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn thread_fence_waits_for_inflight_poll_and_blocks_next_poll() {
        let gate = ClipboardPauseGate::new();
        let (observer, poll_started, poll_release) = controlled_observer();
        let ControlledClipboardHarness {
            port: clipboard,
            write_count,
            ..
        } = controlled_clipboard();
        let worker = ClipboardIoWorker::spawn(observer, clipboard, gate).expect("启动 worker 失败");

        wait_poll_started(&poll_started);
        worker.begin_write_fence(42).expect("发送栅栏命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("first", None, 1),
                )),
                revision: Some(7),
            })
            .expect("释放轮询失败");

        let first = recv_event(&worker);
        let ClipboardWorkerEvent::PollCompleted {
            op_id,
            platform_revision,
            result: Ok(ClipboardPollResult::Observed { .. }),
            ..
        } = first
        else {
            panic!("栅栏建立前应先收到在途轮询的完成事件");
        };
        assert_eq!(op_id, 1);
        assert_eq!(platform_revision, Some(7));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 42 }
        );
        assert_eq!(
            worker.try_recv_event().expect("非阻塞接收事件失败"),
            None,
            "栅栏建立后不应再产生轮询完成事件"
        );

        worker.cancel_write_fence(42).expect("发送取消命令失败");
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceCancelled { request_id: 42 }
        );
        wait_poll_started(&poll_started);
        assert_eq!(write_count.load(Ordering::SeqCst), 0);

        worker.request_shutdown().expect("发送关闭命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(recv_event(&worker), ClipboardWorkerEvent::ShutdownCompleted);
        worker.join().expect("等待 worker 退出失败");
    }

    /// 验证栅栏内写回成功与失败的操作序号、令牌及栅栏释放
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn thread_write_within_fence_orders_op_ids_and_failure_releases_fence() {
        let gate = ClipboardPauseGate::new();
        let (observer, poll_started, poll_release) = controlled_observer();
        let ControlledClipboardHarness {
            port: clipboard,
            started: write_started,
            results: write_release,
            write_count,
        } = controlled_clipboard();
        let worker = ClipboardIoWorker::spawn(observer, clipboard, gate).expect("启动 worker 失败");

        wait_poll_started(&poll_started);
        worker.begin_write_fence(10).expect("发送栅栏命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("first", None, 1),
                )),
                revision: Some(7),
            })
            .expect("释放轮询失败");
        let ClipboardWorkerEvent::PollCompleted { op_id: poll_op, .. } = recv_event(&worker) else {
            panic!("应首先收到轮询完成事件");
        };
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 10 }
        );

        let representations = ClipboardRepresentations::from_plain_text("first");
        write_release.send(Ok(Some(9))).expect("释放写回结果失败");
        worker
            .write_within_fence(
                10,
                record(1, "first"),
                representations.clone(),
                PasteMode::Default,
            )
            .expect("发送写回命令失败");
        assert_eq!(
            write_started
                .recv_timeout(TEST_TIMEOUT)
                .expect("等待写回开始超时"),
            1
        );
        let ClipboardWorkerEvent::WriteCompleted { request_id, token } = recv_event(&worker) else {
            panic!("写回应成功完成");
        };
        assert_eq!(request_id, 10);
        assert!(token.op_id > poll_op);
        assert_eq!(token.write_revision, Some(9));
        assert_eq!(token.representations, representations);
        assert_eq!(write_count.load(Ordering::SeqCst), 1);

        wait_poll_started(&poll_started);
        worker.begin_write_fence(20).expect("发送第二道栅栏失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        let ClipboardWorkerEvent::PollCompleted {
            op_id: second_poll_op,
            ..
        } = recv_event(&worker)
        else {
            panic!("应收到第二次轮询完成事件");
        };
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 20 }
        );

        write_release
            .send(Err(PortError::new("fake_write_failed", "测试写回失败")))
            .expect("释放失败写回结果失败");
        worker
            .write_within_fence(
                20,
                record(2, "second"),
                ClipboardRepresentations::from_plain_text("second"),
                PasteMode::PlainText,
            )
            .expect("发送失败写回命令失败");
        assert_eq!(
            write_started
                .recv_timeout(TEST_TIMEOUT)
                .expect("等待失败写回开始超时"),
            2
        );
        let ClipboardWorkerEvent::WriteFailed {
            request_id,
            op_id: failed_write_op,
            error,
        } = recv_event(&worker)
        else {
            panic!("写回失败应发送 WriteFailed");
        };
        assert_eq!(request_id, 20);
        assert!(failed_write_op > second_poll_op);
        assert_eq!(error.code, "fake_write_failed");

        wait_poll_started(&poll_started);
        worker.begin_write_fence(21).expect("发送新栅栏失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 21 }
        );

        worker.cancel_write_fence(21).expect("发送取消命令失败");
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceCancelled { request_id: 21 }
        );
        wait_poll_started(&poll_started);
        worker.request_shutdown().expect("发送关闭命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(recv_event(&worker), ClipboardWorkerEvent::ShutdownCompleted);
        worker.join().expect("等待 worker 退出失败");
    }

    /// 验证取消栅栏会恢复轮询且栅栏内关闭能够完成退出
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn thread_cancel_resumes_polling_and_shutdown_inside_fence_completes() {
        let gate = ClipboardPauseGate::new();
        let (observer, poll_started, poll_release) = controlled_observer();
        let clipboard = controlled_clipboard().port;
        let worker = ClipboardIoWorker::spawn(observer, clipboard, gate).expect("启动 worker 失败");

        wait_poll_started(&poll_started);
        worker.begin_write_fence(1).expect("发送栅栏命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 1 }
        );
        worker.cancel_write_fence(1).expect("发送取消命令失败");
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceCancelled { request_id: 1 }
        );
        wait_poll_started(&poll_started);

        worker.begin_write_fence(2).expect("发送第二道栅栏失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 2 }
        );

        worker.request_shutdown().expect("发送关闭命令失败");
        assert_eq!(recv_event(&worker), ClipboardWorkerEvent::ShutdownCompleted);
        worker.join().expect("等待 worker 退出失败");
    }

    /// 验证栅栏外关闭会完成当前轮询后退出
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn thread_shutdown_outside_fence_completes_after_inflight_poll() {
        let gate = ClipboardPauseGate::new();
        let (observer, poll_started, poll_release) = controlled_observer();
        let clipboard = controlled_clipboard().port;
        let worker = ClipboardIoWorker::spawn(observer, clipboard, gate).expect("启动 worker 失败");

        wait_poll_started(&poll_started);
        worker.request_shutdown().expect("发送关闭命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(recv_event(&worker), ClipboardWorkerEvent::ShutdownCompleted);
        worker.join().expect("等待 worker 退出失败");
    }

    /// 验证无栅栏或请求标识不匹配的写回不会触达平台端口或破坏现有栅栏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn thread_rejects_unmatched_writes_without_touching_port_or_breaking_fence() {
        let gate = ClipboardPauseGate::new();
        let (observer, poll_started, poll_release) = controlled_observer();
        let ControlledClipboardHarness {
            port: clipboard,
            results: write_release,
            write_count,
            ..
        } = controlled_clipboard();
        let worker = ClipboardIoWorker::spawn(observer, clipboard, gate).expect("启动 worker 失败");

        wait_poll_started(&poll_started);
        worker.begin_write_fence(30).expect("发送栅栏命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 30 }
        );

        worker
            .write_within_fence(
                31,
                record(1, "rejected"),
                ClipboardRepresentations::from_plain_text("rejected"),
                PasteMode::Default,
            )
            .expect("发送不匹配写回失败");
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(31),
                code: CLIPBOARD_WORKER_ERROR_WRITE_REQUEST_MISMATCH,
            }
        );
        assert_eq!(write_count.load(Ordering::SeqCst), 0);

        worker.cancel_write_fence(31).expect("发送不匹配取消失败");
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(31),
                code: CLIPBOARD_WORKER_ERROR_CANCEL_REQUEST_MISMATCH,
            }
        );

        write_release.send(Ok(Some(40))).expect("释放写回结果失败");
        worker
            .write_within_fence(
                30,
                record(2, "accepted"),
                ClipboardRepresentations::from_plain_text("accepted"),
                PasteMode::Default,
            )
            .expect("发送匹配写回失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::WriteCompleted { request_id: 30, .. }
        ));
        assert_eq!(write_count.load(Ordering::SeqCst), 1);

        wait_poll_started(&poll_started);
        worker
            .write_within_fence(
                40,
                record(3, "without-fence"),
                ClipboardRepresentations::from_plain_text("without-fence"),
                PasteMode::Default,
            )
            .expect("发送无栅栏写回失败");
        worker.cancel_write_fence(40).expect("发送无栅栏取消失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(40),
                code: CLIPBOARD_WORKER_ERROR_WRITE_WITHOUT_FENCE,
            }
        );
        assert_eq!(
            recv_event(&worker),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(40),
                code: CLIPBOARD_WORKER_ERROR_CANCEL_WITHOUT_FENCE,
            }
        );
        assert_eq!(write_count.load(Ordering::SeqCst), 1);

        wait_poll_started(&poll_started);
        worker.request_shutdown().expect("发送关闭命令失败");
        poll_release
            .send(ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            })
            .expect("释放轮询失败");
        assert!(matches!(
            recv_event(&worker),
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Idle),
                ..
            }
        ));
        assert_eq!(recv_event(&worker), ClipboardWorkerEvent::ShutdownCompleted);
        worker.join().expect("等待 worker 退出失败");
    }

    /// 验证轮询与写回共享单调递增操作序号并携带各自平台版本
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn polls_and_writes_share_monotonic_op_ids_and_revisions() {
        let gate = ClipboardPauseGate::new();
        let observer = ScriptedObservationPort::new([
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("alpha", None, 1),
                )),
                revision: Some(11),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("beta", None, 2),
                )),
                revision: Some(13),
            },
        ]);
        let clipboard = ScriptedClipboardPort::new([Ok(Some(12))]);
        let mut core = ClipboardWorkerCore::new(observer, clipboard, gate);

        let first_poll = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            op_id: first_poll_id,
            platform_revision: first_poll_revision,
            result: Ok(ClipboardPollResult::Observed { .. }),
            ..
        } = first_poll
        else {
            panic!("首次稳定轮询应产生观察完成事件");
        };
        assert_eq!(first_poll_id, 1);
        assert_eq!(first_poll_revision, Some(11));

        assert_eq!(
            core.begin_write_fence(7),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 7 }
        );
        let write_event = core.write_within_fence(
            7,
            record(1, "alpha"),
            ClipboardRepresentations::from_plain_text("alpha"),
            PasteMode::Default,
        );
        let ClipboardWorkerEvent::WriteCompleted { token, .. } = write_event else {
            panic!("匹配栅栏的写回应成功");
        };
        assert_eq!(token.op_id, 2);
        assert_eq!(token.write_revision, Some(12));

        let second_poll = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            op_id: second_poll_id,
            platform_revision: second_poll_revision,
            result: Ok(ClipboardPollResult::Observed { .. }),
            ..
        } = second_poll
        else {
            panic!("第二次稳定轮询应产生观察完成事件");
        };
        assert_eq!(second_poll_id, 3);
        assert_eq!(second_poll_revision, Some(13));
    }

    /// 验证稳定代次内观察会完成预检并规范化来源应用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn stable_observation_prepares_capture_and_normalizes_source() {
        let gate = ClipboardPauseGate::new();
        let raw_source = SourceApp {
            process_name:
                "/Applications/Visual Studio Code.app/Contents/MacOS/Code --type=renderer"
                    .to_owned(),
            display_name: Some("Visual Studio Code".to_owned()),
        };
        let observation = ClipboardObservation::new("hello", Some(raw_source), 10);
        let expected_prepared = observation.prepare_capture();
        let observer = ScriptedObservationPort::new([ScriptedPoll {
            result: Ok(ClipboardObservationPoll::Observed(observation)),
            revision: Some(5),
        }]);
        let clipboard = ScriptedClipboardPort::new([]);
        let mut core = ClipboardWorkerCore::new(observer, clipboard, gate);

        let event = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            result:
                Ok(ClipboardPollResult::Observed {
                    observation,
                    prepared,
                }),
            ..
        } = event
        else {
            panic!("稳定代次内的普通观察应产生 Observed");
        };
        assert_eq!(prepared, expected_prepared);
        assert_eq!(observation.source_app, expected_prepared.source_app);
        assert_eq!(
            observation
                .source_app
                .as_ref()
                .map(|app| app.process_name.as_str()),
            Some("Code")
        );
    }

    /// 验证暂停、恢复首轮与轮询期间跨代次均只产生脱敏丢弃
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn paused_resume_and_generation_changes_discard_without_payload() {
        let gate = ClipboardPauseGate::new();
        let secret = "password=hidden-in-paused-observation";
        let observer = ScriptedObservationPort::new([
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new(secret, None, 1),
                )),
                revision: Some(1),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new(secret, None, 2),
                )),
                revision: Some(2),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("visible", None, 3),
                )),
                revision: Some(3),
            },
        ]);
        let clipboard = ScriptedClipboardPort::new([]);
        let mut core = ClipboardWorkerCore::new(observer, clipboard, gate.clone());

        assert!(gate.set_paused(true));
        let paused = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Discarded { reason }),
            ..
        } = &paused
        else {
            panic!("暂停期间的变化应被丢弃");
        };
        assert_eq!(*reason, ClipboardDiscardReason::Paused);
        assert!(!format!("{paused:?}").contains(secret));

        assert!(gate.set_paused(false));
        let resumed_first = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Discarded { reason }),
            ..
        } = resumed_first
        else {
            panic!("恢复后的首次保守轮询应被丢弃");
        };
        assert_eq!(reason, ClipboardDiscardReason::GenerationChanged);

        let stable = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Observed { observation, .. }),
            ..
        } = stable
        else {
            panic!("重新对齐后的稳定轮询应产生观察");
        };
        assert_eq!(observation.plain_text(), "visible");
    }

    /// 验证没有抑制令牌时所有事件决策均为 Inactive
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_is_inactive_without_token() {
        let mut suppression = WritebackSuppression::new();
        let representations = ClipboardRepresentations::from_plain_text("same");

        assert_eq!(
            suppression.observe(1, Some(1), &representations),
            WritebackSuppressionDecision::Inactive
        );
        assert_eq!(
            suppression.discard(2, Some(2)),
            WritebackSuppressionDecision::Inactive
        );
        assert_eq!(
            suppression.change_observed_error(3, Some(3)),
            WritebackSuppressionDecision::Inactive
        );
        assert_eq!(suppression.active_token(), None);
    }

    /// 验证早于写回的观察、丢弃与错误不会清除新抑制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_predates_write_does_not_consume_new_token() {
        let representations = ClipboardRepresentations::from_plain_text("same");
        let token = WritebackSuppressionToken {
            op_id: 10,
            write_revision: Some(100),
            representations: representations.clone(),
        };
        let mut suppression = WritebackSuppression::new();
        suppression.arm(token.clone());

        assert_eq!(
            suppression.observe(9, Some(100), &representations),
            WritebackSuppressionDecision::PredatesWrite
        );
        assert_eq!(
            suppression.discard(9, Some(100)),
            WritebackSuppressionDecision::PredatesWrite
        );
        assert_eq!(
            suppression.change_observed_error(9, Some(100)),
            WritebackSuppressionDecision::PredatesWrite
        );
        assert_eq!(suppression.active_token(), Some(&token));
        assert_eq!(
            suppression.observe(11, Some(100), &representations),
            WritebackSuppressionDecision::Suppressed
        );
        assert_eq!(suppression.active_token(), None);
    }

    /// 验证精确版本对仅在相等时抑制一次且不同版本即使内容相同也视为外部复制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_exact_revision_requires_equality_and_consumes_once() {
        let representations = ClipboardRepresentations::from_plain_text("same");
        let mut suppression = WritebackSuppression::new();
        suppression.arm(WritebackSuppressionToken {
            op_id: 10,
            write_revision: Some(100),
            representations: representations.clone(),
        });

        assert_eq!(
            suppression.observe(11, Some(101), &representations),
            WritebackSuppressionDecision::External
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(12, Some(101), &representations),
            WritebackSuppressionDecision::Inactive
        );

        suppression.arm(WritebackSuppressionToken {
            op_id: 20,
            write_revision: Some(200),
            representations: representations.clone(),
        });
        assert_eq!(
            suppression.observe(21, Some(200), &representations),
            WritebackSuppressionDecision::Suppressed
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(22, Some(200), &representations),
            WritebackSuppressionDecision::External
        );
    }

    /// 验证无精确版本对时只抑制写回后第一次内容匹配且不匹配会清除抑制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_without_exact_revision_suppresses_first_match_only() {
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("same".to_owned()),
            ClipboardRepresentation::Html("<b>same</b>".to_owned()),
        ]);
        let other = ClipboardRepresentations::from_plain_text("other");
        let mut suppression = WritebackSuppression::new();
        suppression.arm(WritebackSuppressionToken {
            op_id: 10,
            write_revision: None,
            representations: representations.clone(),
        });

        assert_eq!(
            suppression.observe(11, Some(42), &representations),
            WritebackSuppressionDecision::Suppressed
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(12, Some(42), &representations),
            WritebackSuppressionDecision::External
        );

        suppression.arm(WritebackSuppressionToken {
            op_id: 20,
            write_revision: Some(200),
            representations: representations.clone(),
        });
        assert_eq!(
            suppression.observe(21, None, &other),
            WritebackSuppressionDecision::External
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(22, None, &representations),
            WritebackSuppressionDecision::Inactive
        );
    }

    /// 验证无精确版本对时完整表示相等或纯文本回退相等均可匹配
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_matches_full_set_or_plain_text_fallback() {
        let written = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("hello".to_owned()),
            ClipboardRepresentation::Html("<b>hello</b>".to_owned()),
        ]);
        let fallback_match = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("hello".to_owned()),
            ClipboardRepresentation::Uri {
                uri: "https://example.test".to_owned(),
            },
        ]);
        let mut suppression = WritebackSuppression::new();
        suppression.arm(WritebackSuppressionToken {
            op_id: 10,
            write_revision: Some(100),
            representations: written,
        });
        assert_eq!(
            suppression.observe(11, None, &fallback_match),
            WritebackSuppressionDecision::Suppressed
        );

        let image = ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".to_owned(),
            data: vec![1, 2, 3],
        }]);
        suppression.arm(WritebackSuppressionToken {
            op_id: 20,
            write_revision: None,
            representations: image.clone(),
        });
        assert_eq!(
            suppression.observe(21, Some(201), &image),
            WritebackSuppressionDecision::Suppressed
        );
    }

    /// 验证写回后的不匹配观察、丢弃事件与已观察变化错误都会清除抑制
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_mismatch_discard_and_error_clear_token() {
        let written = ClipboardRepresentations::from_plain_text("same");
        let other = ClipboardRepresentations::from_plain_text("other");
        let mut suppression = WritebackSuppression::new();
        let token = WritebackSuppressionToken {
            op_id: 10,
            write_revision: Some(100),
            representations: written.clone(),
        };

        suppression.arm(token.clone());
        assert_eq!(
            suppression.observe(11, None, &other),
            WritebackSuppressionDecision::External
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(12, None, &written),
            WritebackSuppressionDecision::Inactive
        );

        suppression.arm(token.clone());
        assert_eq!(
            suppression.discard(11, Some(100)),
            WritebackSuppressionDecision::External
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(12, None, &written),
            WritebackSuppressionDecision::Inactive
        );

        suppression.arm(token);
        assert_eq!(
            suppression.change_observed_error(11, Some(100)),
            WritebackSuppressionDecision::External
        );
        assert_eq!(suppression.active_token(), None);
        assert_eq!(
            suppression.observe(12, None, &written),
            WritebackSuppressionDecision::Inactive
        );
    }

    /// 验证新的成功写回令牌替换旧抑制并保留操作序号边界
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn writeback_suppression_new_successful_write_replaces_old_token() {
        let first = ClipboardRepresentations::from_plain_text("first");
        let second = ClipboardRepresentations::from_plain_text("second");
        let mut suppression = WritebackSuppression::new();
        suppression.arm(WritebackSuppressionToken {
            op_id: 10,
            write_revision: None,
            representations: first.clone(),
        });
        suppression.arm(WritebackSuppressionToken {
            op_id: 20,
            write_revision: None,
            representations: second.clone(),
        });

        assert_eq!(
            suppression.observe(15, None, &first),
            WritebackSuppressionDecision::PredatesWrite
        );
        assert_eq!(
            suppression.active_token().map(|token| token.op_id),
            Some(20)
        );
        assert_eq!(
            suppression.observe(21, None, &second),
            WritebackSuppressionDecision::Suppressed
        );
        assert_eq!(suppression.active_token(), None);
    }

    /// 验证暂停门只在状态变化时推进代次且快照保持一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn pause_gate_advances_generation_only_when_state_changes() {
        let gate = ClipboardPauseGate::new();
        assert_eq!(
            gate.snapshot(),
            ClipboardPauseSnapshot {
                paused: false,
                generation: 0
            }
        );
        assert!(!gate.set_paused(false));
        assert_eq!(gate.snapshot().generation(), 0);
        assert!(gate.set_paused(true));
        assert!(gate.snapshot().is_paused());
        assert_eq!(gate.snapshot().generation(), 1);
        assert!(!gate.set_paused(true));
        assert_eq!(gate.snapshot().generation(), 1);
        assert!(gate.set_paused(false));
        assert!(!gate.snapshot().is_paused());
        assert_eq!(gate.snapshot().generation(), 2);
    }

    /// 验证敏感状态、敏感正文、空表示、超限与平台丢弃分别产生正确脱敏原因
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn privacy_discards_classify_reasons_without_payload() {
        let secret = "password=hidden-secret-value";
        let sensitive_state =
            ClipboardObservation::with_sensitive_state(secret, None, 1, SensitiveState::Excluded);
        let sensitive_content = ClipboardObservation::new(secret, None, 2);
        let empty = ClipboardObservation::with_representations(
            ClipboardRepresentations::default(),
            None,
            3,
        );
        let mut oversized_text = String::with_capacity(MAX_CLIPBOARD_OBJECT_BYTES + 9);
        oversized_text.push_str("password=");
        oversized_text.push_str(&"x".repeat(MAX_CLIPBOARD_OBJECT_BYTES));
        let oversized = ClipboardObservation::new(oversized_text, None, 4);
        let observer = ScriptedObservationPort::new([
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(sensitive_state)),
                revision: Some(1),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(sensitive_content)),
                revision: Some(2),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(empty)),
                revision: Some(3),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(oversized)),
                revision: Some(4),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Discarded),
                revision: Some(5),
            },
        ]);
        let clipboard = ScriptedClipboardPort::new([]);
        let mut core = ClipboardWorkerCore::new(observer, clipboard, ClipboardPauseGate::new());

        let expected_reasons = [
            ClipboardDiscardReason::Sensitive,
            ClipboardDiscardReason::Sensitive,
            ClipboardDiscardReason::Empty,
            ClipboardDiscardReason::SizeLimit,
            ClipboardDiscardReason::Platform,
        ];
        for (index, expected_reason) in expected_reasons.into_iter().enumerate() {
            let event = core.poll_once();
            let ClipboardWorkerEvent::PollCompleted {
                op_id,
                platform_revision,
                result: Ok(ClipboardPollResult::Discarded { reason }),
                ..
            } = &event
            else {
                panic!("第 {} 次轮询应产生脱敏 Discarded", index + 1);
            };
            assert_eq!(*op_id, index as u64 + 1);
            assert_eq!(*platform_revision, Some(index as u64 + 1));
            assert_eq!(*reason, expected_reason);
            if index < 2 {
                assert!(!format!("{event:?}").contains(secret));
            }
        }
    }

    /// 验证轮询期间跨代次的变化只产生 GenerationChanged 丢弃并重新对齐
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn cross_generation_poll_discards_and_realigns() {
        let gate = ClipboardPauseGate::new();
        let observer = ScriptedObservationPort::new([
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("during-change", None, 1),
                )),
                revision: Some(10),
            },
            ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Observed(
                    ClipboardObservation::new("after-change", None, 2),
                )),
                revision: Some(11),
            },
        ])
        .with_gate_toggle(gate.clone(), true);
        let mut core =
            ClipboardWorkerCore::new(observer, ScriptedClipboardPort::new([]), gate.clone());

        let changed = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            generation,
            result: Ok(ClipboardPollResult::Discarded { reason }),
            ..
        } = &changed
        else {
            panic!("轮询期间跨代次的变化应被丢弃");
        };
        assert_eq!(*generation, 2);
        assert_eq!(*reason, ClipboardDiscardReason::GenerationChanged);
        assert!(!format!("{changed:?}").contains("during-change"));

        let stable = core.poll_once();
        assert!(matches!(
            stable,
            ClipboardWorkerEvent::PollCompleted {
                result: Ok(ClipboardPollResult::Observed { .. }),
                ..
            }
        ));
    }

    /// 验证轮询期间进入暂停时按 Paused 原因丢弃正文
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn poll_entering_pause_discards_as_paused() {
        let gate = ClipboardPauseGate::new();
        let secret = "password=paused-mid-poll";
        let observer = ScriptedObservationPort::new([ScriptedPoll {
            result: Ok(ClipboardObservationPoll::Observed(
                ClipboardObservation::new(secret, None, 1),
            )),
            revision: Some(20),
        }])
        .with_gate_toggle(gate.clone(), false);
        let mut core =
            ClipboardWorkerCore::new(observer, ScriptedClipboardPort::new([]), gate.clone());

        let event = core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Discarded { reason }),
            ..
        } = &event
        else {
            panic!("轮询期间进入暂停应丢弃观察");
        };
        assert_eq!(*reason, ClipboardDiscardReason::Paused);
        assert!(gate.snapshot().is_paused());
        assert!(!format!("{event:?}").contains(secret));
    }

    /// 验证轮询错误保留平台错误与稳定代次下的已观察变化标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn poll_errors_preserve_context_only_in_stable_generation() {
        let stable_error = PortError::new("platform_poll_failed", "读取失败");
        let stable_observer = ScriptedObservationPort::new([ScriptedPoll {
            result: Err(ClipboardObservationPollError {
                error: stable_error.clone(),
                change_observed: true,
            }),
            revision: Some(77),
        }]);
        let mut stable_core = ClipboardWorkerCore::new(
            stable_observer,
            ScriptedClipboardPort::new([]),
            ClipboardPauseGate::new(),
        );
        let stable_event = stable_core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            platform_revision,
            result: Err(error),
            ..
        } = stable_event
        else {
            panic!("稳定代次下的平台错误应原样携带");
        };
        assert_eq!(platform_revision, Some(77));
        assert_eq!(error.error, stable_error);
        assert!(error.change_observed);

        let unstable_error = PortError::new("platform_poll_failed", "跨代次读取失败");
        let gate = ClipboardPauseGate::new();
        let unstable_observer = ScriptedObservationPort::new([ScriptedPoll {
            result: Err(ClipboardObservationPollError {
                error: unstable_error.clone(),
                change_observed: true,
            }),
            revision: Some(78),
        }])
        .with_gate_toggle(gate.clone(), true);
        let mut unstable_core =
            ClipboardWorkerCore::new(unstable_observer, ScriptedClipboardPort::new([]), gate);
        let unstable_event = unstable_core.poll_once();
        let ClipboardWorkerEvent::PollCompleted {
            platform_revision,
            result: Err(error),
            ..
        } = unstable_event
        else {
            panic!("不稳定代次下的平台错误仍应保留");
        };
        assert_eq!(platform_revision, Some(78));
        assert_eq!(error.error, unstable_error);
        assert!(!error.change_observed);
    }

    /// 验证空表示写回按现有语义回退为条目纯文本抑制令牌
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn write_with_empty_representations_falls_back_to_plain_text() {
        let mut core = ClipboardWorkerCore::new(
            ScriptedObservationPort::new([]),
            ScriptedClipboardPort::new([Ok(Some(3))]),
            ClipboardPauseGate::new(),
        );
        assert_eq!(
            core.begin_write_fence(1),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 1 }
        );
        let event = core.write_within_fence(
            1,
            record(9, "fallback"),
            ClipboardRepresentations::default(),
            PasteMode::PlainText,
        );
        let ClipboardWorkerEvent::WriteCompleted { token, .. } = event else {
            panic!("空表示写回应成功完成");
        };
        assert_eq!(token.op_id, 1);
        assert_eq!(token.write_revision, Some(3));
        assert_eq!(
            token.representations,
            ClipboardRepresentations::from_plain_text("fallback")
        );
    }

    /// 验证核心拒绝重复栅栏和栅栏内轮询且不消耗操作序号
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn core_rejects_duplicate_fence_and_poll_during_fence() {
        let mut core = ClipboardWorkerCore::new(
            ScriptedObservationPort::new([ScriptedPoll {
                result: Ok(ClipboardObservationPoll::Idle),
                revision: None,
            }]),
            ScriptedClipboardPort::new([]),
            ClipboardPauseGate::new(),
        );
        assert_eq!(
            core.begin_write_fence(1),
            ClipboardWorkerEvent::WriteFenceReady { request_id: 1 }
        );
        assert_eq!(
            core.begin_write_fence(2),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(2),
                code: CLIPBOARD_WORKER_ERROR_FENCE_ALREADY_ACTIVE,
            }
        );
        assert_eq!(
            core.poll_once(),
            ClipboardWorkerEvent::ProtocolRejected {
                request_id: Some(1),
                code: CLIPBOARD_WORKER_ERROR_POLL_DURING_FENCE,
            }
        );
        assert_eq!(core.next_op_id(), 1);
        assert_eq!(core.active_fence_request_id(), Some(1));
        assert_eq!(
            core.cancel_write_fence(1),
            ClipboardWorkerEvent::WriteFenceCancelled { request_id: 1 }
        );
    }
}
