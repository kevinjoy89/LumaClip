use crate::{AutoPastePort, PortError};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 自动粘贴完成结果通道的固定容量
///
/// 有界通道避免无人消费时无限堆积已完成结果，同时保留调用方按事件循环节奏读取的空间
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_RESULT_CAPACITY: usize = 4;

/// 命令通道已经关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_COMMAND_CHANNEL_CLOSED: &str = "effect_worker_command_channel_closed";

/// 完成结果通道已经关闭时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_RESULT_CHANNEL_CLOSED: &str = "effect_worker_result_channel_closed";

/// 工作线程已经请求关闭后继续提交时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_CLOSED: &str = "effect_worker_closed";

/// 工作线程无法启动时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_THREAD_SPAWN: &str = "effect_worker_thread_spawn";

/// 工作线程异常退出时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_THREAD_PANIC: &str = "effect_worker_thread_panic";

/// 核心收到与在途请求不匹配的完成标识时返回的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const EFFECT_WORKER_ERROR_PROTOCOL_MISMATCH: &str = "effect_worker_protocol_mismatch";

/// 自动粘贴效果线程名称
///
/// @author LumaClip Contributors
/// @since 2026-12-28
const EFFECT_WORKER_THREAD_NAME: &str = "lumaclip-paste-effect";

/// 自动粘贴选择的单调代次
///
/// 每次新选择或取消都会推进代次，迟到结果通过比较代次丢弃
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub type PasteEffectGeneration = u64;

/// 一次自动粘贴效果请求
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteEffectRequest {
    /// 调用方分配的请求标识
    pub request_id: u64,
    /// 本次选择所属的单调代次
    pub selection_generation: PasteEffectGeneration,
    /// 调用方是否请求执行自动粘贴
    pub auto_paste_requested: bool,
}

impl PasteEffectRequest {
    /// 创建一次自动粘贴效果请求
    ///
    /// @param request_id 调用方分配的请求标识
    /// @param selection_generation 本次选择所属的单调代次
    /// @param auto_paste_requested 是否请求执行自动粘贴
    /// @return 新的效果请求
    pub fn new(
        request_id: u64,
        selection_generation: PasteEffectGeneration,
        auto_paste_requested: bool,
    ) -> Self {
        Self {
            request_id,
            selection_generation,
            auto_paste_requested,
        }
    }
}

/// 自动粘贴效果线程发出的终态结果
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteEffectResult {
    /// 自动粘贴端口返回成功且代次仍然有效
    Succeeded {
        /// 对应的请求标识
        request_id: u64,
        /// 对应的选择代次
        selection_generation: PasteEffectGeneration,
    },
    /// 自动粘贴端口返回失败且代次仍然有效
    Failed {
        /// 对应的请求标识
        request_id: u64,
        /// 对应的选择代次
        selection_generation: PasteEffectGeneration,
        /// 脱敏后的平台错误
        error: PortError,
    },
    /// 请求在开始前被取消、执行期间代次过期或关闭时被取消
    Cancelled {
        /// 对应的请求标识
        request_id: u64,
        /// 对应的选择代次
        selection_generation: PasteEffectGeneration,
    },
    /// 请求明确关闭了自动粘贴，未触达平台端口
    Skipped {
        /// 对应的请求标识
        request_id: u64,
        /// 对应的选择代次
        selection_generation: PasteEffectGeneration,
    },
}

impl PasteEffectResult {
    /// 返回结果对应的请求标识
    ///
    /// @return 请求标识
    pub fn request_id(&self) -> u64 {
        match self {
            Self::Succeeded { request_id, .. }
            | Self::Failed { request_id, .. }
            | Self::Cancelled { request_id, .. }
            | Self::Skipped { request_id, .. } => *request_id,
        }
    }

    /// 返回结果对应的选择代次
    ///
    /// @return 选择代次
    pub fn selection_generation(&self) -> PasteEffectGeneration {
        match self {
            Self::Succeeded {
                selection_generation,
                ..
            }
            | Self::Failed {
                selection_generation,
                ..
            }
            | Self::Cancelled {
                selection_generation,
                ..
            }
            | Self::Skipped {
                selection_generation,
                ..
            } => *selection_generation,
        }
    }

    /// 判断结果是否来自自动粘贴端口的实际成功
    ///
    /// @return 成功时返回 `true`
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded { .. })
    }

    /// 判断结果是否来自自动粘贴端口的实际失败
    ///
    /// @return 失败时返回 `true`
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    /// 判断结果是否已被取消
    ///
    /// @return 被取消时返回 `true`
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }
}

/// 可确定性驱动的效果核心输入
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteEffectInput {
    /// 提交一次新的自动粘贴请求
    Request(PasteEffectRequest),
    /// 推进取消代次并取消仍在排队的旧请求
    CancelGeneration(PasteEffectGeneration),
    /// 报告当前在途粘贴调用已经返回
    Completed {
        /// 在途请求标识
        request_id: u64,
        /// 平台端口返回的结果
        result: Result<(), PortError>,
    },
    /// 请求关闭效果核心
    Shutdown,
}

/// 单次核心步骤的输出
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PasteEffectStep {
    /// 本次步骤直接产生的终态结果
    pub results: Vec<PasteEffectResult>,
    /// 是否已经接受关闭请求
    pub shutdown: bool,
}

/// 核心准备执行或直接输出的动作
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteEffectReady {
    /// 可以开始执行一次平台自动粘贴
    Start(PasteEffectRequest),
    /// 排队请求在开始前已经过期，只需发送终态结果
    Emit(PasteEffectResult),
    /// 当前没有可执行动作
    Idle,
}

/// 可确定性驱动的自动粘贴效果核心
///
/// 核心只维护代次、在途请求和最新排队请求，不直接访问任何平台端口
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct PasteEffectCore {
    /// 线程句柄与核心共享的当前代次
    generation: Arc<AtomicU64>,
    /// 当前已经交给平台端口的在途请求
    in_flight: Option<PasteEffectRequest>,
    /// 等待在途请求结束后的最新请求
    queued: Option<PasteEffectRequest>,
    /// 是否已经接受关闭请求
    shutdown: bool,
}

impl Default for PasteEffectCore {
    /// 创建初始代次为零且没有请求的效果核心
    ///
    /// @return 新的效果核心
    fn default() -> Self {
        Self::new()
    }
}

impl PasteEffectCore {
    /// 创建初始代次为零且没有请求的效果核心
    ///
    /// @return 新的效果核心
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            in_flight: None,
            queued: None,
            shutdown: false,
        }
    }

    /// 返回核心当前选择代次
    ///
    /// @return 当前单调代次
    pub fn current_generation(&self) -> PasteEffectGeneration {
        self.generation.load(Ordering::Acquire)
    }

    /// 返回共享代次句柄供线程级句柄原子推进
    ///
    /// @return 共享代次句柄
    pub(crate) fn generation_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    /// 判断关闭请求是否已经完成
    ///
    /// 已接受关闭且没有在途粘贴时返回 `true`；在途粘贴仍需等待其自然返回
    ///
    /// @return 可以结束工作线程时返回 `true`
    pub fn is_shutdown_complete(&self) -> bool {
        self.shutdown && self.in_flight.is_none()
    }

    /// 推进取消代次并输出已经排队请求的取消结果
    ///
    /// @param generation 调用方希望推进到的最小代次
    /// @return 因代次过期而被取消的请求结果
    pub fn cancel_generation(
        &mut self,
        generation: PasteEffectGeneration,
    ) -> Vec<PasteEffectResult> {
        let current = advance_generation(&self.generation, generation);
        self.drain_stale_queued(current)
    }

    /// 按共享代次同步取消结果而不再次推进代次
    ///
    /// 线程级句柄会先原子推进代次，再通过该入口让核心排空过期的排队请求
    ///
    /// @return 因代次过期而被取消的请求结果
    pub fn synchronize_cancellation(&mut self) -> Vec<PasteEffectResult> {
        let current = self.current_generation();
        self.drain_stale_queued(current)
    }

    /// 应用一次核心输入并返回需要直接发送的结果
    ///
    /// @param input 请求、取消、完成或关闭输入
    /// @return 本步骤产生的终态结果与关闭标记
    pub fn step(&mut self, input: PasteEffectInput) -> PasteEffectStep {
        let mut results = Vec::new();
        let mut shutdown = false;
        match input {
            PasteEffectInput::Request(request) => {
                if self.shutdown {
                    results.push(cancelled_result(&request));
                    return PasteEffectStep { results, shutdown };
                }
                let current =
                    raise_generation_at_least(&self.generation, request.selection_generation);
                if request.selection_generation < current {
                    results.push(cancelled_result(&request));
                } else if !request.auto_paste_requested {
                    results.push(skipped_result(&request));
                } else if let Some(previous) = self.queued.replace(request) {
                    results.push(cancelled_result(&previous));
                }
            }
            PasteEffectInput::CancelGeneration(generation) => {
                results.extend(self.cancel_generation(generation));
            }
            PasteEffectInput::Completed { request_id, result } => {
                let Some(in_flight) = self.in_flight.take() else {
                    results.push(PasteEffectResult::Failed {
                        request_id,
                        selection_generation: self.current_generation(),
                        error: PortError::new(
                            EFFECT_WORKER_ERROR_PROTOCOL_MISMATCH,
                            "自动粘贴完成结果没有对应的在途请求",
                        ),
                    });
                    return PasteEffectStep {
                        results,
                        shutdown: self.shutdown,
                    };
                };
                if in_flight.request_id != request_id {
                    self.in_flight = Some(in_flight);
                    results.push(PasteEffectResult::Failed {
                        request_id,
                        selection_generation: self.current_generation(),
                        error: PortError::new(
                            EFFECT_WORKER_ERROR_PROTOCOL_MISMATCH,
                            "自动粘贴完成结果与在途请求标识不匹配",
                        ),
                    });
                } else if self.shutdown
                    || in_flight.selection_generation < self.current_generation()
                {
                    results.push(cancelled_result(&in_flight));
                } else {
                    results.push(match result {
                        Ok(()) => PasteEffectResult::Succeeded {
                            request_id: in_flight.request_id,
                            selection_generation: in_flight.selection_generation,
                        },
                        Err(error) => PasteEffectResult::Failed {
                            request_id: in_flight.request_id,
                            selection_generation: in_flight.selection_generation,
                            error,
                        },
                    });
                }
            }
            PasteEffectInput::Shutdown => {
                self.shutdown = true;
                let current = advance_generation(&self.generation, self.current_generation());
                results.extend(self.drain_stale_queued(current));
                if let Some(queued) = self.queued.take() {
                    results.push(cancelled_result(&queued));
                }
                shutdown = true;
            }
        }
        PasteEffectStep { results, shutdown }
    }

    /// 取出下一条可以执行的动作
    ///
    /// 只有没有在途请求且未关闭时才可能返回 `Start`；开始前已过期的排队请求直接转为取消结果
    ///
    /// @return 可以开始执行的请求、需要发送的取消结果或空闲
    pub fn take_ready(&mut self) -> PasteEffectReady {
        if self.shutdown || self.in_flight.is_some() {
            return PasteEffectReady::Idle;
        }
        let Some(request) = self.queued.take() else {
            return PasteEffectReady::Idle;
        };
        if request.selection_generation < self.current_generation() {
            return PasteEffectReady::Emit(cancelled_result(&request));
        }
        self.in_flight = Some(request.clone());
        PasteEffectReady::Start(request)
    }

    /// 排空代次已经过期的排队请求
    ///
    /// @param current 当前选择代次
    /// @return 被取消的排队请求结果
    fn drain_stale_queued(&mut self, current: PasteEffectGeneration) -> Vec<PasteEffectResult> {
        let mut results = Vec::new();
        if self
            .queued
            .as_ref()
            .is_some_and(|queued| queued.selection_generation < current)
        {
            if let Some(queued) = self.queued.take() {
                results.push(cancelled_result(&queued));
            }
        }
        results
    }
}

/// 自动粘贴效果线程的句柄与线程管理错误
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteEffectWorkerError {
    /// 稳定错误代码
    pub code: &'static str,
    /// 面向调用方的错误说明
    pub message: String,
}

impl PasteEffectWorkerError {
    /// 创建新的效果线程错误
    ///
    /// @param code 稳定错误代码
    /// @param message 面向调用方的错误说明
    /// @return 新的错误
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for PasteEffectWorkerError {
    /// 格式化错误代码与说明
    ///
    /// @param formatter 目标格式化器
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PasteEffectWorkerError {}

/// 线程级效果 worker 接收的控制命令
///
/// @author LumaClip Contributors
/// @since 2026-12-28
enum PasteEffectWorkerCommand {
    /// 提交一次新的效果请求
    Request(PasteEffectRequest),
    /// 按已经原子推进的代次排空过期排队请求
    SynchronizeCancellation,
    /// 请求关闭工作线程
    Shutdown,
}

/// 在独立线程中执行自动粘贴的句柄
///
/// 调用线程只负责非阻塞投递请求和读取有界结果，不直接调用平台自动粘贴端口
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct PasteEffectWorker {
    /// 向工作线程投递控制命令的无界发送端
    commands: mpsc::Sender<PasteEffectWorkerCommand>,
    /// 接收工作线程完成结果的有界接收端
    results: Mutex<Receiver<PasteEffectResult>>,
    /// 与核心共享的当前选择代次
    generation: Arc<AtomicU64>,
    /// 是否已经请求关闭，用于避免关闭期间阻塞在满结果通道上
    shutdown_requested: Arc<AtomicBool>,
    /// 后台工作线程的加入句柄
    thread: Option<JoinHandle<()>>,
}

impl PasteEffectWorker {
    /// 启动独立自动粘贴效果线程
    ///
    /// @param paste 由工作线程独占的自动粘贴端口
    /// @return 启动成功时返回 worker 句柄，否则返回稳定错误
    /// @throws PasteEffectWorkerError 工作线程无法启动时返回
    pub fn spawn<P>(paste: P) -> Result<Self, PasteEffectWorkerError>
    where
        P: AutoPastePort + 'static,
    {
        let core = PasteEffectCore::new();
        let generation = core.generation_handle();
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let (command_sender, command_receiver) = mpsc::channel();
        let (result_sender, result_receiver) = mpsc::sync_channel(EFFECT_WORKER_RESULT_CAPACITY);
        let worker_shutdown = Arc::clone(&shutdown_requested);
        let thread = thread::Builder::new()
            .name(EFFECT_WORKER_THREAD_NAME.to_owned())
            .spawn(move || {
                run_paste_effect_worker(
                    core,
                    Box::new(paste),
                    command_receiver,
                    result_sender,
                    worker_shutdown,
                )
            })
            .map_err(|error| {
                PasteEffectWorkerError::new(
                    EFFECT_WORKER_ERROR_THREAD_SPAWN,
                    format!("无法启动自动粘贴效果线程: {error}"),
                )
            })?;
        Ok(Self {
            commands: command_sender,
            results: Mutex::new(result_receiver),
            generation,
            shutdown_requested,
            thread: Some(thread),
        })
    }

    /// 返回当前选择代次
    ///
    /// @return 当前单调代次
    pub fn generation(&self) -> PasteEffectGeneration {
        self.generation.load(Ordering::Acquire)
    }

    /// 向工作线程提交一次自动粘贴请求
    ///
    /// 该入口只把请求写入通道，不等待平台自动粘贴完成
    ///
    /// @param request 待执行的效果请求
    /// @return 请求成功入队时返回 `Ok(())`
    /// @throws PasteEffectWorkerError 已请求关闭或命令通道关闭时返回
    pub fn submit(&self, request: PasteEffectRequest) -> Result<(), PasteEffectWorkerError> {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(PasteEffectWorkerError::new(
                EFFECT_WORKER_ERROR_CLOSED,
                "自动粘贴效果线程已经请求关闭",
            ));
        }
        self.commands
            .send(PasteEffectWorkerCommand::Request(request))
            .map_err(|_| {
                PasteEffectWorkerError::new(
                    EFFECT_WORKER_ERROR_COMMAND_CHANNEL_CLOSED,
                    "自动粘贴效果线程命令通道已关闭",
                )
            })
    }

    /// 原子推进取消代次并通知工作线程排空过期排队请求
    ///
    /// 已经开始的平台调用不会被强行中断，但其返回结果会因代次过期而被标记为取消
    ///
    /// @param generation 希望推进到的最小代次；总是至少推进一代
    /// @return 推进后的当前代次
    pub fn cancel_generation(&self, generation: PasteEffectGeneration) -> PasteEffectGeneration {
        let current = advance_generation(&self.generation, generation);
        let _ = self
            .commands
            .send(PasteEffectWorkerCommand::SynchronizeCancellation);
        current
    }

    /// 请求工作线程完成当前调用后退出
    ///
    /// 关闭会先推进取消代次，使在途粘贴的结果按取消处理；完成结果通道已满时不会阻塞退出
    ///
    /// @return 关闭命令成功入队时返回 `Ok(())`
    /// @throws PasteEffectWorkerError 命令通道已经关闭时返回
    pub fn request_shutdown(&self) -> Result<(), PasteEffectWorkerError> {
        if self.shutdown_requested.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let current = self.generation.load(Ordering::Acquire);
        let _ = advance_generation(&self.generation, current);
        self.commands
            .send(PasteEffectWorkerCommand::Shutdown)
            .map_err(|_| {
                PasteEffectWorkerError::new(
                    EFFECT_WORKER_ERROR_COMMAND_CHANNEL_CLOSED,
                    "自动粘贴效果线程命令通道已关闭",
                )
            })
    }

    /// 非阻塞地尝试接收下一条完成结果
    ///
    /// @return 暂无结果时返回 `Ok(None)`，有结果时返回 `Ok(Some(result))`
    /// @throws PasteEffectWorkerError 结果通道已经关闭时返回
    pub fn try_recv_result(&self) -> Result<Option<PasteEffectResult>, PasteEffectWorkerError> {
        let results = self
            .results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match results.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(PasteEffectWorkerError::new(
                EFFECT_WORKER_ERROR_RESULT_CHANNEL_CLOSED,
                "自动粘贴效果线程结果通道已关闭",
            )),
        }
    }

    /// 在给定时间内等待下一条完成结果
    ///
    /// @param timeout 最长等待时间
    /// @return 超时返回 `Ok(None)`，有结果时返回 `Ok(Some(result))`
    /// @throws PasteEffectWorkerError 结果通道已经关闭时返回
    pub fn recv_result_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<PasteEffectResult>, PasteEffectWorkerError> {
        let results = self
            .results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match results.recv_timeout(timeout) {
            Ok(result) => Ok(Some(result)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(PasteEffectWorkerError::new(
                EFFECT_WORKER_ERROR_RESULT_CHANNEL_CLOSED,
                "自动粘贴效果线程结果通道已关闭",
            )),
        }
    }

    /// 请求关闭并等待工作线程退出
    ///
    /// 调用方应先发送关闭命令；本方法会先释放命令与结果通道，避免工作线程因结果队列已满
    /// 而无法退出；仍在执行的平台粘贴返回后线程退出
    ///
    /// @return 工作线程正常退出时返回 `Ok(())`
    /// @throws PasteEffectWorkerError 工作线程发生 panic 时返回
    pub fn join(mut self) -> Result<(), PasteEffectWorkerError> {
        let _ = self.request_shutdown();
        let thread = self.thread.take();
        drop(self.results);
        drop(self.commands);
        let Some(thread) = thread else {
            return Ok(());
        };
        thread.join().map_err(|_| {
            PasteEffectWorkerError::new(
                EFFECT_WORKER_ERROR_THREAD_PANIC,
                "自动粘贴效果线程异常退出",
            )
        })
    }
}

/// 在后台线程中串行驱动自动粘贴效果核心
///
/// @param core 可确定性驱动的效果核心
/// @param paste 由本线程独占的自动粘贴端口
/// @param commands 控制命令接收端
/// @param results 有界结果发送端
/// @param shutdown_requested 是否已经请求关闭
fn run_paste_effect_worker(
    mut core: PasteEffectCore,
    mut paste: Box<dyn AutoPastePort>,
    commands: Receiver<PasteEffectWorkerCommand>,
    results: SyncSender<PasteEffectResult>,
    shutdown_requested: Arc<AtomicBool>,
) {
    loop {
        let mut exit = false;
        loop {
            match commands.try_recv() {
                Ok(command) => {
                    let step = apply_worker_command(&mut core, command);
                    for result in step.results {
                        send_result(&results, &shutdown_requested, result);
                    }
                    if step.shutdown {
                        exit = true;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    exit = true;
                    break;
                }
            }
        }
        if exit {
            return;
        }

        match core.take_ready() {
            PasteEffectReady::Start(request) => {
                let result = paste.paste();
                let step = core.step(PasteEffectInput::Completed {
                    request_id: request.request_id,
                    result,
                });
                for result in step.results {
                    send_result(&results, &shutdown_requested, result);
                }
                continue;
            }
            PasteEffectReady::Emit(result) => {
                send_result(&results, &shutdown_requested, result);
                continue;
            }
            PasteEffectReady::Idle => {}
        }

        match commands.recv() {
            Ok(command) => {
                let step = apply_worker_command(&mut core, command);
                for result in step.results {
                    send_result(&results, &shutdown_requested, result);
                }
                if step.shutdown {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// 把线程命令转换为核心输入
///
/// @param core 自动粘贴效果核心
/// @param command 线程控制命令
/// @return 命令产生的核心步骤
fn apply_worker_command(
    core: &mut PasteEffectCore,
    command: PasteEffectWorkerCommand,
) -> PasteEffectStep {
    match command {
        PasteEffectWorkerCommand::Request(request) => core.step(PasteEffectInput::Request(request)),
        PasteEffectWorkerCommand::SynchronizeCancellation => {
            let results = core.synchronize_cancellation();
            PasteEffectStep {
                results,
                shutdown: false,
            }
        }
        PasteEffectWorkerCommand::Shutdown => core.step(PasteEffectInput::Shutdown),
    }
}

/// 发送一条效果终态结果
///
/// 正常运行时使用阻塞发送维持有界背压；关闭期间改用非阻塞发送，避免结果通道已满时卡住退出
///
/// @param results 结果发送端
/// @param shutdown_requested 是否已经请求关闭
/// @param result 待发送结果
fn send_result(
    results: &SyncSender<PasteEffectResult>,
    shutdown_requested: &AtomicBool,
    result: PasteEffectResult,
) {
    if shutdown_requested.load(Ordering::Acquire) {
        let _ = results.try_send(result);
    } else {
        let _ = results.send(result);
    }
}

/// 把代次至少推进到指定值
///
/// @param generation 共享代次原子值
/// @param requested 调用方希望达到的最小代次
/// @return 推进后的当前代次
fn raise_generation_at_least(
    generation: &AtomicU64,
    requested: PasteEffectGeneration,
) -> PasteEffectGeneration {
    let mut current = generation.load(Ordering::Acquire);
    loop {
        if current >= requested {
            return current;
        }
        match generation.compare_exchange_weak(
            current,
            requested,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return requested,
            Err(observed) => current = observed,
        }
    }
}

/// 原子推进取消代次，保证每次调用至少前进一代
///
/// @param generation 共享代次原子值
/// @param requested 调用方希望达到的最小代次
/// @return 推进后的当前代次
fn advance_generation(
    generation: &AtomicU64,
    requested: PasteEffectGeneration,
) -> PasteEffectGeneration {
    let mut current = generation.load(Ordering::Acquire);
    loop {
        let next = requested.max(current.saturating_add(1));
        match generation.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return next,
            Err(observed) => current = observed,
        }
    }
}

/// 构造被取消的请求结果
///
/// @param request 被取消的请求
/// @return 取消结果
fn cancelled_result(request: &PasteEffectRequest) -> PasteEffectResult {
    PasteEffectResult::Cancelled {
        request_id: request.request_id,
        selection_generation: request.selection_generation,
    }
}

/// 构造跳过自动粘贴的请求结果
///
/// @param request 跳过自动粘贴的请求
/// @return 跳过结果
fn skipped_result(request: &PasteEffectRequest) -> PasteEffectResult {
    PasteEffectResult::Skipped {
        request_id: request.request_id,
        selection_generation: request.selection_generation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// 测试用可控自动粘贴端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct ControlledPaste {
        /// 已进入平台端口的调用次数
        calls: Arc<AtomicUsize>,
        /// 每次进入平台端口时发送的调用序号
        started: mpsc::Sender<usize>,
        /// 需要阻塞等待释放的调用序号，零表示不阻塞
        block_on_call: usize,
        /// 阻塞调用的释放接收端
        release: Option<Receiver<()>>,
        /// 按顺序返回的结果脚本
        results: Arc<Mutex<VecDeque<Result<(), PortError>>>>,
    }

    impl AutoPastePort for ControlledPaste {
        /// 记录调用并按脚本阻塞或返回结果
        ///
        /// @return 脚本中的下一个结果，脚本耗尽时返回成功
        /// @throws PortError 脚本中的下一次结果返回错误时
        fn paste(&mut self) -> Result<(), PortError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.started.send(call);
            if call == self.block_on_call {
                if let Some(release) = self.release.as_ref() {
                    let _ = release.recv();
                }
            }
            self.results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or(Ok(()))
        }
    }

    /// 测试用可控自动粘贴端口句柄
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct ControlledPasteHandle {
        /// 已进入平台端口的调用次数
        calls: Arc<AtomicUsize>,
        /// 接收调用开始的通道
        started: Receiver<usize>,
        /// 释放阻塞调用的发送端
        release: mpsc::Sender<()>,
    }

    /// 创建测试用效果线程与可控自动粘贴端口
    ///
    /// @param block_on_call 需要阻塞等待释放的调用序号，零表示全部立即返回
    /// @param scripted_results 按顺序返回的结果脚本
    /// @return 效果线程句柄与端口控制句柄
    fn spawn_controlled_worker(
        block_on_call: usize,
        scripted_results: Vec<Result<(), PortError>>,
    ) -> (PasteEffectWorker, ControlledPasteHandle) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_sender, started) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel();
        let results = Arc::new(Mutex::new(VecDeque::from(scripted_results)));
        let paste = ControlledPaste {
            calls: Arc::clone(&calls),
            started: started_sender,
            block_on_call,
            release: (block_on_call > 0).then_some(release_receiver),
            results,
        };
        let worker = PasteEffectWorker::spawn(paste).expect("效果线程应能启动");
        (
            worker,
            ControlledPasteHandle {
                calls,
                started,
                release,
            },
        )
    }

    /// 等待下一次平台调用开始
    ///
    /// @param handle 可控端口控制句柄
    /// @return 开始的调用序号
    fn wait_for_call(handle: &ControlledPasteHandle) -> usize {
        handle
            .started
            .recv_timeout(Duration::from_secs(5))
            .expect("应能在测试超时前观察到平台调用开始")
    }

    /// 等待下一条效果结果
    ///
    /// @param worker 效果线程句柄
    /// @return 收到的终态结果
    fn recv_result(worker: &PasteEffectWorker) -> PasteEffectResult {
        worker
            .recv_result_timeout(Duration::from_secs(5))
            .expect("结果通道应保持打开")
            .expect("应能在测试超时前收到效果结果")
    }

    /// 验证核心按请求与代次报告成功和失败
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn core_reports_success_and_failure_with_request_and_generation() {
        let mut core = PasteEffectCore::new();
        let first = PasteEffectRequest::new(10, 1, true);
        assert!(core
            .step(PasteEffectInput::Request(first.clone()))
            .results
            .is_empty());
        assert_eq!(core.take_ready(), PasteEffectReady::Start(first));
        let step = core.step(PasteEffectInput::Completed {
            request_id: 10,
            result: Ok(()),
        });
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Succeeded {
                request_id: 10,
                selection_generation: 1,
            }]
        );
        assert_eq!(core.take_ready(), PasteEffectReady::Idle);

        let second = PasteEffectRequest::new(11, 2, true);
        core.step(PasteEffectInput::Request(second.clone()));
        assert_eq!(core.take_ready(), PasteEffectReady::Start(second));
        let error = PortError::new("auto_paste_failed", "自动粘贴失败");
        let step = core.step(PasteEffectInput::Completed {
            request_id: 11,
            result: Err(error.clone()),
        });
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Failed {
                request_id: 11,
                selection_generation: 2,
                error,
            }]
        );
    }

    /// 验证推进代次会取消排队请求并把迟到的在途结果标记为取消
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn core_cancel_generation_cancels_queued_and_late_inflight_completion() {
        let mut core = PasteEffectCore::new();
        let first = PasteEffectRequest::new(1, 1, true);
        core.step(PasteEffectInput::Request(first.clone()));
        assert_eq!(core.take_ready(), PasteEffectReady::Start(first));
        core.step(PasteEffectInput::Request(PasteEffectRequest::new(
            2, 2, true,
        )));

        let step = core.step(PasteEffectInput::CancelGeneration(3));
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 2,
                selection_generation: 2,
            }]
        );
        assert_eq!(core.current_generation(), 3);

        let step = core.step(PasteEffectInput::Completed {
            request_id: 1,
            result: Ok(()),
        });
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 1,
                selection_generation: 1,
            }]
        );
        assert_eq!(core.take_ready(), PasteEffectReady::Idle);
    }

    /// 验证新请求替换旧排队请求且旧代次不能覆盖新排队请求
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn core_newer_request_replaces_queued_and_older_request_is_cancelled() {
        let mut core = PasteEffectCore::new();
        let first = PasteEffectRequest::new(1, 1, true);
        core.step(PasteEffectInput::Request(first.clone()));
        assert_eq!(core.take_ready(), PasteEffectReady::Start(first));
        core.step(PasteEffectInput::Request(PasteEffectRequest::new(
            2, 2, true,
        )));

        let step = core.step(PasteEffectInput::Request(PasteEffectRequest::new(
            3, 3, true,
        )));
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 2,
                selection_generation: 2,
            }]
        );

        let step = core.step(PasteEffectInput::Request(PasteEffectRequest::new(
            4, 2, true,
        )));
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 4,
                selection_generation: 2,
            }]
        );

        let step = core.step(PasteEffectInput::Completed {
            request_id: 1,
            result: Ok(()),
        });
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 1,
                selection_generation: 1,
            }]
        );
        let third = PasteEffectRequest::new(3, 3, true);
        assert_eq!(core.take_ready(), PasteEffectReady::Start(third.clone()));
        let step = core.step(PasteEffectInput::Completed {
            request_id: 3,
            result: Ok(()),
        });
        assert_eq!(
            step.results,
            vec![PasteEffectResult::Succeeded {
                request_id: 3,
                selection_generation: 3,
            }]
        );
    }

    /// 验证关闭自动粘贴的请求被跳过且旧代次请求直接取消
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn core_skips_disabled_auto_paste_and_cancels_stale_requests() {
        let mut core = PasteEffectCore::new();
        let skipped = core
            .step(PasteEffectInput::Request(PasteEffectRequest::new(
                1, 1, false,
            )))
            .results;
        assert_eq!(
            skipped,
            vec![PasteEffectResult::Skipped {
                request_id: 1,
                selection_generation: 1,
            }]
        );
        assert_eq!(core.take_ready(), PasteEffectReady::Idle);

        core.step(PasteEffectInput::CancelGeneration(2));
        let stale = core
            .step(PasteEffectInput::Request(PasteEffectRequest::new(
                2, 1, true,
            )))
            .results;
        assert_eq!(
            stale,
            vec![PasteEffectResult::Cancelled {
                request_id: 2,
                selection_generation: 1,
            }]
        );
    }

    /// 验证关闭会取消排队与在途请求，并在在途调用返回后才完成
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn core_shutdown_cancels_queued_and_inflight_requests() {
        let mut core = PasteEffectCore::new();
        let first = PasteEffectRequest::new(1, 1, true);
        core.step(PasteEffectInput::Request(first.clone()));
        assert_eq!(core.take_ready(), PasteEffectReady::Start(first));
        core.step(PasteEffectInput::Request(PasteEffectRequest::new(
            2, 2, true,
        )));

        let shutdown = core.step(PasteEffectInput::Shutdown);
        assert!(shutdown.shutdown);
        assert_eq!(
            shutdown.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 2,
                selection_generation: 2,
            }]
        );
        assert!(!core.is_shutdown_complete());

        let completed = core.step(PasteEffectInput::Completed {
            request_id: 1,
            result: Ok(()),
        });
        assert_eq!(
            completed.results,
            vec![PasteEffectResult::Cancelled {
                request_id: 1,
                selection_generation: 1,
            }]
        );
        assert!(core.is_shutdown_complete());
        assert_eq!(core.take_ready(), PasteEffectReady::Idle);
    }

    /// 验证工作线程阻塞在平台粘贴时调用线程提交新请求仍可立即返回
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_submit_is_non_blocking_while_paste_is_in_flight() {
        let (worker, handle) = spawn_controlled_worker(1, Vec::new());
        worker
            .submit(PasteEffectRequest::new(1, 1, true))
            .expect("首个请求应成功入队");
        assert_eq!(wait_for_call(&handle), 1);

        let (ack_sender, ack_receiver) = mpsc::channel();
        thread::scope(|scope| {
            let worker_ref = &worker;
            scope.spawn(move || {
                let result = worker_ref.submit(PasteEffectRequest::new(2, 2, true));
                let _ = ack_sender.send(result.is_ok());
            });
            assert_eq!(
                ack_receiver.recv_timeout(Duration::from_secs(5)),
                Ok(true),
                "平台粘贴阻塞时提交新请求不得阻塞调用线程"
            );
            worker.request_shutdown().expect("应能请求关闭");
            handle.release.send(()).expect("应能释放平台粘贴");
        });

        let results = [recv_result(&worker), recv_result(&worker)];
        assert!(results.iter().all(PasteEffectResult::is_cancelled));
        worker.join().expect("工作线程应正常退出");
    }

    /// 验证在途粘贴返回时若代次已经过期，结果必须标记为取消
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_marks_late_inflight_completion_as_cancelled() {
        let (worker, handle) = spawn_controlled_worker(1, Vec::new());
        worker
            .submit(PasteEffectRequest::new(7, 1, true))
            .expect("请求应成功入队");
        assert_eq!(wait_for_call(&handle), 1);
        assert_eq!(worker.cancel_generation(2), 2);
        handle.release.send(()).expect("应能释放平台粘贴");

        let result = recv_result(&worker);
        assert_eq!(
            result,
            PasteEffectResult::Cancelled {
                request_id: 7,
                selection_generation: 1,
            }
        );
        assert!(!result.is_success());
        worker.join().expect("工作线程应正常退出");
    }

    /// 验证被取消的排队请求不会触达平台自动粘贴端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_cancels_queued_request_without_calling_port() {
        let (worker, handle) = spawn_controlled_worker(1, Vec::new());
        worker
            .submit(PasteEffectRequest::new(1, 1, true))
            .expect("首个请求应成功入队");
        assert_eq!(wait_for_call(&handle), 1);
        worker
            .submit(PasteEffectRequest::new(2, 2, true))
            .expect("排队请求应成功入队");
        assert_eq!(worker.cancel_generation(3), 3);
        handle.release.send(()).expect("应能释放平台粘贴");

        let first = recv_result(&worker);
        let second = recv_result(&worker);
        assert_eq!(
            first,
            PasteEffectResult::Cancelled {
                request_id: 1,
                selection_generation: 1,
            }
        );
        assert_eq!(
            second,
            PasteEffectResult::Cancelled {
                request_id: 2,
                selection_generation: 2,
            }
        );
        assert_eq!(handle.calls.load(Ordering::SeqCst), 1);
        worker.join().expect("工作线程应正常退出");
    }

    /// 验证线程级成功与失败结果保留请求标识、代次和脱敏错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_reports_success_and_failure_results() {
        let error = PortError::new("auto_paste_failed", "自动粘贴不可用");
        let (worker, _handle) = spawn_controlled_worker(0, vec![Err(error.clone()), Ok(())]);
        worker
            .submit(PasteEffectRequest::new(10, 1, true))
            .expect("失败请求应成功入队");
        assert_eq!(
            recv_result(&worker),
            PasteEffectResult::Failed {
                request_id: 10,
                selection_generation: 1,
                error,
            }
        );
        worker
            .submit(PasteEffectRequest::new(11, 2, true))
            .expect("成功请求应成功入队");
        assert_eq!(
            recv_result(&worker),
            PasteEffectResult::Succeeded {
                request_id: 11,
                selection_generation: 2,
            }
        );
        worker.join().expect("工作线程应正常退出");
    }

    /// 验证关闭请求在结果通道已满且仍有在途粘贴时不会阻塞线程回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_shutdown_with_full_result_channel_reaps_inflight() {
        let (worker, handle) = spawn_controlled_worker(1, Vec::new());
        for request_id in 1..=4 {
            worker
                .submit(PasteEffectRequest::new(request_id, request_id, false))
                .expect("跳过请求应成功入队");
        }
        worker
            .submit(PasteEffectRequest::new(5, 5, true))
            .expect("在途请求应成功入队");
        assert_eq!(wait_for_call(&handle), 1);

        worker.request_shutdown().expect("应能请求关闭");
        handle.release.send(()).expect("应能释放在途粘贴");
        worker.join().expect("结果通道已满时关闭也不应阻塞");
        assert_eq!(handle.calls.load(Ordering::SeqCst), 1);
    }

    /// 验证请求关闭后继续提交会被拒绝，而空闲线程可以直接回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn worker_rejects_submit_after_shutdown_and_joins_idle_thread() {
        let (worker, _handle) = spawn_controlled_worker(0, Vec::new());
        worker.request_shutdown().expect("应能请求关闭");
        let error = worker
            .submit(PasteEffectRequest::new(1, 1, true))
            .expect_err("关闭后不得继续提交请求");
        assert_eq!(error.code, EFFECT_WORKER_ERROR_CLOSED);
        worker.join().expect("空闲线程应正常退出");
    }
}
