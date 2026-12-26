//! 常驻入口诊断输出脱敏回归测试
//!
//! 通过真实运行 `lumaclip` 二进制验证 stdin 未知命令与平台错误不会把
//! 路径或剪贴板正文写入 stdout/stderr
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP_DIR: AtomicUsize = AtomicUsize::new(0);

/// 创建本次测试独占的历史文件路径
///
/// @return 临时历史文件路径
fn temporary_history_path() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!(
            "lumaclip-shell-log-privacy-{}-{nonce}-{sequence}",
            std::process::id(),
        ))
        .join("history")
}

/// 使用指定历史路径运行 `lumaclip` 并收集 stdout 与 stderr
///
/// @param history_path 隔离历史文件路径
/// @param stdin_input 写入 stdin 的命令文本
/// @return 进程标准输出与标准错误
fn run_shell(history_path: &Path, stdin_input: &str) -> (String, String) {
    if let Some(parent) = history_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_lumaclip"))
        .env("LUMACLIP_HISTORY", history_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 lumaclip 二进制失败");
    child
        .stdin
        .take()
        .expect("stdin 管道不可用")
        .write_all(stdin_input.as_bytes())
        .expect("写入 stdin 失败");
    let output = child.wait_with_output().expect("等待 lumaclip 退出失败");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(parent) = history_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    (stdout.into_owned(), stderr.into_owned())
}

/// 验证未知 stdin 命令和平台错误不会把敏感路径或正文写入进程输出
#[test]
fn binary_logs_redact_unknown_stdin_and_platform_errors() {
    let history_path = temporary_history_path();
    let secret_input = "/Users/secret/private/clip.txt clipboard-secret-body";
    let (stdout, stderr) = run_shell(
        &history_path,
        &format!("unknown-command {secret_input}\nquit\n"),
    );

    assert!(stdout.is_empty(), "未知命令与普通运行不应写入 stdout");
    assert!(
        stderr.contains("unknown_command"),
        "stderr 缺少稳定错误码：{stderr}"
    );
    assert!(
        !stderr.contains("/Users/secret"),
        "stderr 泄露路径：{stderr}"
    );
    assert!(
        !stderr.contains("clipboard-secret-body"),
        "stderr 泄露正文：{stderr}"
    );
    if cfg!(target_os = "macos") {
        assert!(
            !stderr.contains("NSPasteboard"),
            "stderr 泄露原始平台错误：{stderr}"
        );
    }
}

/// 验证损坏历史触发恢复提示时不会把路径或正文写入进程输出
#[test]
fn binary_logs_redact_corrupt_history_recovery_notice() {
    let history_path = temporary_history_path();
    if let Some(parent) = history_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let secret_body = "clipboard-secret-body";
    let secret_path = "/Users/secret/private/notes.txt";
    std::fs::write(
        &history_path,
        format!("not|a|valid|history|{secret_body}|{secret_path}"),
    )
    .unwrap();

    let (stdout, stderr) = run_shell(&history_path, "quit\n");

    assert!(stdout.is_empty(), "损坏历史恢复不应写入 stdout");
    assert!(
        stderr.contains("history_decode_failed"),
        "stderr 缺少历史恢复错误码：{stderr}"
    );
    assert!(
        !stderr.contains("/Users/secret"),
        "stderr 泄露路径：{stderr}"
    );
    assert!(
        !stderr.contains("clipboard-secret-body"),
        "stderr 泄露正文：{stderr}"
    );
}
