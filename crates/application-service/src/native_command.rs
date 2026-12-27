//! 通过系统命令接入剪切板的轻量平台边界
//!
//! 该模块只负责调用目标平台已经提供的命令行工具，核心服务仍通过各平台 trait 接收快照

use crate::{ClipboardRepresentation, ClipboardRepresentations, PortError};
#[cfg(any(windows, test))]
use base64::Engine;
use clipboard_domain::SensitiveState;
#[cfg(any(windows, target_os = "linux", test))]
use clipboard_domain::SourceApp;
#[cfg(any(target_os = "linux", test))]
use std::collections::HashSet;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 平台命令默认允许执行的最长时间
///
/// @author LumaClip Contributors
/// @since 2026-12-26
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// 有界命令等待子进程状态时的轮询间隔
///
/// @author LumaClip Contributors
/// @since 2026-12-26
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 有界标准输出读取单次读取的缓冲区字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-26
const COMMAND_READ_CHUNK_BYTES: usize = 8 * 1024;

/// 进程树终止后等待清理工具与工作线程结束的最长时间
///
/// @author LumaClip Contributors
/// @since 2026-12-26
const COMMAND_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 有界命令等待的结束原因
///
/// @author LumaClip Contributors
/// @since 2026-12-26
enum BoundedWaitOutcome {
    /// 子进程在截止时间前自然退出
    Exited(ExitStatus),
    /// 调用方检测到需要提前终止的 I/O 结果
    Cancelled,
    /// 达到截止时间后已终止并回收子进程
    TimedOut,
}

/// 等待子进程退出并在截止时间或取消条件触发时终止并回收子进程
///
/// @param child 已启动的子进程
/// @param deadline 命令允许执行到的绝对截止时间
/// @param should_cancel 返回 `true` 时提前终止子进程的检查闭包
/// @return 子进程退出、取消或超时的等待结果
/// @throws io::Error 查询子进程状态失败时返回
fn wait_for_child_bounded<F>(
    child: &mut Child,
    deadline: Instant,
    mut should_cancel: F,
) -> io::Result<BoundedWaitOutcome>
where
    F: FnMut() -> bool,
{
    loop {
        if should_cancel() {
            terminate_and_reap(child);
            return Ok(BoundedWaitOutcome::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(BoundedWaitOutcome::Exited(status)),
            Ok(None) => {}
            Err(error) => {
                terminate_and_reap(child);
                return Err(error);
            }
        }
        if should_cancel() {
            terminate_and_reap(child);
            return Ok(BoundedWaitOutcome::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            terminate_and_reap(child);
            return Ok(BoundedWaitOutcome::TimedOut);
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(COMMAND_POLL_INTERVAL),
        );
    }
}

/// 将待启动命令放入独立进程组，便于终止其全部后代
///
/// @param command 待配置的命令
fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// 在有界时间内等待进程树清理工具退出
///
/// @param child 已启动的清理工具进程
fn wait_for_cleanup_tool(mut child: Child) {
    let deadline = Instant::now() + COMMAND_CLEANUP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(COMMAND_POLL_INTERVAL),
        );
    }
}

/// 终止指定直接子进程及其后代组成的进程树
///
/// @param process_id 直接子进程标识
fn terminate_process_tree(process_id: u32) {
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        let kill_program = "/bin/kill";
        #[cfg(all(unix, not(target_os = "macos")))]
        let kill_program = "kill";
        let process_group = format!("-{process_id}");
        let mut command = Command::new(kill_program);
        command
            .args(["-KILL", "--", process_group.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(child) = command.spawn() {
            wait_for_cleanup_tool(child);
        }
    }
    #[cfg(windows)]
    {
        let process_id = process_id.to_string();
        let mut command = Command::new("taskkill");
        command
            .args(["/PID", process_id.as_str(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(child) = command.spawn() {
            wait_for_cleanup_tool(child);
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = process_id;
}

/// 终止并回收直接子进程及其后代组成的进程树
///
/// @param child 要终止并回收的子进程
fn terminate_and_reap(child: &mut Child) {
    terminate_process_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// 在截止时间前等待工作线程结束
///
/// @param handle 可等待的工作线程句柄，超时后仍保留在 `Some` 中供清理后继续等待
/// @param deadline 允许等待到的绝对截止时间
/// @return 线程在截止时间前结束时返回其执行结果，否则返回 `None` 并保留句柄
fn join_thread_bounded<T>(
    handle: &mut Option<thread::JoinHandle<T>>,
    deadline: Instant,
) -> Option<thread::Result<T>> {
    loop {
        let current = handle.as_ref()?;
        if current.is_finished() {
            return handle.take().map(thread::JoinHandle::join);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(COMMAND_POLL_INTERVAL),
        );
    }
}

/// 终止进程树并在有界时间内等待工作线程结束
///
/// @param process_id 命令直接子进程的进程标识
/// @param handle 可等待的工作线程句柄
/// @return 线程在清理宽限期内结束时返回其结果，否则返回 `None` 并分离线程
fn terminate_process_tree_and_join_worker<T>(
    process_id: u32,
    handle: &mut Option<thread::JoinHandle<T>>,
) -> Option<thread::Result<T>> {
    terminate_process_tree(process_id);
    join_thread_bounded(handle, Instant::now() + COMMAND_CLEANUP_TIMEOUT)
}

/// 并发读取标准输出并在超过硬上限时立即发出取消信号
///
/// @param stdout 子进程标准输出
/// @param max_output_bytes 允许保留的最大标准输出字节数
/// @param stop 超过上限或读取失败时置位的取消信号
/// @return 读取到的原始字节，读取失败时返回对应 I/O 错误
/// @throws io::Error 读取标准输出失败时返回
fn read_stdout_bounded<R>(
    mut stdout: R,
    max_output_bytes: usize,
    stop: Arc<AtomicBool>,
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let max_read_bytes = max_output_bytes.saturating_add(1);
    let mut bytes = Vec::with_capacity(max_read_bytes.min(COMMAND_READ_CHUNK_BYTES));
    let mut buffer = [0u8; COMMAND_READ_CHUNK_BYTES];
    while bytes.len() < max_read_bytes {
        let remaining = max_read_bytes - bytes.len();
        let read_len = remaining.min(buffer.len());
        match stdout.read(&mut buffer[..read_len]) {
            Ok(0) => break,
            Ok(count) => {
                bytes.extend_from_slice(&buffer[..count]);
                if bytes.len() > max_output_bytes {
                    stop.store(true, Ordering::Release);
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                stop.store(true, Ordering::Release);
                return Err(error);
            }
        }
    }
    Ok(bytes)
}

/// 执行命令并读取标准输出
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @return 去除命令行额外换行后的 UTF-8 输出
/// @throws PortError 程序不存在、等待失败、超时、退出失败、输出超限或输出不是 UTF-8 时返回
pub(crate) fn capture(program: &str, args: &[&str]) -> Result<String, PortError> {
    capture_with_limit(program, args, crate::MAX_CLIPBOARD_OBJECT_BYTES)
}

/// 在显式标准输出上限内执行命令并读取 UTF-8 结果
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param max_output_bytes 允许读取的最大标准输出字节数
/// @return 去除命令行额外换行后的 UTF-8 输出
/// @throws PortError 程序不存在、等待失败、超时、退出失败、输出超限或不是 UTF-8 时返回
pub(crate) fn capture_with_limit(
    program: &str,
    args: &[&str],
    max_output_bytes: usize,
) -> Result<String, PortError> {
    capture_with_limit_and_timeout(program, args, max_output_bytes, COMMAND_TIMEOUT)
}

/// 在显式截止时间和标准输出上限内执行命令并读取 UTF-8 结果
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param max_output_bytes 允许读取的最大标准输出字节数
/// @param timeout 命令允许执行的最长时间
/// @return 去除命令行额外换行后的 UTF-8 输出
/// @throws PortError 程序不存在、等待失败、超时、退出失败、输出超限或不是 UTF-8 时返回
fn capture_with_limit_and_timeout(
    program: &str,
    args: &[&str],
    max_output_bytes: usize,
    timeout: Duration,
) -> Result<String, PortError> {
    let bytes = capture_bytes_with_limit_and_timeout(program, args, max_output_bytes, timeout)?;
    String::from_utf8(bytes).map_err(|error| {
        PortError::new(
            "clipboard_read_failed",
            format!("剪切板读取结果不是 UTF-8: {error}"),
        )
    })
}

/// 执行命令并读取原始标准输出
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @return 命令输出的原始字节
/// @throws PortError 程序不存在、等待失败、超时、退出失败或输出超限时返回
pub(crate) fn capture_bytes(program: &str, args: &[&str]) -> Result<Vec<u8>, PortError> {
    capture_bytes_with_limit(program, args, crate::MAX_CLIPBOARD_OBJECT_BYTES)
}

/// 在显式上限内执行命令并读取原始标准输出
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param max_output_bytes 允许读取的最大标准输出字节数
/// @return 命令输出的原始字节
/// @throws PortError 程序不存在、等待失败、超时、退出失败或输出超过上限时返回
pub(crate) fn capture_bytes_with_limit(
    program: &str,
    args: &[&str],
    max_output_bytes: usize,
) -> Result<Vec<u8>, PortError> {
    capture_bytes_with_limit_and_timeout(program, args, max_output_bytes, COMMAND_TIMEOUT)
}

/// 在显式截止时间和标准输出上限内执行命令并读取原始标准输出
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param max_output_bytes 允许读取的最大标准输出字节数
/// @param timeout 命令允许执行的最长时间
/// @return 命令输出的原始字节
/// @throws PortError 程序不存在、等待失败、超时、退出失败或输出超过上限时返回
fn capture_bytes_with_limit_and_timeout(
    program: &str,
    args: &[&str],
    max_output_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, PortError> {
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|error| {
        PortError::new(
            "clipboard_read_failed",
            format!("无法执行剪切板读取程序 {program}: {error}"),
        )
    })?;
    let process_id = child.id();
    let Some(stdout) = child.stdout.take() else {
        terminate_and_reap(&mut child);
        return Err(PortError::new(
            "clipboard_read_failed",
            format!("无法读取剪切板读取程序 {program} 的标准输出"),
        ));
    };
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let mut reader = Some(thread::spawn(move || {
        read_stdout_bounded(stdout, max_output_bytes, reader_stop)
    }));
    let wait_outcome =
        wait_for_child_bounded(&mut child, deadline, || stop.load(Ordering::Acquire));
    let join_deadline = if matches!(
        &wait_outcome,
        Ok(BoundedWaitOutcome::TimedOut | BoundedWaitOutcome::Cancelled) | Err(_)
    ) {
        Instant::now() + COMMAND_CLEANUP_TIMEOUT
    } else {
        deadline
    };
    let mut read_result = join_thread_bounded(&mut reader, join_deadline);
    let reader_timed_out = read_result.is_none();
    if reader_timed_out && matches!(&wait_outcome, Ok(BoundedWaitOutcome::Exited(_))) {
        read_result = terminate_process_tree_and_join_worker(process_id, &mut reader);
    }
    match wait_outcome {
        Ok(BoundedWaitOutcome::TimedOut) => {
            return Err(PortError::new(
                "clipboard_read_failed",
                format!("剪切板读取程序 {program} 超时"),
            ));
        }
        Ok(BoundedWaitOutcome::Cancelled) => {}
        Ok(BoundedWaitOutcome::Exited(status)) => {
            if reader_timed_out {
                return Err(PortError::new(
                    "clipboard_read_failed",
                    format!("剪切板读取程序 {program} 超时"),
                ));
            }
            let bytes = match read_result {
                Some(Ok(Ok(bytes))) => bytes,
                Some(Ok(Err(error))) => {
                    return Err(PortError::new(
                        "clipboard_read_failed",
                        format!("读取剪切板读取程序 {program} 的输出失败: {error}"),
                    ));
                }
                Some(Err(_)) => {
                    return Err(PortError::new(
                        "clipboard_read_failed",
                        format!("读取剪切板读取程序 {program} 的输出任务异常结束"),
                    ));
                }
                None => {
                    return Err(PortError::new(
                        "clipboard_read_failed",
                        format!("剪切板读取程序 {program} 超时"),
                    ));
                }
            };
            if bytes.len() > max_output_bytes {
                return Err(PortError::new(
                    crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                    "剪切板对象超过大小上限",
                ));
            }
            if status.success() {
                return Ok(bytes);
            }
            return Err(PortError::new(
                "clipboard_read_failed",
                format!("剪切板读取程序 {program} 返回失败状态"),
            ));
        }
        Err(error) => {
            return Err(PortError::new(
                "clipboard_read_failed",
                format!("等待剪切板读取程序 {program} 失败: {error}"),
            ));
        }
    }
    match read_result {
        Some(Ok(Ok(bytes))) if bytes.len() > max_output_bytes => Err(PortError::new(
            crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
            "剪切板对象超过大小上限",
        )),
        Some(Ok(Ok(bytes))) => Err(PortError::new(
            "clipboard_read_failed",
            format!(
                "读取剪切板读取程序 {program} 提前终止并返回 {} 字节",
                bytes.len()
            ),
        )),
        Some(Ok(Err(error))) => Err(PortError::new(
            "clipboard_read_failed",
            format!("读取剪切板读取程序 {program} 的输出失败: {error}"),
        )),
        Some(Err(_)) => Err(PortError::new(
            "clipboard_read_failed",
            format!("读取剪切板读取程序 {program} 的输出任务异常结束"),
        )),
        None => Err(PortError::new(
            "clipboard_read_failed",
            format!("剪切板读取程序 {program} 超时"),
        )),
    }
}

/// 向命令的标准输入写入剪切板文本
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param text 要写入的文本
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 程序不存在、等待失败、超时、输入写入失败或退出失败时返回
pub(crate) fn write(program: &str, args: &[&str], text: &str) -> Result<(), PortError> {
    write_bytes(program, args, text.as_bytes())
}

/// 向命令的标准输入写入原始剪切板数据
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param bytes 要写入的原始数据
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 程序不存在、等待失败、超时、输入写入失败或退出失败时返回
pub(crate) fn write_bytes(program: &str, args: &[&str], bytes: &[u8]) -> Result<(), PortError> {
    write_bytes_with_timeout(program, args, bytes, COMMAND_TIMEOUT)
}

/// 在显式截止时间内向命令标准输入写入原始数据
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param bytes 要写入的原始数据
/// @param timeout 命令允许执行的最长时间
/// @return 写入成功且命令在截止时间内成功退出时返回 `Ok(())`
/// @throws PortError 程序不存在、等待失败、超时、输入写入失败或退出失败时返回
fn write_bytes_with_timeout(
    program: &str,
    args: &[&str],
    bytes: &[u8],
    timeout: Duration,
) -> Result<(), PortError> {
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|error| {
        PortError::new(
            "clipboard_write_failed",
            format!("无法执行剪切板写入程序 {program}: {error}"),
        )
    })?;
    let process_id = child.id();
    let stdin = child.stdin.take();
    let write_failed = Arc::new(AtomicBool::new(false));
    let mut writer = stdin.map(|stdin| {
        let payload = bytes.to_vec();
        let write_failed = Arc::clone(&write_failed);
        thread::spawn(move || -> io::Result<()> {
            let mut stdin = stdin;
            let result = stdin.write_all(&payload);
            drop(stdin);
            if result.is_err() {
                write_failed.store(true, Ordering::Release);
            }
            result
        })
    });
    let has_writer = writer.is_some();
    let wait_outcome = wait_for_child_bounded(&mut child, deadline, || {
        write_failed.load(Ordering::Acquire)
    });
    let join_deadline = if matches!(
        &wait_outcome,
        Ok(BoundedWaitOutcome::TimedOut | BoundedWaitOutcome::Cancelled) | Err(_)
    ) {
        Instant::now() + COMMAND_CLEANUP_TIMEOUT
    } else {
        deadline
    };
    let mut write_result = join_thread_bounded(&mut writer, join_deadline);
    let writer_timed_out = has_writer && write_result.is_none();
    if writer_timed_out && matches!(&wait_outcome, Ok(BoundedWaitOutcome::Exited(_))) {
        write_result = terminate_process_tree_and_join_worker(process_id, &mut writer);
    }
    match wait_outcome {
        Ok(BoundedWaitOutcome::TimedOut) => Err(PortError::new(
            "clipboard_write_failed",
            format!("剪切板写入程序 {program} 超时"),
        )),
        Ok(BoundedWaitOutcome::Cancelled) => match write_result {
            Some(Ok(Err(error))) => Err(PortError::new(
                "clipboard_write_failed",
                format!("向剪切板写入程序 {program} 发送数据失败: {error}"),
            )),
            Some(Err(_)) => Err(PortError::new(
                "clipboard_write_failed",
                format!("向剪切板写入程序 {program} 发送数据的任务异常结束"),
            )),
            _ => Err(PortError::new(
                "clipboard_write_failed",
                format!("向剪切板写入程序 {program} 发送数据失败"),
            )),
        },
        Ok(BoundedWaitOutcome::Exited(status)) => {
            if writer_timed_out {
                return Err(PortError::new(
                    "clipboard_write_failed",
                    format!("剪切板写入程序 {program} 超时"),
                ));
            }
            match (has_writer, write_result) {
                (true, None) => Err(PortError::new(
                    "clipboard_write_failed",
                    format!("剪切板写入程序 {program} 超时"),
                )),
                (true, Some(Ok(Ok(())))) if status.success() => Ok(()),
                (true, Some(Ok(Ok(())))) => Err(PortError::new(
                    "clipboard_write_failed",
                    format!("剪切板写入程序 {program} 返回失败状态"),
                )),
                (true, Some(Ok(Err(error)))) => Err(PortError::new(
                    "clipboard_write_failed",
                    format!("向剪切板写入程序 {program} 发送数据失败: {error}"),
                )),
                (true, Some(Err(_))) => Err(PortError::new(
                    "clipboard_write_failed",
                    format!("向剪切板写入程序 {program} 发送数据的任务异常结束"),
                )),
                (false, _) if status.success() => Ok(()),
                (false, _) => Err(PortError::new(
                    "clipboard_write_failed",
                    format!("剪切板写入程序 {program} 返回失败状态"),
                )),
            }
        }
        Err(error) => Err(PortError::new(
            "clipboard_write_failed",
            format!("等待剪切板写入程序 {program} 失败: {error}"),
        )),
    }
}

/// 执行不需要输出的平台命令
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @return 命令成功时返回 `Ok(())`
/// @throws PortError 程序不存在、等待失败、超时或退出失败时返回
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn run(program: &str, args: &[&str]) -> Result<(), PortError> {
    run_with_timeout(program, args, COMMAND_TIMEOUT)
}

/// 在显式截止时间内执行不需要输出的平台命令
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param timeout 命令允许执行的最长时间
/// @return 命令在截止时间内成功退出时返回 `Ok(())`
/// @throws PortError 程序不存在、等待失败、超时或退出失败时返回
#[cfg(any(windows, target_os = "linux", test))]
fn run_with_timeout(program: &str, args: &[&str], timeout: Duration) -> Result<(), PortError> {
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|error| {
        PortError::new(
            "platform_command_failed",
            format!("无法执行平台命令 {program}: {error}"),
        )
    })?;
    match wait_for_child_bounded(&mut child, deadline, || false) {
        Ok(BoundedWaitOutcome::Exited(status)) if status.success() => Ok(()),
        Ok(BoundedWaitOutcome::Exited(_)) | Ok(BoundedWaitOutcome::Cancelled) => {
            Err(PortError::new(
                "platform_command_failed",
                format!("平台命令 {program} 返回失败状态"),
            ))
        }
        Ok(BoundedWaitOutcome::TimedOut) => Err(PortError::new(
            "platform_command_timeout",
            format!("平台命令 {program} 超时"),
        )),
        Err(error) => Err(PortError::new(
            "platform_command_failed",
            format!("等待平台命令 {program} 失败: {error}"),
        )),
    }
}

/// 判断系统是否能启动指定的命令
///
/// @param program 要探测的程序名
/// @return 程序在截止时间内退出时返回 `true`
pub(crate) fn command_available(program: &str) -> bool {
    command_available_with_timeout(program, COMMAND_TIMEOUT)
}

/// 在显式截止时间内判断系统是否能启动指定命令
///
/// @param program 要探测的程序名
/// @param timeout 探活命令允许执行的最长时间
/// @return 程序在截止时间内退出时返回 `true`
fn command_available_with_timeout(program: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    matches!(
        wait_for_child_bounded(&mut child, deadline, || false),
        Ok(BoundedWaitOutcome::Exited(_))
    )
}

/// 为命令读取的剪切板内容生成稳定变化令牌
///
/// @param value 剪切板文本
/// @return 稳定的非零变化令牌
#[allow(dead_code)]
pub(crate) fn sequence(value: &str) -> u64 {
    sequence_bytes(value.as_bytes())
}

/// 为原始剪切板数据生成稳定变化令牌
///
/// @param value 剪切板原始数据
/// @return 稳定的非零变化令牌
pub(crate) fn sequence_bytes(value: &[u8]) -> u64 {
    let mut hash = 14_695_981_039_346_656_037_u64;
    for byte in value {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1_099_511_628_211_u64);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// 在变化令牌保持不变时接受一次平台快照
///
/// 读取正文、敏感标记和来源信息前后分别核对平台变化令牌；任何中间变化都会丢弃本次结果并重试，
/// 连续变化超过上限时返回稳定错误，避免把不同代际的内容拼接成同一快照
///
/// @param read 读取完整平台快照的函数
/// @param token 读取当前平台变化令牌的函数
/// @return 变化前后令牌一致时返回该稳定令牌与快照读取结果
/// @throws PortError 令牌读取失败、持续变化或快照读取失败时返回
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn read_stable_snapshot<T, R, K>(
    mut read: R,
    mut token: K,
) -> Result<(u64, T), PortError>
where
    R: FnMut() -> Result<T, PortError>,
    K: FnMut() -> Result<u64, PortError>,
{
    const MAX_ATTEMPTS: usize = 4;
    for _ in 0..MAX_ATTEMPTS {
        let before = token()?;
        let snapshot = read();
        let after = token()?;
        if before == after {
            return snapshot.map(|value| (before, value));
        }
    }
    Err(PortError::new(
        "clipboard_changed_during_read",
        "剪切板在读取期间持续变化，已丢弃不一致快照",
    ))
}

/// 返回系统当前的 Unix 毫秒时间戳
///
/// @return 当前时间戳，系统时钟异常时返回零
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// 将平台命令返回的 URI 列表转换为剪切板表示集合
///
/// 文件 URI 会保留文件名和 URI，普通 URI 也会作为独立表示保留，供写回和搜索使用
///
/// @param value 以换行分隔的 URI 列表
/// @return 转换后的剪切板表示
pub(crate) fn parse_uri_list(value: &str) -> Vec<ClipboardRepresentation> {
    parse_uri_list_with_budget(value, |_| true).unwrap_or_default()
}

/// 在预算内将 URI 列表转换为剪切板表示集合
///
/// 每项派生字符串在分配前通过 `charge` 计费；任一分配超限时返回 `None` 并停止继续物化
///
/// @param value 以换行分隔的 URI 列表
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内转换后的表示集合，超限时返回 `None`
pub(crate) fn parse_uri_list_with_budget<F>(
    value: &str,
    mut charge: F,
) -> Option<Vec<ClipboardRepresentation>>
where
    F: FnMut(usize) -> bool,
{
    let mut values = Vec::new();
    for line in value.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let representation = parse_uri_line_with_budget(line, &mut charge)?;
        values.push(representation);
    }
    Some(values)
}

/// 在预算内解析单行 URI，并在无需规范化时直接复用原始 owned 字符串
///
/// @param value 单行或多行 URI 文本
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内转换后的表示集合，超限时返回 `None`
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_uri_list_owned_with_budget<F>(
    value: String,
    mut charge: F,
) -> Option<Vec<ClipboardRepresentation>>
where
    F: FnMut(usize) -> bool,
{
    if !value.contains('\n') && !value.contains('\r') {
        let trimmed = value.trim();
        if trimmed.len() == value.len() && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if value.as_bytes().contains(&b'\\') {
                let representation = parse_uri_line_with_budget(&value, &mut charge)?;
                return Some(vec![representation]);
            }
            let representation = if value.starts_with("file://") {
                file_uri_representation_with_owned_uri(value, &mut charge)?
            } else {
                ClipboardRepresentation::Uri { uri: value }
            };
            return Some(vec![representation]);
        }
    }
    parse_uri_list_with_budget(&value, charge)
}

/// 将以换行分隔的本地文件路径列表转换为剪切板表示集合
///
/// Windows 的 PowerShell 读取命令会返回本地路径而非 URI，这里统一转换为可持久化
/// 的 file URI；macOS 旧式文件列表改为逐项保留原始路径，不再经过本函数
///
/// @param value 以换行分隔的本地文件路径
/// @return 文件表示集合
#[cfg(test)]
pub(crate) fn parse_path_list(value: &str) -> Vec<ClipboardRepresentation> {
    parse_path_list_with_budget(value, |_| true).unwrap_or_default()
}

/// 在预算内将本地文件路径列表转换为剪切板表示集合
///
/// 每个派生文件表示在分配名称与 URI 之前按名称、MIME 与 URI 字节合计计费，任一分配超限时
/// 返回 `None` 并停止继续物化
///
/// @param value 以换行分隔的本地文件路径
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内转换后的文件表示集合，超限时返回 `None`
#[cfg(any(windows, test))]
pub(crate) fn parse_path_list_with_budget<F>(
    value: &str,
    mut charge: F,
) -> Option<Vec<ClipboardRepresentation>>
where
    F: FnMut(usize) -> bool,
{
    let mut values = Vec::new();
    for line in value.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        values.push(file_representation_from_path_with_budget(
            line,
            &mut charge,
        )?);
    }
    Some(values)
}

/// 在预算内将单个 URI 转换为剪切板表示
///
/// 无需规范化时借用原字符串，仅在构造表示需要所有权或规范化时才计费分配
///
/// @param uri 剪贴板携带的 URI
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内的文件或普通 URI 表示，超限时返回 `None`
fn parse_uri_line_with_budget<F>(uri: &str, charge: &mut F) -> Option<ClipboardRepresentation>
where
    F: FnMut(usize) -> bool,
{
    let uri = uri.trim();
    if uri.is_empty() {
        return None;
    }
    if uri.as_bytes().contains(&b'\\') {
        if !charge(uri.len()) {
            return None;
        }
        let normalized = uri.replace('\\', "/");
        if normalized.starts_with("file://") {
            return file_uri_representation_with_owned_uri(normalized, charge);
        }
        return Some(ClipboardRepresentation::Uri { uri: normalized });
    }
    if uri.starts_with("file://") {
        let name = file_uri_name_with_budget(uri, charge)?;
        let mime_type = charge_mime_type(mime_type_for_name(&name), charge)?;
        if !charge(uri.len()) {
            return None;
        }
        return Some(ClipboardRepresentation::File {
            name,
            mime_type,
            uri: uri.to_owned(),
        });
    }
    if !charge(uri.len()) {
        return None;
    }
    Some(ClipboardRepresentation::Uri {
        uri: uri.to_owned(),
    })
}

/// 使用已经规范化的 owned URI 构造文件表示
///
/// 原始 owned 字符串直接作为表示的 URI，避免额外复制
///
/// @param uri 已规范化的 file URI
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内的文件表示，超限时返回 `None`
fn file_uri_representation_with_owned_uri<F>(
    uri: String,
    charge: &mut F,
) -> Option<ClipboardRepresentation>
where
    F: FnMut(usize) -> bool,
{
    let name = file_uri_name_with_budget(&uri, charge)?;
    let mime_type = charge_mime_type(mime_type_for_name(&name), charge)?;
    Some(ClipboardRepresentation::File {
        name,
        mime_type,
        uri,
    })
}

/// 在预算内为 MIME 类型字符串分配 owned 副本
///
/// @param mime_type 静态 MIME 类型
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内的 owned MIME 类型，超限时返回 `None`
fn charge_mime_type<F>(mime_type: Option<&'static str>, charge: &mut F) -> Option<Option<String>>
where
    F: FnMut(usize) -> bool,
{
    match mime_type {
        Some(mime) => {
            if !charge(mime.len()) {
                return None;
            }
            Some(Some(mime.to_owned()))
        }
        None => Some(None),
    }
}

/// 从 file URI 中提取最后一个非空解码路径段作为显示名称
///
/// 仅在最后一段上解码百分号字节与 UTF-8 lossy 输出，避免为完整路径与名称创建多份副本；
/// 解码字节与 lossy 输出都在分配前计费
///
/// @param uri 文件 URI
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内的显示名称，超限时返回 `None`
fn file_uri_name_with_budget<F>(uri: &str, charge: &mut F) -> Option<String>
where
    F: FnMut(usize) -> bool,
{
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let bytes = raw.as_bytes();
    let Some(span) = last_decoded_path_segment(bytes) else {
        let fallback = "file";
        if !charge(fallback.len()) {
            return None;
        }
        return Some(fallback.to_owned());
    };
    if !charge(span.decoded_len) {
        return None;
    }
    let mut decoded = Vec::with_capacity(span.decoded_len);
    decode_percent_bytes(&bytes[span.start..span.end], &mut decoded);
    match String::from_utf8(decoded) {
        Ok(name) => Some(name),
        Err(error) => {
            let bytes = error.as_bytes();
            let lossy_len = utf8_lossy_len(bytes);
            if !charge(lossy_len) {
                return None;
            }
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

/// 解码路径中最后一段非空路径的原始字节范围
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DecodedSegmentSpan {
    /// 原始字节起始下标（含）
    start: usize,
    /// 原始字节结束下标（不含）
    end: usize,
    /// 百分号解码后的字节长度
    decoded_len: usize,
}

/// 在百分号解码后的路径字节中定位最后一个非空路径段
///
/// 从尾部反向扫描，`/`（以及 Windows 下的 `\`）在百分号解码后视为路径分隔符
///
/// @param bytes `file://` 之后的原始字节
/// @return 存在非空路径段时返回原始范围与解码长度，否则返回 `None`
fn last_decoded_path_segment(bytes: &[u8]) -> Option<DecodedSegmentSpan> {
    let mut index = bytes.len();
    let mut segment_end = bytes.len();
    let mut decoded_len = 0usize;
    while index > 0 {
        let (step, decoded) = if index >= 3
            && bytes[index - 3] == b'%'
            && hex_value(bytes[index - 2]).is_some()
            && hex_value(bytes[index - 1]).is_some()
        {
            let high = hex_value(bytes[index - 2]).unwrap_or(0);
            let low = hex_value(bytes[index - 1]).unwrap_or(0);
            (3usize, (high << 4) | low)
        } else {
            (1usize, bytes[index - 1])
        };
        index -= step;
        let separator = decoded == b'/' || (cfg!(windows) && decoded == b'\\');
        if separator {
            if decoded_len > 0 {
                return Some(DecodedSegmentSpan {
                    start: index + step,
                    end: segment_end,
                    decoded_len,
                });
            }
            // 跳过结尾连续分隔符，继续寻找最后一个非空段
            segment_end = index;
        } else {
            decoded_len = decoded_len.saturating_add(1);
        }
    }
    if decoded_len > 0 {
        Some(DecodedSegmentSpan {
            start: 0,
            end: segment_end,
            decoded_len,
        })
    } else {
        None
    }
}

/// 在预算内将本地文件路径转换为文件表示
///
/// @param path 平台返回的本地文件路径
/// @param charge 分配前计费闭包，返回 `false` 表示预算不足
/// @return 预算内的文件表示，超限时返回 `None`
#[cfg(any(windows, test))]
fn file_representation_from_path_with_budget<F>(
    path: &str,
    charge: &mut F,
) -> Option<ClipboardRepresentation>
where
    F: FnMut(usize) -> bool,
{
    let normalized = path.replace('\\', "/");
    let name = normalized
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(normalized.as_str());
    let mime_type = mime_type_for_name(name);
    let uri_len = path_to_file_uri_len(path);
    let representation_len = name
        .len()
        .checked_add(mime_type.map_or(0, str::len))?
        .checked_add(uri_len)?;
    if !charge(representation_len) {
        return None;
    }
    Some(ClipboardRepresentation::File {
        name: name.to_owned(),
        mime_type: mime_type.map(str::to_owned),
        uri: path_to_file_uri(path),
    })
}

/// 提取 macOS 原始文件路径中的最后一段名称
///
/// macOS 文件名允许包含反斜杠，因此不能把反斜杠当作路径分隔符
///
/// @param path macOS 原始文件路径
/// @return 路径最后一段名称，没有名称时返回原路径
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_legacy_file_name(path: &str) -> &str {
    path.rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

/// 计算 macOS 原始路径转换为 file URI 后的字节长度
///
/// 该长度包含 `file://` 前缀、必要的前导斜杠以及百分号编码后的正文长度，供读取预算
/// 在分配派生 URI 之前完成计费
///
/// @param path macOS 原始文件路径
/// @return 编码后的 file URI 字节长度
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_legacy_file_uri_len(path: &str) -> usize {
    let encoded_len = encoded_file_uri_path_len(path, false);
    "file://"
        .len()
        .saturating_add(encoded_len)
        .saturating_add(usize::from(!path.starts_with('/')))
}

/// 将 macOS 原始文件路径转换为不丢失文件名的 file URI
///
/// 反斜杠、控制字符和 URI 保留字符都会进行百分号编码，避免把合法文件名误当作路径
/// 分隔符或在 URI 中截断
///
/// @param path macOS 原始文件路径
/// @return 经过最小必要百分号编码的 file URI
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_legacy_file_uri(path: &str) -> String {
    let mut encoded = String::with_capacity(macos_legacy_file_uri_len(path));
    encoded.push_str("file://");
    if !path.starts_with('/') {
        encoded.push('/');
    }
    encode_file_uri_path_into(path, false, &mut encoded);
    encoded
}

/// 计算本地路径转换为 file URI 后的精确字节长度
///
/// @param path 平台本地路径
/// @return 经过最小百分号编码的 file URI 字节长度
#[cfg(any(windows, test))]
fn path_to_file_uri_len(path: &str) -> usize {
    let drive_prefix = cfg!(windows) && path.as_bytes().get(1) == Some(&b':');
    let needs_separator = if drive_prefix {
        true
    } else {
        !path.starts_with('/') && !path.starts_with('\\')
    };
    "file://"
        .len()
        .saturating_add(usize::from(needs_separator))
        .saturating_add(encoded_file_uri_path_len(path, true))
}

/// 生成稳定的 file URI
///
/// @param path 平台本地路径
/// @return 经过最小百分号编码的 file URI
#[cfg(any(windows, test))]
fn path_to_file_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path_to_file_uri_len(path));
    uri.push_str("file://");
    let drive_prefix = cfg!(windows) && path.as_bytes().get(1) == Some(&b':');
    if drive_prefix || (!path.starts_with('/') && !path.starts_with('\\')) {
        uri.push('/');
    }
    encode_file_uri_path_into(path, true, &mut uri);
    uri
}

/// 计算路径编码为 URI 路径部分后的字节长度
///
/// @param path 待编码路径
/// @param replace_backslash 是否先把反斜杠规范为路径分隔符
/// @return 编码后的路径字节长度
#[cfg(any(windows, target_os = "macos", test))]
fn encoded_file_uri_path_len(path: &str, replace_backslash: bool) -> usize {
    let mut length = 0usize;
    for character in path.chars() {
        if replace_backslash && character == '\\' {
            length = length.saturating_add(1);
            continue;
        }
        length =
            length.saturating_add(encoded_file_uri_character_len(character, replace_backslash));
    }
    length
}

/// 将路径按 URI 规则编码后追加到输出字符串
///
/// @param path 待编码路径
/// @param replace_backslash 是否先把反斜杠规范为路径分隔符
/// @param output 追加编码结果的输出字符串
#[cfg(any(windows, target_os = "macos", test))]
fn encode_file_uri_path_into(path: &str, replace_backslash: bool, output: &mut String) {
    for character in path.chars() {
        if replace_backslash && character == '\\' {
            output.push('/');
            continue;
        }
        match character {
            '%' => output.push_str("%25"),
            ' ' => output.push_str("%20"),
            '#' => output.push_str("%23"),
            '?' => output.push_str("%3F"),
            '\\' => output.push_str("%5C"),
            other if other.is_control() => {
                let mut buffer = [0u8; 4];
                for byte in other.encode_utf8(&mut buffer).as_bytes() {
                    output.push('%');
                    output.push(
                        char::from_digit(u32::from(*byte >> 4), 16)
                            .unwrap_or('0')
                            .to_ascii_uppercase(),
                    );
                    output.push(
                        char::from_digit(u32::from(*byte & 0x0f), 16)
                            .unwrap_or('0')
                            .to_ascii_uppercase(),
                    );
                }
            }
            other => output.push(other),
        }
    }
}

/// 计算单个字符编码后的字节长度
///
/// @param character 待编码字符
/// @param replace_backslash 是否把反斜杠规范为单个路径分隔符
/// @return 编码后的字节长度
#[cfg(any(windows, target_os = "macos", test))]
fn encoded_file_uri_character_len(character: char, replace_backslash: bool) -> usize {
    if replace_backslash && character == '\\' {
        return 1;
    }
    match character {
        '%' | ' ' | '#' | '?' | '\\' => 3,
        other if other.is_control() => other.len_utf8().saturating_mul(3),
        other => other.len_utf8(),
    }
}

/// 解码 file URI 中的百分号编码路径
///
/// @param uri 文件 URI
/// @return 可用于提取文件名和解码展示的路径
#[cfg(any(windows, test))]
fn decoded_file_path(uri: &str) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let mut output = Vec::with_capacity(raw.len());
    decode_percent_bytes(raw.as_bytes(), &mut output);
    String::from_utf8_lossy(&output).into_owned()
}

/// 将百分号编码字节解码后追加到输出缓冲区
///
/// 无效的 `%` 序列保持原样，与 URI 百分号解码的宽松语义一致
///
/// @param input 待解码的原始字节
/// @param output 追加解码结果的输出缓冲区
fn decode_percent_bytes(input: &[u8], output: &mut Vec<u8>) {
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' && index + 2 < input.len() {
            if let (Some(high), Some(low)) =
                (hex_value(input[index + 1]), hex_value(input[index + 2]))
            {
                output.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        output.push(input[index]);
        index += 1;
    }
}

/// 计算 UTF-8 lossy 转换后的精确字节长度
///
/// 无效字节序列按替换字符 `U+FFFD` 的三字节长度累计，供分配前预算检查
///
/// @param bytes 待转换的原始字节
/// @return lossy 转换后字符串的字节长度
pub(crate) fn utf8_lossy_len(bytes: &[u8]) -> usize {
    let mut total = 0usize;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                total = total.saturating_add(valid.len());
                break;
            }
            Err(error) => {
                total = total.saturating_add(error.valid_up_to());
                let invalid_len = error
                    .error_len()
                    .unwrap_or_else(|| remaining.len() - error.valid_up_to());
                total = total.saturating_add('\u{FFFD}'.len_utf8());
                remaining = &remaining[error.valid_up_to() + invalid_len..];
            }
        }
    }
    total
}

/// 将 file URI 还原为当前平台可使用的本地路径
///
/// @param uri 文件 URI
/// @return file URI 可以还原时返回本地路径
#[cfg(any(windows, test))]
pub(crate) fn local_path_from_file_uri(uri: &str) -> Option<String> {
    let normalized = uri.trim().replace('\\', "/");
    if !normalized.starts_with("file://") {
        return None;
    }
    let mut path = decoded_file_path(&normalized);
    if cfg!(windows) {
        if path.starts_with('/')
            && path
                .as_bytes()
                .get(1)
                .is_some_and(|character| character.is_ascii_alphabetic())
            && path.as_bytes().get(2) == Some(&b':')
        {
            path.remove(0);
        }
        path = path.replace('/', "\\");
    }
    Some(path)
}

/// 将十六进制 ASCII 字符转换为半字节
///
/// @param byte 待转换字符
/// @return 有效十六进制字符对应数值
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 根据常见文件扩展名推断 MIME 类型
///
/// @param name 文件名
/// @return 可识别的 MIME 类型
pub(crate) fn mime_type_for_name(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(
        if extension.eq_ignore_ascii_case("txt")
            || extension.eq_ignore_ascii_case("md")
            || extension.eq_ignore_ascii_case("log")
        {
            "text/plain"
        } else if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") {
            "text/html"
        } else if extension.eq_ignore_ascii_case("rtf") {
            "application/rtf"
        } else if extension.eq_ignore_ascii_case("png") {
            "image/png"
        } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
            "image/jpeg"
        } else if extension.eq_ignore_ascii_case("gif") {
            "image/gif"
        } else if extension.eq_ignore_ascii_case("webp") {
            "image/webp"
        } else if extension.eq_ignore_ascii_case("tif") || extension.eq_ignore_ascii_case("tiff") {
            "image/tiff"
        } else if extension.eq_ignore_ascii_case("pdf") {
            "application/pdf"
        } else if extension.eq_ignore_ascii_case("json") {
            "application/json"
        } else if extension.eq_ignore_ascii_case("xml") {
            "application/xml"
        } else if extension.eq_ignore_ascii_case("zip") {
            "application/zip"
        } else {
            "application/octet-stream"
        },
    )
}

/// 将表示集合中的文件和普通 URI 编码为 X11/Wayland URI 列表
///
/// @param representations 剪切板表示集合
/// @return 至少包含一个 URI 时返回文本，否则返回 `None`
pub(crate) fn uri_list_from_representations(
    representations: &ClipboardRepresentations,
) -> Option<String> {
    let uris = representations
        .iter()
        .filter_map(|value| match value {
            ClipboardRepresentation::File { uri, .. } | ClipboardRepresentation::Uri { uri } => {
                Some(uri.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    (!uris.is_empty()).then(|| format!("{}\r\n", uris.join("\r\n")))
}

/// 优先写入丰富表示，并在失败时降级为纯文本或安全预览文本
///
/// @param target 平台写入目标
/// @param representations 当前条目的全部表示
/// @param write_rich 丰富表示写入函数
/// @param write_plain 纯文本降级写入函数
/// @return 丰富表示写入成功，或纯文本降级成功时返回 `Ok(())`
/// @throws PortError 丰富表示与纯文本降级都失败时返回
pub(crate) fn write_with_plain_fallback<C, R, P>(
    target: &mut C,
    representations: &ClipboardRepresentations,
    write_rich: R,
    write_plain: P,
) -> Result<(), PortError>
where
    R: FnOnce(&mut C) -> Result<(), PortError>,
    P: FnOnce(&mut C, &str) -> Result<(), PortError>,
{
    let rich_error = match write_rich(target) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let fallback = plain_fallback_text(representations);
    match fallback {
        Some(text) => write_plain(target, &text),
        None => Err(rich_error),
    }
}

/// 从表示集合中提取可降级写出的纯文本
///
/// 纯图片条目没有文本语义，降级会返回 `None`，避免把类型摘要伪装成用户内容写入剪切板
///
/// @param representations 剪切板表示集合
/// @return 可安全降级写出的纯文本
pub(crate) fn plain_fallback_text(representations: &ClipboardRepresentations) -> Option<String> {
    if let Some(text) = representations.plain_text() {
        return Some(text.to_owned());
    }
    let only_images = !representations.is_empty()
        && representations
            .iter()
            .all(|value| matches!(value, ClipboardRepresentation::Image { .. }));
    if only_images {
        None
    } else {
        representations.preview_source()
    }
}

/// 以共用规则写出纯文本降级内容
///
/// 各平台命令适配器的纯文本回退只在最后一步的写入函数上不同，错误码与文本选取必须一致
///
/// @param representations 当前条目的全部表示
/// @param write 平台纯文本写入函数
/// @return 写出成功时返回 `Ok(())`
/// @throws PortError 表示集合没有可用纯文本或平台写入失败时返回
pub(crate) fn write_plain_fallback<F>(
    representations: &ClipboardRepresentations,
    write: F,
) -> Result<(), PortError>
where
    F: FnOnce(&str) -> Result<(), PortError>,
{
    let text = plain_fallback_text(representations).ok_or_else(|| {
        PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
    })?;
    write(&text)
}

/// 将 XDG 密码管理器提示转换为平台敏感状态
///
/// X11 与 Wayland 共用 `x-kde-passwordManagerHint` 的取值约定，判定规则必须一致
/// 只有明确的公开取值才返回普通状态，空白、未知或敏感提示一律保守排除
///
/// @param hint `x-kde-passwordManagerHint` 的目标内容
/// @return 明确公开时返回普通状态，其余情况返回排除状态
pub(crate) fn sensitive_state_from_hint(hint: &str) -> SensitiveState {
    let hint = hint.replace('\0', "").trim().to_ascii_lowercase();
    match hint.as_str() {
        "normal" | "public" => SensitiveState::Normal,
        _ => SensitiveState::Excluded,
    }
}

/// 根据目标类型声明与提示内容判定密码管理器敏感状态
///
/// 仅当目标类型列表成功返回且确认未声明 `x-kde-passwordManagerHint` 时才返回普通状态；
/// 目标已声明但读取失败、列表不可用或提示取值异常时保守排除
///
/// @param list_types 查询当前剪切板声明 MIME 类型的函数
/// @param read_hint 读取 `x-kde-passwordManagerHint` 内容的函数
/// @return 判定后的敏感状态
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn password_manager_hint_state<L, R>(list_types: L, read_hint: R) -> SensitiveState
where
    L: FnOnce() -> Result<String, PortError>,
    R: FnOnce() -> Result<String, PortError>,
{
    password_manager_hint_state_from_targets(list_types(), read_hint)
}

/// 根据已读取的目标类型声明与提示内容判定敏感状态
///
/// 与 `password_manager_hint_state` 使用同一失败关闭规则，但允许调用方先完成
/// 目标类型查询，再按需读取提示内容，避免同时可变借用同一个读取器
///
/// @param targets 目标类型列表查询结果
/// @param read_hint 读取 `x-kde-passwordManagerHint` 内容的函数
/// @return 判定后的敏感状态
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn password_manager_hint_state_from_targets<R>(
    targets: Result<String, PortError>,
    read_hint: R,
) -> SensitiveState
where
    R: FnOnce() -> Result<String, PortError>,
{
    const HINT_TARGET: &str = "x-kde-passwordManagerHint";
    if let Ok(targets) = targets {
        let mut has_targets = false;
        let mut declares_hint = false;
        for target in targets
            .lines()
            .map(str::trim)
            .filter(|target| !target.is_empty())
        {
            has_targets = true;
            if target.eq_ignore_ascii_case(HINT_TARGET) {
                declares_hint = true;
                break;
            }
        }
        if has_targets && !declares_hint {
            return SensitiveState::Normal;
        }
    }
    match read_hint() {
        Ok(hint) => sensitive_state_from_hint(&hint),
        Err(_) => SensitiveState::Excluded,
    }
}

/// 根据目标类型声明与提示内容判定敏感状态，并透传剪切板大小限制错误
///
/// 普通目标查询或提示读取失败仍按 `password_manager_hint_state_from_targets` 的
/// 失败关闭规则降级；只有稳定的剪切板大小限制错误需要交给平台读取调用方处理，
/// 避免把明确的超限反馈伪装成敏感内容排除。
///
/// @param targets 目标类型列表查询结果
/// @param read_hint 读取 `x-kde-passwordManagerHint` 内容的函数
/// @return 敏感状态，或需要向上传递的剪切板大小限制错误
/// @throws PortError `CLIPBOARD_SIZE_LIMIT_ERROR_CODE` 对应的超限错误
#[cfg(any(target_os = "linux", test))]
pub(crate) fn password_manager_hint_state_from_targets_propagating_size_limit<R>(
    targets: Result<String, PortError>,
    read_hint: R,
) -> Result<SensitiveState, PortError>
where
    R: FnOnce() -> Result<String, PortError>,
{
    const HINT_TARGET: &str = "x-kde-passwordManagerHint";
    let targets = match targets {
        Ok(targets) => Some(targets),
        Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
            return Err(error);
        }
        Err(_) => None,
    };
    if let Some(targets) = targets {
        let mut has_targets = false;
        let mut declares_hint = false;
        for target in targets
            .lines()
            .map(str::trim)
            .filter(|target| !target.is_empty())
        {
            has_targets = true;
            if target.eq_ignore_ascii_case(HINT_TARGET) {
                declares_hint = true;
                break;
            }
        }
        if has_targets && !declares_hint {
            return Ok(SensitiveState::Normal);
        }
    }
    match read_hint() {
        Ok(hint) => Ok(sensitive_state_from_hint(&hint)),
        Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => Err(error),
        Err(_) => Ok(SensitiveState::Excluded),
    }
}

/// 将表示集合映射为可同时发布的 MIME target 及其原始字节
///
/// 纯文本会同时映射到常见的文本 target，富文本、图片和 URI 列表按原 MIME 保留
///
/// @param representations 剪切板表示集合
/// @return 去重后的 target 与字节内容
#[cfg(any(target_os = "linux", test))]
pub(crate) fn clipboard_payloads(
    representations: &ClipboardRepresentations,
) -> Vec<(String, Vec<u8>)> {
    let mut payloads = Vec::new();
    let mut seen = HashSet::new();
    if let Some(text) = plain_fallback_text(representations) {
        let bytes = text.into_bytes();
        push_payload(&mut payloads, &mut seen, "UTF8_STRING", bytes.clone());
        push_payload(
            &mut payloads,
            &mut seen,
            "text/plain;charset=utf-8",
            bytes.clone(),
        );
        push_payload(&mut payloads, &mut seen, "text/plain", bytes);
    }
    for representation in representations.iter() {
        match representation {
            ClipboardRepresentation::Html(html) => {
                push_payload(
                    &mut payloads,
                    &mut seen,
                    "text/html",
                    html.as_bytes().to_vec(),
                );
            }
            ClipboardRepresentation::RichText { mime_type, data } => {
                push_payload(&mut payloads, &mut seen, mime_type, data.clone());
            }
            ClipboardRepresentation::Image { mime_type, data } => {
                push_payload(&mut payloads, &mut seen, mime_type, data.clone());
            }
            ClipboardRepresentation::PlainText(_)
            | ClipboardRepresentation::File { .. }
            | ClipboardRepresentation::Uri { .. } => {}
        }
    }
    if let Some(uri_list) = uri_list_from_representations(representations) {
        push_payload(
            &mut payloads,
            &mut seen,
            "text/uri-list",
            uri_list.into_bytes(),
        );
    }
    payloads
}

/// 追加去重后的 MIME target
///
/// @param payloads 目标列表
/// @param seen 已出现的 target 集合
/// @param target 要追加的 target 名称
/// @param data 该 target 对应的原始字节
#[cfg(any(target_os = "linux", test))]
fn push_payload(
    payloads: &mut Vec<(String, Vec<u8>)>,
    seen: &mut HashSet<String>,
    target: &str,
    data: Vec<u8>,
) {
    if !valid_payload_target(target) || !seen.insert(target.to_ascii_lowercase()) {
        return;
    }
    payloads.push((target.to_owned(), data));
}

/// 判断 target 是否可安全编码为平台 selection 名称
///
/// @param target 待检查的 target 名称
/// @return 名称非空且仅包含可打印 ASCII 字符时返回 `true`
#[cfg(any(target_os = "linux", test))]
fn valid_payload_target(target: &str) -> bool {
    !target.is_empty() && target.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

/// 将平台进程名转换为来源应用元数据
///
/// @param name 平台返回的应用名或进程名
/// @return 非空时返回来源应用
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn source_app_from_name(name: &str) -> Option<SourceApp> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(SourceApp {
        process_name: name.to_owned(),
        display_name: Some(name.to_owned()),
    })
}

/// 判断平台类型列表是否声明了敏感内容标记
///
/// @param types 平台类型或粘贴板格式列表
/// @return 包含密码管理器或隐藏内容标记时返回 `true`
#[cfg(any(target_os = "macos", test))]
pub(crate) fn has_sensitive_pasteboard_marker(types: &str) -> bool {
    let types = types.to_ascii_lowercase();
    [
        "org.nspasteboard.concealedtype",
        "org.nspasteboard.transienttype",
        "x-kde-passwordmanagerhint",
        "excludeclipboardcontentfrommonitorprocessing",
        "clipboard viewer ignore",
    ]
    .iter()
    .any(|marker| types.contains(marker))
}

/// 解析 `CanIncludeInClipboardHistory` 标记声明的布尔值
///
/// 该标记只有明确禁止进入历史（0 / false / no / off）时才表示敏感，允许进入历史
/// （1 / true / yes / on）时不得误判；除明确允许值外的整数或未知编码都按无法识别处理；
/// 平台可能以 UTF-8 文本、单字节或小端 32/64 位整数携带该值
///
/// @param value 标记原始字节
/// @return 能解析出允许进入历史时返回 `Some`，无法识别时返回 `None`
#[cfg(any(target_os = "macos", windows, test))]
pub(crate) fn pasteboard_history_allowed(value: &[u8]) -> Option<bool> {
    if value.is_empty() {
        return None;
    }
    /// 解析文本形式的布尔标记
    ///
    /// @param text 标记文本
    /// @return 明确允许或禁止时返回对应布尔值，无法识别时返回 `None`
    fn parse_text(text: &str) -> Option<bool> {
        let normalized = text.trim_matches('\0').trim().to_ascii_lowercase();
        match normalized.as_str() {
            "0" | "false" | "no" | "off" => Some(false),
            "1" | "true" | "yes" | "on" => Some(true),
            _ => None,
        }
    }
    if let Ok(text) = std::str::from_utf8(value) {
        if let Some(allowed) = parse_text(text) {
            return Some(allowed);
        }
    }
    if value.len().is_multiple_of(2) {
        let pairs = value.as_chunks::<2>().0;
        let little = pairs
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        if let Ok(text) = String::from_utf16(&little) {
            if let Some(allowed) = parse_text(&text) {
                return Some(allowed);
            }
        }
        let big = pairs
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect::<Vec<_>>();
        if let Ok(text) = String::from_utf16(&big) {
            if let Some(allowed) = parse_text(&text) {
                return Some(allowed);
            }
        }
    }
    // 纯可打印文本未命中的情况下不按整数猜测，避免把二进制 plist 头误读为“允许”
    if value.iter().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    match value {
        [byte] => match *byte {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        [a, b, c, d] => match u32::from_le_bytes([*a, *b, *c, *d]) {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        [a, b, c, d, e, f, g, h] => match u64::from_le_bytes([*a, *b, *c, *d, *e, *f, *g, *h]) {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// 编码平台命令传输所需的 Base64 字段
///
/// @param value 原始字节
/// @return 标准 Base64 文本
#[cfg(any(windows, test))]
pub(crate) fn encode_transport_bytes(value: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(value)
}

/// 计算平台命令传输字段编码后的 Base64 字节长度
///
/// @param raw_len 原始字节长度
/// @return 标准 Base64 编码后的字节长度，计算溢出时返回 `usize::MAX`
#[cfg(any(windows, test))]
pub(crate) fn encoded_transport_len(raw_len: usize) -> usize {
    let encoded = raw_len
        .checked_div(3)
        .and_then(|groups| groups.checked_mul(4))
        .and_then(|length| length.checked_add(if raw_len.is_multiple_of(3) { 0 } else { 4 }));
    encoded.unwrap_or(usize::MAX)
}

/// 在分配前计算标准 Base64 传输字段解码后的原始字节长度
///
/// 仅校验字段形状与补齐规则，不执行内存分配；实际解码仍需再次验证内容
///
/// @param value Base64 文本
/// @return 字段形状有效时返回解码后的原始字节长度
#[cfg(any(windows, test))]
pub(crate) fn decoded_transport_len(value: &str) -> Option<usize> {
    let value = value.trim();
    if value.is_empty() {
        return Some(0);
    }
    let bytes = value.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let data = &bytes[..bytes.len().saturating_sub(padding)];
    let expected_remainder = match padding {
        0 => 0,
        1 => 3,
        2 => 2,
        _ => return None,
    };
    if data.len() % 4 != expected_remainder
        || !data
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'+' | b'/'))
    {
        return None;
    }
    Some((bytes.len() / 4).saturating_mul(3).saturating_sub(padding))
}

/// 解码平台命令传输的 Base64 字段
///
/// @param value Base64 文本
/// @return 解码后的原始字节
#[cfg(any(windows, test))]
pub(crate) fn decode_transport_bytes(value: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 相同文本应生成相同变化令牌，不同文本应生成不同令牌
    #[test]
    fn sequence_is_stable_for_command_polling() {
        assert_eq!(sequence("LumaClip"), sequence("LumaClip"));
        assert_ne!(sequence("LumaClip"), sequence("Luma Clip"));
        assert_ne!(sequence(""), 0);
    }

    /// 读取命令输出时应保留剪切板文本中的换行
    #[cfg(unix)]
    #[test]
    fn capture_preserves_trailing_newline() {
        assert_eq!(capture("printf", &["line\\n"]).unwrap(), "line\n");
    }

    /// 不存在的命令应返回稳定的剪切板读取错误
    #[test]
    fn missing_command_returns_read_error() {
        let error = capture("lumaclip-command-that-does-not-exist", &[]).unwrap_err();
        assert_eq!(error.code, "clipboard_read_failed");
    }

    /// 读取恰好等于业务上限的输出时应完整返回
    #[cfg(unix)]
    #[test]
    fn capture_bytes_accepts_output_at_exact_size_limit() {
        let limit = crate::MAX_CLIPBOARD_OBJECT_BYTES;
        let script = format!("head -c {limit} /dev/zero");
        let bytes = capture_bytes("sh", &["-c", &script]).expect("恰好上限的输出应被接受");
        assert_eq!(bytes.len(), limit);
    }

    /// 显式读取上限必须允许精确边界并在超出一字节时失败关闭
    #[cfg(unix)]
    #[test]
    fn capture_with_limit_enforces_explicit_stdout_hard_limit() {
        assert_eq!(
            capture_bytes_with_limit("printf", &["abcd"], 4).unwrap(),
            b"abcd"
        );
        assert_eq!(capture_with_limit("printf", &["abcd"], 4).unwrap(), "abcd");

        for error in [
            capture_bytes_with_limit("printf", &["abcde"], 4).unwrap_err(),
            capture_with_limit("printf", &["abcde"], 4).unwrap_err(),
        ] {
            assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        }
    }

    /// 超出业务上限一个字节时应返回稳定大小限制错误
    #[cfg(unix)]
    #[test]
    fn capture_bytes_rejects_output_over_size_limit() {
        let limit = crate::MAX_CLIPBOARD_OBJECT_BYTES;
        let script = format!("head -c {} /dev/zero", limit.saturating_add(1));
        match capture_bytes("sh", &["-c", &script]) {
            Err(error) => assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE),
            Ok(bytes) => panic!("超限输出必须被拒绝，实际返回 {} 字节", bytes.len()),
        }
    }

    /// 超限时持续输出的子进程应被终止并回收，避免僵尸进程残留
    #[cfg(unix)]
    #[test]
    fn capture_bytes_terminates_and_reaps_child_when_output_exceeds_limit() {
        let pid_file =
            std::env::temp_dir().join(format!("lumaclip-capture-bytes-{}.pid", std::process::id()));
        let script = r#"printf '%s' "$$" > "$1"; exec yes"#;
        let result = capture_bytes(
            "sh",
            &[
                "-c",
                script,
                "sh",
                pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("子进程应已写出自身 PID")
            .trim()
            .to_owned();
        let _ = std::fs::remove_file(&pid_file);
        match result {
            Err(error) => assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE),
            Ok(bytes) => panic!("无限输出必须被拒绝，实际返回 {} 字节", bytes.len()),
        }
        assert!(!pid.is_empty(), "应记录到子进程 PID");
        let alive = Command::new("kill")
            .args(["-0", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("应能执行 kill -0 检查进程状态")
            .success();
        assert!(!alive, "超限子进程 {pid} 应已被终止并回收");
    }

    /// 子进程写入大量标准错误时不应因管道阻塞或无界缓存导致失败
    #[cfg(unix)]
    #[test]
    fn capture_bytes_ignores_large_stderr_without_blocking() {
        let script = "head -c 1048576 /dev/zero >&2; printf ok";
        let bytes = capture_bytes("sh", &["-c", script]).expect("大量 stderr 不应影响 stdout 读取");
        assert_eq!(bytes, b"ok");
    }

    /// 挂起的读取子进程应在截止时间后终止并回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn capture_timeout_kills_and_reaps_child_and_differs_from_size_limit() {
        let pid_file = temporary_path("capture-timeout.pid");
        let _ = std::fs::remove_file(&pid_file);
        let script = r#"printf '%s' "$$" > "$1"; exec /bin/sleep 10"#;
        let started = Instant::now();
        let error = capture_bytes_with_limit_and_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            64,
            Duration::from_secs(2),
        )
        .expect_err("挂起读取必须超时");

        assert_eq!(error.code, "clipboard_read_failed");
        assert_ne!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "超时读取未被及时终止：{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("子进程应已写出自身 PID")
            .trim()
            .to_owned();
        let _ = std::fs::remove_file(&pid_file);
        assert!(!process_is_alive(&pid), "超时子进程 {pid} 应已被终止并回收");
    }

    /// 限长 UTF-8 读取应在挂起时超时并回收子进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn capture_with_limit_timeout_kills_and_reaps_child() {
        let pid_file = temporary_path("capture-limit-timeout.pid");
        let _ = std::fs::remove_file(&pid_file);
        let script = r#"printf '%s' "$$" > "$1"; exec /bin/sleep 10"#;
        let started = Instant::now();
        let error = capture_with_limit_and_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            64,
            Duration::from_secs(2),
        )
        .expect_err("挂起的限长读取必须超时");

        assert_eq!(error.code, "clipboard_read_failed");
        assert_ne!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "超时限长读取未被及时终止：{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("子进程应已写出自身 PID")
            .trim()
            .to_owned();
        let _ = std::fs::remove_file(&pid_file);
        assert!(!process_is_alive(&pid), "超时子进程 {pid} 应已被终止并回收");
    }

    /// 写入挂起子进程时应在截止时间后终止回收并保持敏感内容脱敏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn write_timeout_kills_and_reaps_child_without_leaking_payload() {
        let pid_file = temporary_path("write-timeout.pid");
        let _ = std::fs::remove_file(&pid_file);
        let script = r#"printf '%s' "$$" > "$1"; exec /bin/sleep 10"#;
        let payload = b"lumaclip-sensitive-sentinel".repeat(50_000);
        let started = Instant::now();
        let error = write_bytes_with_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            &payload,
            Duration::from_secs(2),
        )
        .expect_err("不读取标准输入的挂起写入必须超时");

        assert_eq!(error.code, "clipboard_write_failed");
        assert!(!error.message.contains("lumaclip-sensitive-sentinel"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "超时写入未被及时终止：{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("子进程应已写出自身 PID")
            .trim()
            .to_owned();
        let _ = std::fs::remove_file(&pid_file);
        assert!(!process_is_alive(&pid), "超时子进程 {pid} 应已被终止并回收");
    }

    /// 直接子进程退出后，继承标准输出的挂起后代也应在超时清理中终止
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(target_os = "macos")]
    #[test]
    fn capture_bytes_timeout_kills_descendant_holding_stdout_pipe() {
        let descendant = DescendantProcessGuard::new("capture-descendant-stdout.pid");
        let script = r#"/bin/sleep 30 & printf '%s' "$!" > "$1"; exit 0"#;
        let started = Instant::now();
        let error = capture_bytes_with_limit_and_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                descendant.pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            64,
            Duration::from_secs(2),
        )
        .expect_err("后代持有标准输出管道时读取必须超时");
        let descendant_pid = std::fs::read_to_string(&descendant.pid_file)
            .expect("后代进程应写出自身 PID")
            .trim()
            .to_owned();

        assert_eq!(error.code, "clipboard_read_failed");
        assert_ne!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        assert!(error.message.contains("超时"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "后代持有标准输出时读取未被有界终止：{:?}",
            started.elapsed()
        );
        assert!(
            wait_for_process_exit(&descendant_pid, Duration::from_secs(2)),
            "继承标准输出的后代进程 {descendant_pid} 应已被终止"
        );
    }

    /// 限长读取超时应终止仍在等待继承标准输出后代的直接子进程树
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(target_os = "macos")]
    #[test]
    fn capture_with_limit_timeout_kills_descendant_holding_stdout_pipe() {
        let descendant = DescendantProcessGuard::new("capture-limit-descendant-stdout.pid");
        let script = r#"/bin/sleep 30 & printf '%s' "$!" > "$1"; wait"#;
        let started = Instant::now();
        let error = capture_with_limit_and_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                descendant.pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            64,
            Duration::from_secs(2),
        )
        .expect_err("直接子进程等待继承标准输出的后代时必须超时");
        let descendant_pid = std::fs::read_to_string(&descendant.pid_file)
            .expect("后代进程应写出自身 PID")
            .trim()
            .to_owned();

        assert_eq!(error.code, "clipboard_read_failed");
        assert_ne!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        assert!(error.message.contains("超时"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "限长读取未被有界终止：{:?}",
            started.elapsed()
        );
        assert!(
            wait_for_process_exit(&descendant_pid, Duration::from_secs(2)),
            "继承标准输出的后代进程 {descendant_pid} 应已被终止"
        );
    }

    /// 写入大量数据和标准错误时应在截止时间内完成且不丢失数据
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn write_bytes_completes_with_large_stdin_and_stderr() {
        let output_path = temporary_path("write-normal.bin");
        let _ = std::fs::remove_file(&output_path);
        let script = r#"head -c 1048576 /dev/zero >&2; cat > "$1""#;
        let payload = b"lumaclip-write-normal-payload".repeat(40_000);
        write_bytes(
            "sh",
            &[
                "-c",
                script,
                "sh",
                output_path.to_str().expect("临时路径应为 UTF-8"),
            ],
            &payload,
        )
        .expect("大量标准输入和标准错误不应阻塞写入");

        let written = std::fs::read(&output_path).expect("应能读取写入结果");
        let _ = std::fs::remove_file(&output_path);
        assert_eq!(written, payload);
    }

    /// 直接子进程退出后，继承标准输入的挂起后代也应解除写入阻塞并回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(target_os = "macos")]
    #[test]
    fn write_timeout_kills_descendant_holding_stdin_pipe() {
        let descendant = DescendantProcessGuard::new("write-descendant-stdin.pid");
        let script = r#"exec 3<&0; /bin/sleep 30 <&3 & printf '%s' "$!" > "$1"; exit 0"#;
        let payload = b"lumaclip-descendant-stdin".repeat(50_000);
        let started = Instant::now();
        let error = write_bytes_with_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                descendant.pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            &payload,
            Duration::from_secs(2),
        )
        .expect_err("后代继承标准输入并阻塞管道时写入必须超时");
        let descendant_pid = std::fs::read_to_string(&descendant.pid_file)
            .expect("后代进程应写出自身 PID")
            .trim()
            .to_owned();

        assert_eq!(error.code, "clipboard_write_failed");
        assert!(error.message.contains("超时"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "后代持有标准输入时写入未被有界终止：{:?}",
            started.elapsed()
        );
        assert!(
            wait_for_process_exit(&descendant_pid, Duration::from_secs(2)),
            "继承标准输入的后代进程 {descendant_pid} 应已被终止"
        );
    }

    /// 挂起的平台命令应在截止时间后终止回收并返回稳定超时错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn run_timeout_kills_and_reaps_child_and_returns_platform_timeout() {
        let pid_file = temporary_path("run-timeout.pid");
        let _ = std::fs::remove_file(&pid_file);
        let script = r#"printf '%s' "$$" > "$1"; exec /bin/sleep 10"#;
        let started = Instant::now();
        let error = run_with_timeout(
            "sh",
            &[
                "-c",
                script,
                "sh",
                pid_file.to_str().expect("临时路径应为 UTF-8"),
            ],
            Duration::from_secs(2),
        )
        .expect_err("挂起的平台命令必须超时");

        assert_eq!(error.code, "platform_command_timeout");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "超时平台命令未被及时终止：{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("子进程应已写出自身 PID")
            .trim()
            .to_owned();
        let _ = std::fs::remove_file(&pid_file);
        assert!(!process_is_alive(&pid), "超时子进程 {pid} 应已被终止并回收");
    }

    /// 正常平台命令应成功返回且非零退出保持既有错误码
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn run_succeeds_and_preserves_nonzero_exit_error() {
        run("sh", &["-c", "exit 0"]).expect("零退出平台命令应成功");
        let error = run_with_timeout("sh", &["-c", "exit 7"], Duration::from_secs(1))
            .expect_err("非零退出平台命令必须失败");
        assert_eq!(error.code, "platform_command_failed");
    }

    /// 挂起的探活命令应在截止时间后终止回收并返回不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn command_available_timeout_kills_and_reaps_child() {
        use std::os::unix::fs::PermissionsExt;

        let script_path = temporary_path("probe-timeout.sh");
        let pid_file = std::path::PathBuf::from(format!("{}.pid", script_path.to_string_lossy()));
        let ready_file =
            std::path::PathBuf::from(format!("{}.ready", script_path.to_string_lossy()));
        let _ = std::fs::remove_file(&script_path);
        let _ = std::fs::remove_file(&pid_file);
        let _ = std::fs::remove_file(&ready_file);
        std::fs::write(
            &script_path,
            "#!/bin/sh\nif [ ! -f \"$0.ready\" ]; then exit 0; fi\nprintf '%s' \"$$\" > \"$0.pid\"\nexec /bin/sleep 10\n",
        )
        .expect("应能创建探活测试脚本");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("应能设置探活测试脚本执行权限");
        let warmup = Command::new(&script_path)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("应能预热探活测试脚本");
        assert!(warmup.success(), "探活测试脚本预热应成功");
        std::fs::write(&ready_file, b"1").expect("应能启用探活测试脚本挂起模式");
        let started = Instant::now();
        let available = command_available_with_timeout(
            script_path.to_str().expect("临时路径应为 UTF-8"),
            Duration::from_secs(2),
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        let _ = std::fs::remove_file(&ready_file);
        let _ = std::fs::remove_file(&script_path);

        assert!(!available, "挂起的探活命令必须判定为不可用");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "探活命令未被及时终止：{:?}",
            started.elapsed()
        );
        assert!(!pid.trim().is_empty(), "应记录到探活子进程 PID");
        assert!(
            !process_is_alive(pid.trim()),
            "超时探活子进程 {} 应已被终止并回收",
            pid.trim()
        );
    }

    /// 正常探活应接受可启动命令并拒绝不存在的命令
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn command_available_accepts_spawnable_command_and_rejects_missing_one() {
        assert!(command_available("sh"), "系统 shell 应可被探测");
        assert!(
            command_available("false"),
            "可启动但非零退出的命令仍应视为可启动"
        );
        assert!(
            !command_available("lumaclip-command-that-does-not-exist"),
            "不存在的命令必须判定为不可用"
        );
    }

    /// 读取失败应保留非零退出、信号终止和非法 UTF-8 的既有错误契约
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn capture_preserves_nonzero_signal_and_utf8_failure_semantics() {
        let nonzero = capture("sh", &["-c", "exit 9"]).expect_err("非零退出必须失败");
        assert_eq!(nonzero.code, "clipboard_read_failed");

        let signaled = capture("sh", &["-c", "kill -TERM $$"]).expect_err("信号终止必须失败");
        assert_eq!(signaled.code, "clipboard_read_failed");

        let invalid_utf8 = capture_with_limit("sh", &["-c", "printf '\\377'"], 8)
            .expect_err("非法 UTF-8 必须失败");
        assert_eq!(invalid_utf8.code, "clipboard_read_failed");
        assert!(invalid_utf8.message.contains("不是 UTF-8"));
    }

    /// 写入命令非零退出应保持既有写入错误码
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(unix)]
    #[test]
    fn write_bytes_preserves_nonzero_exit_error() {
        let error = write_bytes("sh", &["-c", "cat >/dev/null; exit 3"], b"payload")
            .expect_err("非零退出写入命令必须失败");
        assert_eq!(error.code, "clipboard_write_failed");
    }

    /// 生成测试专用临时文件路径
    ///
    /// @param name 文件名后缀
    /// @return 当前测试进程独占的临时路径
    #[cfg(unix)]
    fn temporary_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "lumaclip-native-command-{}-{name}",
            std::process::id()
        ))
    }

    /// 测试用后代进程清理守卫，避免断言失败时遗留挂起进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[cfg(target_os = "macos")]
    struct DescendantProcessGuard {
        /// 后代进程写入自身 PID 的临时文件
        pid_file: std::path::PathBuf,
    }

    #[cfg(target_os = "macos")]
    impl DescendantProcessGuard {
        /// 创建绑定指定 PID 文件的清理守卫
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        /// @param name 临时文件名后缀
        /// @return 已清理旧 PID 文件的测试守卫
        fn new(name: &str) -> Self {
            let pid_file = temporary_path(name);
            let _ = std::fs::remove_file(&pid_file);
            Self { pid_file }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for DescendantProcessGuard {
        /// 强制终止仍存活的后代进程并删除 PID 文件
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(&self.pid_file) {
                let pid = pid.trim();
                if !pid.is_empty() && process_is_alive(pid) {
                    let _ = Command::new("/bin/kill")
                        .args(["-KILL", pid])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
            let _ = std::fs::remove_file(&self.pid_file);
        }
    }

    /// 在限定时间内等待测试进程退出
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    /// @param pid 目标进程标识
    /// @param timeout 最长等待时间
    /// @return 进程在截止时间前消失时返回 `true`
    #[cfg(target_os = "macos")]
    fn wait_for_process_exit(pid: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !process_is_alive(pid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(COMMAND_POLL_INTERVAL);
        }
    }

    /// 判断指定进程是否仍然存在
    ///
    /// @param pid 目标进程标识
    /// @return 进程仍可被信号探测时返回 `true`
    #[cfg(unix)]
    fn process_is_alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// URI 列表应同时保留文件表示和普通 URI
    #[test]
    fn uri_list_preserves_files_and_plain_uris() {
        let values = parse_uri_list(
            "# comment\r\nfile:///tmp/Release%20Notes.pdf\r\nhttps://example.com/path\r\n",
        );

        assert_eq!(
            values,
            vec![
                ClipboardRepresentation::File {
                    name: "Release Notes.pdf".into(),
                    mime_type: Some("application/pdf".into()),
                    uri: "file:///tmp/Release%20Notes.pdf".into(),
                },
                ClipboardRepresentation::Uri {
                    uri: "https://example.com/path".into(),
                },
            ]
        );
    }

    /// 预算内解析 URI 必须在派生字符串分配前计费并失败关闭
    #[test]
    fn uri_list_budget_rejects_derived_allocations_before_exhausting_limit() {
        let uri = "file:///tmp/Release%20Notes.pdf";
        let name = "Release Notes.pdf";
        let mime = "application/pdf";
        let expected = uri.len() + name.len() + mime.len();
        let mut used = 0usize;
        let values = parse_uri_list_with_budget(uri, |bytes| {
            used += bytes;
            used <= expected
        })
        .expect("精确预算应允许 URI 表示物化");
        assert_eq!(used, expected);
        assert_eq!(
            values,
            vec![ClipboardRepresentation::File {
                name: name.into(),
                mime_type: Some(mime.into()),
                uri: uri.into(),
            }]
        );

        let mut attempted = 0usize;
        let denied = parse_uri_list_with_budget(uri, |bytes| {
            attempted += bytes;
            attempted < expected
        });
        assert!(denied.is_none(), "派生名称或 MIME 超预算时必须失败关闭");
    }

    /// 含反斜杠的 URI 规范化必须按规范化后长度在分配前计费
    #[test]
    fn uri_list_budget_charges_backslash_normalization() {
        let raw = "file:///tmp/back\\slash.txt";
        let normalized = "file:///tmp/back/slash.txt";
        let expected = normalized.len() + "slash.txt".len() + "text/plain".len();
        let mut used = 0usize;
        let values = parse_uri_list_with_budget(raw, |bytes| {
            used += bytes;
            used <= expected
        })
        .expect("精确预算应允许 URI 规范化");
        assert_eq!(used, expected);
        assert_eq!(
            values,
            vec![ClipboardRepresentation::File {
                name: "slash.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: normalized.into(),
            }]
        );

        let mut attempted = 0usize;
        assert!(
            parse_uri_list_with_budget(raw, |bytes| {
                attempted += bytes;
                attempted < expected
            })
            .is_none(),
            "规范化字符串超预算时必须在分配前失败关闭"
        );
    }

    /// 无需规范化的单行 owned URI 应直接复用原字符串，不再计费整份 URI 副本
    #[test]
    fn owned_uri_fast_path_does_not_charge_uri_copy() {
        let uri = "file:///tmp/Release%20Notes.pdf".to_owned();
        let expected = "Release Notes.pdf".len() + "application/pdf".len();
        let mut used = 0usize;
        let values = parse_uri_list_owned_with_budget(uri.clone(), |bytes| {
            used += bytes;
            used <= expected
        })
        .expect("无需规范化时不应再计费整份 URI 副本");
        assert_eq!(used, expected);
        assert_eq!(
            values,
            vec![ClipboardRepresentation::File {
                name: "Release Notes.pdf".into(),
                mime_type: Some("application/pdf".into()),
                uri,
            }]
        );
    }

    /// UTF-8 lossy 长度必须与替换字符展开后的真实字节数一致
    #[test]
    fn utf8_lossy_len_matches_replacement_expansion() {
        assert_eq!(utf8_lossy_len("中文".as_bytes()), 6);
        assert_eq!(utf8_lossy_len(&[0xFF, 0xFF]), 6);
        assert_eq!(utf8_lossy_len(&[b'a', 0xFF, b'b']), 5);
        assert_eq!(utf8_lossy_len(&[0xE4, 0xB8]), 3);
        assert_eq!(utf8_lossy_len(&[]), 0);
    }

    /// 扩展名匹配应忽略 ASCII 大小写且不改变既有 MIME 映射
    #[test]
    fn mime_type_lookup_ignores_ascii_case() {
        assert_eq!(mime_type_for_name("REPORT.PDF"), Some("application/pdf"));
        assert_eq!(mime_type_for_name("photo.JPEG"), Some("image/jpeg"));
        assert_eq!(
            mime_type_for_name("archive.Tar.GZ"),
            Some("application/octet-stream")
        );
        assert_eq!(mime_type_for_name("no-extension"), None);
    }

    /// Windows 路径列表应生成文件名、类型和可持久化 URI
    #[test]
    fn windows_path_list_becomes_file_representations() {
        let values = parse_path_list("C:\\Users\\wei\\notes.txt\r\nD:\\image.png\r\n");

        assert_eq!(values.len(), 2);
        assert!(matches!(
            &values[0],
            ClipboardRepresentation::File {
                name,
                mime_type: Some(mime_type),
                uri,
            } if name == "notes.txt" && mime_type == "text/plain" && uri.ends_with("/Users/wei/notes.txt")
        ));
        assert!(matches!(
            &values[1],
            ClipboardRepresentation::File {
                name,
                mime_type: Some(mime_type),
                ..
            } if name == "image.png" && mime_type == "image/png"
        ));
    }

    /// Windows 路径列表应在分配前按文件名、MIME 与 URI 的精确长度共享计费
    #[test]
    fn windows_path_list_budget_charges_name_mime_and_uri_before_allocation() {
        let path = "C:\\a.txt";
        let mut used = 0usize;
        let values = parse_path_list_with_budget(path, |bytes| {
            used += bytes;
            used <= 31
        })
        .expect("精确内容预算应允许派生文件表示");

        assert_eq!(used, 31);
        assert!(matches!(
            values.as_slice(),
            [ClipboardRepresentation::File { name, uri, .. }]
                if name == "a.txt" && uri == "file:///C:/a.txt"
        ));

        let mut attempted = 0usize;
        assert!(
            parse_path_list_with_budget(path, |bytes| {
                attempted += bytes;
                attempted < 31
            })
            .is_none(),
            "派生名称或 URI 超预算时必须失败关闭"
        );
    }

    /// Windows 路径 URI 的预算长度必须与实际编码结果完全一致
    #[test]
    fn windows_path_uri_length_matches_encoded_result() {
        for path in [
            "C:\\a b%#?.txt",
            "\\\\server\\share\\report.txt",
            "/tmp/line\nbreak.txt",
        ] {
            assert_eq!(
                path_to_file_uri(path).len(),
                path_to_file_uri_len(path),
                "path={path:?}"
            );
        }
    }

    /// macOS 旧式路径转换必须保留换行、首尾空格和合法反斜杠
    #[test]
    fn macos_legacy_paths_preserve_filename_characters_in_name_and_uri() {
        let cases = [
            (
                "/tmp/line\nbreak.txt",
                "line\nbreak.txt",
                "file:///tmp/line%0Abreak.txt",
            ),
            (
                "/tmp/ leading.txt",
                " leading.txt",
                "file:///tmp/%20leading.txt",
            ),
            (
                "/tmp/trailing.txt ",
                "trailing.txt ",
                "file:///tmp/trailing.txt%20",
            ),
            (
                "/tmp/back\\slash.txt",
                "back\\slash.txt",
                "file:///tmp/back%5Cslash.txt",
            ),
        ];

        for (path, expected_name, expected_uri) in cases {
            assert_eq!(macos_legacy_file_name(path), expected_name);
            let uri = macos_legacy_file_uri(path);
            assert_eq!(uri, expected_uri);
            assert_eq!(uri.len(), macos_legacy_file_uri_len(path));
        }
    }

    /// macOS 与 Linux 的合法反斜杠文件名不得被 file URI 名称提取误当作分隔符
    #[cfg(not(windows))]
    #[test]
    fn file_uri_name_preserves_encoded_backslash_on_unix() {
        let parsed =
            parse_uri_list_owned_with_budget("file:///tmp/back%5Cslash.txt".to_owned(), |_| true)
                .expect("反斜杠文件名应位于预算内");
        assert!(matches!(
            parsed.as_slice(),
            [ClipboardRepresentation::File { name, .. }] if name == "back\\slash.txt"
        ));
    }

    /// 写回 URI 列表应保留文件和普通 URI 的顺序
    #[test]
    fn representations_serialize_to_uri_list() {
        let values = ClipboardRepresentations::new([
            ClipboardRepresentation::File {
                name: "a.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/a.txt".into(),
            },
            ClipboardRepresentation::Uri {
                uri: "https://example.com".into(),
            },
        ]);

        assert_eq!(
            uri_list_from_representations(&values).as_deref(),
            Some("file:///tmp/a.txt\r\nhttps://example.com\r\n")
        );
    }

    /// 平台敏感标记识别不应依赖大小写
    #[test]
    fn sensitive_marker_matching_is_case_insensitive() {
        assert!(has_sensitive_pasteboard_marker(
            "public.utf8-plain-text org.nspasteboard.ConcealedType"
        ));
        assert!(has_sensitive_pasteboard_marker(
            "ExcludeClipboardContentFromMonitorProcessing"
        ));
        assert!(!has_sensitive_pasteboard_marker("text/plain text/html"));
        assert!(!has_sensitive_pasteboard_marker(
            "public.utf8-plain-text org.nspasteboard.canIncludeInClipboardHistory"
        ));
    }

    /// CanIncludeInClipboardHistory 只接受明确允许值，异常整数与未知编码必须保守排除
    #[test]
    fn can_include_in_clipboard_history_value_controls_sensitive_state() {
        assert_eq!(pasteboard_history_allowed(b"1"), Some(true));
        assert_eq!(pasteboard_history_allowed(b"0"), Some(false));
        assert_eq!(pasteboard_history_allowed(b"true"), Some(true));
        assert_eq!(pasteboard_history_allowed(b"false"), Some(false));
        assert_eq!(pasteboard_history_allowed(b"yes"), Some(true));
        assert_eq!(pasteboard_history_allowed(b"no"), Some(false));
        assert_eq!(pasteboard_history_allowed(b"on"), Some(true));
        assert_eq!(pasteboard_history_allowed(b"off"), Some(false));
        assert_eq!(pasteboard_history_allowed(b" TRUE "), Some(true));
        assert_eq!(pasteboard_history_allowed(b"Off\0"), Some(false));
        assert_eq!(pasteboard_history_allowed(&[1]), Some(true));
        assert_eq!(pasteboard_history_allowed(&[0]), Some(false));
        assert_eq!(pasteboard_history_allowed(&[2]), None);
        assert_eq!(pasteboard_history_allowed(&[0x32]), None);
        assert_eq!(pasteboard_history_allowed(&[1, 0, 0, 0]), Some(true));
        assert_eq!(pasteboard_history_allowed(&[0, 0, 0, 0]), Some(false));
        assert_eq!(pasteboard_history_allowed(&[2, 0, 0, 0]), None);
        assert_eq!(pasteboard_history_allowed(&[0, 1, 0, 0]), None);
        assert_eq!(pasteboard_history_allowed(&[0xff, 0xff, 0xff, 0xff]), None);
        assert_eq!(pasteboard_history_allowed(&[0, 0, 0, 1]), None);
        assert_eq!(
            pasteboard_history_allowed(&[1, 0, 0, 0, 0, 0, 0, 0]),
            Some(true)
        );
        assert_eq!(
            pasteboard_history_allowed(&[0, 0, 0, 0, 0, 0, 0, 0]),
            Some(false)
        );
        assert_eq!(pasteboard_history_allowed(&[2, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(
            pasteboard_history_allowed(&[b'0', 0]),
            Some(false),
            "UTF-16LE 的 0 不得被误读为整数"
        );
        assert_eq!(pasteboard_history_allowed(&[b'1', 0]), Some(true));
        assert_eq!(pasteboard_history_allowed(&[0, b'0']), Some(false));
        assert_eq!(pasteboard_history_allowed(&[0, b'1']), Some(true));
        assert_eq!(pasteboard_history_allowed(b""), None);
        assert_eq!(pasteboard_history_allowed(b"bplist00"), None);
    }

    /// 密码管理器提示取值仅在明确公开时才视为普通内容
    #[test]
    fn password_manager_hint_values_fail_closed() {
        assert_eq!(sensitive_state_from_hint("public"), SensitiveState::Normal);
        assert_eq!(
            sensitive_state_from_hint(" normal "),
            SensitiveState::Normal
        );
        assert_eq!(
            sensitive_state_from_hint("secret"),
            SensitiveState::Excluded
        );
        assert_eq!(
            sensitive_state_from_hint("secret\0"),
            SensitiveState::Excluded
        );
        assert_eq!(
            sensitive_state_from_hint("password"),
            SensitiveState::Excluded
        );
        assert_eq!(
            sensitive_state_from_hint("exclude"),
            SensitiveState::Excluded
        );
        assert_eq!(sensitive_state_from_hint(""), SensitiveState::Excluded);
        assert_eq!(
            sensitive_state_from_hint("mystery"),
            SensitiveState::Excluded
        );
    }

    /// 目标未声明时返回普通内容，声明后读取失败或异常必须保守排除
    #[test]
    fn password_manager_hint_target_declaration_controls_state() {
        let read_called = std::cell::Cell::new(false);
        let state = password_manager_hint_state(
            || Ok("TARGETS\ntext/plain\ntext/html".to_owned()),
            || {
                read_called.set(true);
                Err(PortError::new("clipboard_read_failed", "无法读取提示"))
            },
        );
        assert_eq!(state, SensitiveState::Normal);
        assert!(!read_called.get());

        for hint in ["public", "normal"] {
            let state = password_manager_hint_state(
                || Ok("text/plain\nx-kde-passwordManagerHint".to_owned()),
                || Ok(hint.to_owned()),
            );
            assert_eq!(state, SensitiveState::Normal, "hint={hint}");
        }
        for hint in ["secret", "password", "exclude", "", "unexpected"] {
            let state = password_manager_hint_state(
                || Ok("text/plain\nX-KDE-PASSWORDMANAGERHINT".to_owned()),
                || Ok(hint.to_owned()),
            );
            assert_eq!(state, SensitiveState::Excluded, "hint={hint}");
        }
        assert_eq!(
            password_manager_hint_state(
                || Ok("x-kde-passwordManagerHint".to_owned()),
                || Err(PortError::new("clipboard_read_failed", "读取失败")),
            ),
            SensitiveState::Excluded
        );
        assert_eq!(
            password_manager_hint_state(
                || Err(PortError::new("clipboard_read_failed", "列出类型失败")),
                || Err(PortError::new("clipboard_read_failed", "读取提示失败")),
            ),
            SensitiveState::Excluded
        );
        assert_eq!(
            password_manager_hint_state(
                || Err(PortError::new("clipboard_read_failed", "列出类型失败")),
                || Ok("secret".to_owned()),
            ),
            SensitiveState::Excluded
        );
        assert_eq!(
            password_manager_hint_state(
                || Err(PortError::new("clipboard_read_failed", "列出类型失败")),
                || Ok("public".to_owned()),
            ),
            SensitiveState::Normal
        );
        assert_eq!(
            password_manager_hint_state(
                || Ok(String::new()),
                || Err(PortError::new("clipboard_read_failed", "读取提示失败")),
            ),
            SensitiveState::Excluded
        );
    }

    /// 已读取的目标类型与提示读取闭包应使用同一失败关闭规则
    #[test]
    fn password_manager_hint_state_from_targets_fails_closed() {
        assert_eq!(
            password_manager_hint_state_from_targets(
                Ok("TARGETS\ntext/plain".to_owned()),
                || panic!("未声明提示时不应读取提示值"),
            ),
            SensitiveState::Normal
        );
        assert_eq!(
            password_manager_hint_state_from_targets(
                Ok("TARGETS\nx-kde-passwordManagerHint".to_owned()),
                || Ok("public".to_owned()),
            ),
            SensitiveState::Normal
        );
        assert_eq!(
            password_manager_hint_state_from_targets(
                Ok("TARGETS\nx-kde-passwordManagerHint".to_owned()),
                || Err(PortError::new("clipboard_read_failed", "提示不可读")),
            ),
            SensitiveState::Excluded
        );
        assert_eq!(
            password_manager_hint_state_from_targets(
                Err(PortError::new("clipboard_read_failed", "目标列表不可读")),
                || Ok("secret".to_owned()),
            ),
            SensitiveState::Excluded
        );
    }

    /// 平台二进制传输字段应可无损往返并拒绝损坏数据
    #[test]
    fn transport_base64_round_trips() {
        let encoded = encode_transport_bytes(&[0, 1, 2, 255]);
        assert_eq!(decode_transport_bytes(&encoded), Some(vec![0, 1, 2, 255]));
        assert_eq!(decode_transport_bytes("not base64!"), None);
    }

    /// Base64 线长与原始字节长度必须在补齐边界上精确对应
    #[test]
    fn transport_length_helpers_match_standard_base64_boundaries() {
        for (raw_len, encoded_len) in [(0, 0), (1, 4), (2, 4), (3, 4), (4, 8), (16, 24)] {
            let encoded = encode_transport_bytes(&vec![0; raw_len]);
            assert_eq!(encoded.len(), encoded_len);
            assert_eq!(encoded_transport_len(raw_len), encoded_len);
            assert_eq!(decoded_transport_len(&encoded), Some(raw_len));
        }

        assert_eq!(decoded_transport_len("YQ=="), Some(1));
        assert_eq!(decoded_transport_len("YWI="), Some(2));
        assert_eq!(decoded_transport_len("YWJj"), Some(3));
        assert_eq!(decoded_transport_len(""), Some(0));
        assert_eq!(decoded_transport_len("YQ="), None);
        assert_eq!(decoded_transport_len("===="), None);
        assert_eq!(decoded_transport_len("not base64!"), None);
    }

    /// file URI 应还原为可用于本地文件列表路径
    #[test]
    fn file_uri_decodes_local_path() {
        let path = local_path_from_file_uri("file:///tmp/Release%20Notes.pdf").unwrap();
        assert!(
            path.ends_with("tmp/Release Notes.pdf") || path.ends_with("tmp\\Release Notes.pdf")
        );
    }

    /// 丰富格式被拒绝后应写出纯文本，并保留调用顺序
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Default)]
    struct FakeWriter {
        calls: Vec<String>,
    }

    /// 丰富格式写入被拒绝后应回退到纯文本表示
    #[test]
    fn rich_write_falls_back_to_plain_text() {
        let values = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("manual fallback".into()),
            ClipboardRepresentation::Html("<p>rich</p>".into()),
        ]);
        let mut writer = FakeWriter::default();

        let result = write_with_plain_fallback(
            &mut writer,
            &values,
            |writer| {
                writer.calls.push("html".into());
                Err(PortError::new("rich_rejected", "unsupported"))
            },
            |writer, text| {
                writer.calls.push(format!("plain:{text}"));
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert_eq!(writer.calls, ["html", "plain:manual fallback"]);
    }

    /// 没有纯文本但丰富写入成功时不应触发额外降级
    #[test]
    fn rich_write_success_does_not_write_fallback() {
        let values = ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        }]);
        let mut writer = FakeWriter::default();

        write_with_plain_fallback(
            &mut writer,
            &values,
            |writer| {
                writer.calls.push("png".into());
                Ok(())
            },
            |writer, text| {
                writer.calls.push(format!("plain:{text}"));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(writer.calls, ["png"]);
    }

    /// 纯图片条目缺少文本语义时不应把类型摘要伪装成纯文本降级
    #[test]
    fn plain_fallback_skips_image_only_representations() {
        let images = ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        }]);
        assert!(plain_fallback_text(&images).is_none());

        let html_only = ClipboardRepresentations::new([ClipboardRepresentation::Html(
            "<b>rich fallback</b>".into(),
        )]);
        assert_eq!(
            plain_fallback_text(&html_only).as_deref(),
            Some("rich fallback")
        );
    }
}
