//! 通过系统命令接入剪切板的轻量平台边界
//!
//! 该模块只负责调用目标平台已经提供的命令行工具，核心服务仍通过各平台 trait 接收快照。

use crate::PortError;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// 执行命令并读取标准输出
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @return 去除命令行额外换行后的 UTF-8 输出
/// @throws PortError 程序不存在、退出失败或输出不是 UTF-8 时返回
pub(crate) fn capture(program: &str, args: &[&str]) -> Result<String, PortError> {
    let bytes = capture_bytes(program, args)?;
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
/// @throws PortError 程序不存在或退出失败时返回
pub(crate) fn capture_bytes(program: &str, args: &[&str]) -> Result<Vec<u8>, PortError> {
    let output = Command::new(program).args(args).output().map_err(|error| {
        PortError::new(
            "clipboard_read_failed",
            format!("无法执行剪切板读取程序 {program}: {error}"),
        )
    })?;
    if !output.status.success() {
        return Err(PortError::new(
            "clipboard_read_failed",
            format!("剪切板读取程序 {program} 返回失败状态"),
        ));
    }
    Ok(output.stdout)
}

/// 向命令的标准输入写入剪切板文本
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param text 要写入的文本
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 程序不存在、输入写入失败或退出失败时返回
pub(crate) fn write(program: &str, args: &[&str], text: &str) -> Result<(), PortError> {
    write_bytes(program, args, text.as_bytes())
}

/// 向命令的标准输入写入原始剪切板数据
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @param bytes 要写入的原始数据
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 程序不存在、输入写入失败或退出失败时返回
pub(crate) fn write_bytes(program: &str, args: &[&str], bytes: &[u8]) -> Result<(), PortError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            PortError::new(
                "clipboard_write_failed",
                format!("无法执行剪切板写入程序 {program}: {error}"),
            )
        })?;
    if let Some(stdin) = child.stdin.as_mut() {
        std::io::Write::write_all(stdin, bytes).map_err(|error| {
            PortError::new(
                "clipboard_write_failed",
                format!("向剪切板写入程序 {program} 发送数据失败: {error}"),
            )
        })?;
    }
    let output = child.wait_with_output().map_err(|error| {
        PortError::new(
            "clipboard_write_failed",
            format!("等待剪切板写入程序 {program} 失败: {error}"),
        )
    })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(PortError::new(
            "clipboard_write_failed",
            format!("剪切板写入程序 {program} 返回失败状态"),
        ))
    }
}

/// 执行不需要输出的平台命令
///
/// @param program 要执行的程序名
/// @param args 传给程序的参数
/// @return 命令成功时返回 `Ok(())`
/// @throws PortError 程序不存在或退出失败时返回
pub(crate) fn run(program: &str, args: &[&str]) -> Result<(), PortError> {
    let status = Command::new(program).args(args).status().map_err(|error| {
        PortError::new(
            "platform_command_failed",
            format!("无法执行平台命令 {program}: {error}"),
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(PortError::new(
            "platform_command_failed",
            format!("平台命令 {program} 返回失败状态"),
        ))
    }
}

/// 判断系统是否能启动指定的命令
///
/// @param program 要探测的程序名
/// @return 程序可以启动时返回 `true`
pub(crate) fn command_available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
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

/// 返回系统当前的 Unix 毫秒时间戳
///
/// @return 当前时间戳，系统时钟异常时返回零
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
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
}
