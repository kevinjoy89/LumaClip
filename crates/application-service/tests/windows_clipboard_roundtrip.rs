#![cfg(windows)]

//! Windows 真实剪切板监听与写回的跨进程可见性回归
//!
//! 该测试通过生产 PowerShell 适配器监听系统剪切板变化，使用真实 `ApplicationService`
//! 与 `PersistentHistory` 临时库完成采集和写回，再由独立 PowerShell 进程读回剪切板文本
//! 真实平台用例默认标记为 ignored，使用 `--ignored` 显式运行时必须处于能访问系统剪切板
//! 的 Windows 会话；测试开始前会尽力保存原纯文本，结束后恢复原内容或清空剪切板
//!
//! @author LumaClip Contributors
//! @since 2026-12-26

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use clipboard_domain::{
    ErrorCode, PasteMode, PinnedFilter, SearchQuery, SensitiveState, UiCommand, UiEvent,
};
use lumaclip_application::fakes::{FakeAutoPaste, FakeForeground};
use lumaclip_application::history::PersistentHistory;
use lumaclip_application::windows::native::WindowsCommandClipboard;
use lumaclip_application::windows::{WindowsTextCapture, WindowsTextClipboardAdapter};
use lumaclip_application::{
    ApplicationService, HistoryPort, PlatformCapabilities, PortError, StaticCapabilities,
};
use std::fs;
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 创建不弹出新控制台窗口的进程标志
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 生产剪切板调用遇到瞬时占用时的最大重试次数
const PRODUCTION_RETRY_ATTEMPTS: usize = 5;

/// 生产剪切板调用重试之间的等待时间
const PRODUCTION_RETRY_DELAY: Duration = Duration::from_millis(150);

/// 通过标准输入接收 UTF-8 文本的 Base64 负载并写入 Windows 剪切板
const SET_CLIPBOARD_TEXT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms
$payload = [Console]::In.ReadToEnd().Trim()
$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($payload))
$data = New-Object Windows.Forms.DataObject
$data.SetData([Windows.Forms.DataFormats]::UnicodeText, $text)
for ($attempt = 0; $attempt -lt 25; $attempt++) {
    try {
        [Windows.Forms.Clipboard]::SetDataObject($data, $true)
        exit 0
    } catch [System.Runtime.InteropServices.ExternalException] {
        Start-Sleep -Milliseconds 100
    }
}
throw 'clipboard busy'
"#;

/// 读取 Windows 剪切板 Unicode 文本并通过 Base64 输出
const READ_CLIPBOARD_TEXT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms
function Read-ClipboardUnicodeText($data) {
    $value = $data.GetData([Windows.Forms.DataFormats]::UnicodeText)
    if ($null -eq $value) { return $null }
    if ($value -is [IO.Stream]) {
        $value.Position = 0
        $reader = New-Object IO.StreamReader($value, [Text.Encoding]::UTF8, $true, 1024, $true)
        try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
    }
    return [string]$value
}
$completed = $false
$text = $null
for ($attempt = 0; $attempt -lt 25; $attempt++) {
    try {
        $data = [Windows.Forms.Clipboard]::GetDataObject()
        if ($null -ne $data -and $data.GetDataPresent([Windows.Forms.DataFormats]::UnicodeText)) {
            $text = Read-ClipboardUnicodeText $data
        }
        $completed = $true
        break
    } catch [System.Runtime.InteropServices.ExternalException] {
        Start-Sleep -Milliseconds 100
    }
}
if (-not $completed) { throw 'clipboard busy' }
if ($null -eq $text) {
    [Console]::Out.Write('NONE')
} else {
    $bytes = [Text.Encoding]::UTF8.GetBytes([string]$text)
    [Console]::Out.Write('TEXT=' + [Convert]::ToBase64String($bytes))
}
"#;

/// 清空 Windows 剪切板
const CLEAR_CLIPBOARD_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms
for ($attempt = 0; $attempt -lt 25; $attempt++) {
    try {
        [Windows.Forms.Clipboard]::Clear()
        exit 0
    } catch [System.Runtime.InteropServices.ExternalException] {
        Start-Sleep -Milliseconds 100
    }
}
throw 'clipboard busy'
"#;

/// 持有测试开始前剪切板纯文本并在结束后恢复的守卫
///
/// @author LumaClip Contributors
/// @since 2026-12-26
struct ClipboardRestoreGuard {
    /// 测试开始前剪切板中的 Unicode 文本，没有文本时为 `None`
    original: Option<String>,
    /// 是否已经完成显式恢复
    restored: bool,
}

impl ClipboardRestoreGuard {
    /// 创建剪切板恢复守卫
    ///
    /// @param original 测试开始前剪切板中的 Unicode 文本
    /// @return 负责恢复剪切板内容的守卫
    fn new(original: Option<String>) -> Self {
        Self {
            original,
            restored: false,
        }
    }

    /// 恢复测试开始前的剪切板内容
    ///
    /// 原内容包含纯文本时写回原文本，原本没有纯文本时清空剪切板
    ///
    /// @return 恢复成功时返回 `Ok(())`
    /// @throws String 独立 PowerShell 恢复失败时返回错误说明
    fn restore(&mut self) -> Result<(), String> {
        if self.restored {
            return Ok(());
        }
        match self.original.as_deref() {
            Some(text) => set_clipboard_text_via_process(text)?,
            None => clear_clipboard_via_process()?,
        }
        self.restored = true;
        Ok(())
    }
}

impl Drop for ClipboardRestoreGuard {
    /// 测试结束时尽力恢复原剪切板，避免异常退出路径残留测试文本
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

/// 当前测试独占的临时历史目录守卫
///
/// @author LumaClip Contributors
/// @since 2026-12-26
struct TempHistoryDir {
    /// 临时历史目录路径
    path: PathBuf,
}

impl TempHistoryDir {
    /// 创建当前测试独占的临时历史目录
    ///
    /// @param label 测试场景标签
    /// @return 用于保存临时持久历史的目录守卫
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("lumaclip-{label}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&path).expect("创建临时历史目录失败");
        Self { path }
    }

    /// 返回临时历史目录路径
    ///
    /// @return 临时历史目录路径
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHistoryDir {
    /// 测试结束时删除临时历史目录及其中全部持久化文件
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 真实 Windows 剪切板监听、历史采集、写回与回环去重闭环
///
/// 测试从独立进程模拟普通文本复制，验证生产监听路径把文本写入本地持久历史，
/// 选择条目后由另一独立进程读回系统剪切板文本，并确认自身写回只被抑制一次
#[test]
#[ignore = "需要真实 Windows 剪贴板会话"]
fn windows_real_clipboard_roundtrip() {
    let original = read_clipboard_text_via_process().expect("读取测试前的 Windows 剪切板文本失败");
    let mut clipboard_restore = ClipboardRestoreGuard::new(original);
    let temp_dir = TempHistoryDir::new("windows-clipboard-roundtrip");
    let history_path = temp_dir.path().join("history.db");

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let marker_token = format!("lumaclipwindowsroundtrip{}{unique}", std::process::id());
    let marker = format!("{marker_token} 文本闭环验证");
    let baseline = format!("lumaclip-windows-baseline-{}-{unique}", std::process::id());

    // 先写入安全基线并让生产监听消费，避免宿主机原有剪切板内容进入测试历史
    set_clipboard_text_via_process(&baseline).expect("独立进程写入基线文本失败");
    let mut capture = WindowsTextCapture::new(WindowsCommandClipboard);
    let baseline_observation = capture
        .next_observation()
        .expect("生产监听路径读取基线剪切板失败")
        .expect("生产监听路径应观察到基线文本");
    assert_eq!(
        baseline_observation.plain_text(),
        baseline.as_str(),
        "生产监听路径读到的基线文本不一致"
    );
    assert!(
        capture.last_sequence().is_some(),
        "生产监听路径消费基线后应记录系统剪切板变化序号"
    );

    let history = PersistentHistory::open(&history_path).expect("打开临时持久历史失败");
    let mut service = ApplicationService::new(
        history,
        WindowsTextClipboardAdapter::new(WindowsCommandClipboard),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        StaticCapabilities::new(PlatformCapabilities::available()),
    );
    // 禁用自动粘贴，避免在 CI 会话中向前台窗口注入按键
    let _ = service.set_auto_paste_enabled(false);

    // 由独立进程写入普通文本，验证生产监听路径检测变化并写入真实持久历史
    set_clipboard_text_via_process(&marker).expect("独立进程写入普通文本失败");
    let events =
        poll_capture_with_retry(&mut capture, &mut service).expect("生产监听路径轮询剪切板失败");
    let record = match events.as_slice() {
        [UiEvent::ClipboardAdded(record)] => record.clone(),
        other => panic!("预期普通文本复制产生新增历史事件，实际为 {other:?}"),
    };
    assert_eq!(
        record.plain_text.as_deref(),
        Some(marker.as_str()),
        "进入本地历史的纯文本应与独立进程写入内容一致"
    );
    assert_eq!(
        record.sensitive,
        SensitiveState::Normal,
        "普通文本不应被标记为敏感内容"
    );
    let page = service
        .history_service()
        .search(&marker_search_query(&marker_token))
        .expect("搜索真实持久历史失败");
    assert_eq!(page.total, 1, "普通文本复制后应能在持久历史中检索到");
    assert_eq!(page.items[0].id, record.id);

    // 选择条目写回后，由独立 PowerShell 进程读取系统剪切板文本
    let select_events = select_record_with_retry(&mut service, record.id);
    assert!(
        select_events.iter().any(
            |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
        ),
        "选择条目应完成系统剪切板写回，实际事件为 {select_events:?}"
    );
    let written = read_clipboard_text_via_process().expect("独立进程读取写回后的剪切板文本失败");
    assert_eq!(
        written.as_deref(),
        Some(marker.as_str()),
        "独立进程从系统剪切板读取的文本应与选中条目一致"
    );

    // 生产监听再次读取自身写回，应用服务应消费一次抑制且不产生重复历史
    let loop_events =
        poll_capture_with_retry(&mut capture, &mut service).expect("生产监听读取自身写回失败");
    assert!(
        loop_events.is_empty(),
        "LumaClip 自身写回不应形成重复采集回环，实际事件为 {loop_events:?}"
    );
    let page = service
        .history_service()
        .search(&marker_search_query(&marker_token))
        .expect("回环检查后搜索真实持久历史失败");
    assert_eq!(page.total, 1, "抑制自身写回后历史条数应保持不变");

    // 外部再次复制同一文本时应恢复真实采集，证明写回抑制只生效一次
    set_clipboard_text_via_process(&marker).expect("独立进程再次写入相同文本失败");
    let refresh_events =
        poll_capture_with_retry(&mut capture, &mut service).expect("生产监听读取外部再次复制失败");
    assert!(
        refresh_events.iter().any(
            |event| matches!(event, UiEvent::ClipboardUpdated(updated) if updated.id == record.id)
        ),
        "外部再次复制应更新已有条目，实际事件为 {refresh_events:?}"
    );

    drop(service);
    let mut reopened = PersistentHistory::open(&history_path).expect("重新打开临时持久历史失败");
    let page = reopened
        .search(&marker_search_query(&marker_token))
        .expect("重开持久历史后搜索失败");
    assert_eq!(page.total, 1, "重新打开历史后普通文本条目应仍然存在");
    assert_eq!(
        page.items[0].plain_text.as_deref(),
        Some(marker.as_str()),
        "重新打开历史后条目正文应与复制内容一致"
    );
    drop(reopened);

    clipboard_restore
        .restore()
        .expect("恢复测试前的 Windows 剪切板内容失败");
}

/// 构造按唯一 ASCII 标记检索持久历史的查询
///
/// @param marker_token 测试写入文本中的唯一标记
/// @return 搜索全部匹配条目的查询
fn marker_search_query(marker_token: &str) -> SearchQuery {
    SearchQuery {
        text: marker_token.to_owned(),
        offset: 0,
        limit: 10,
        kind: None,
        pinned_filter: PinnedFilter::All,
    }
}

/// 轮询生产 Windows 监听路径并在剪切板瞬时占用时重试
///
/// @param capture 生产 Windows 文本监听循环
/// @param service 接收观察结果的应用服务
/// @return 应用服务处理观察后产生的事件
/// @throws PortError 重试后仍无法读取剪切板或遇到非瞬时错误时返回
fn poll_capture_with_retry(
    capture: &mut WindowsTextCapture<WindowsCommandClipboard>,
    service: &mut ApplicationService,
) -> Result<Vec<UiEvent>, PortError> {
    let mut last_error = None;
    for attempt in 0..PRODUCTION_RETRY_ATTEMPTS {
        match capture.poll(service) {
            Ok(events) => return Ok(events),
            Err(error) if error.code == "clipboard_read_failed" => {
                last_error = Some(error);
                if attempt + 1 < PRODUCTION_RETRY_ATTEMPTS {
                    thread::sleep(PRODUCTION_RETRY_DELAY);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| PortError::new("clipboard_read_failed", "读取剪切板失败")))
}

/// 选择历史条目并在剪切板瞬时写入失败时重试
///
/// @param service 接收选择命令的应用服务
/// @param id 待写回的历史条目标识
/// @return 最终一次选择命令产生的事件
fn select_record_with_retry(service: &mut ApplicationService, id: i64) -> Vec<UiEvent> {
    for attempt in 0..PRODUCTION_RETRY_ATTEMPTS {
        let events = service.handle(UiCommand::Select {
            id,
            mode: PasteMode::Default,
        });
        if events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { id: completed } if *completed == id))
        {
            return events;
        }
        let retryable = events.iter().any(|event| {
            matches!(event, UiEvent::Error { code } if *code == ErrorCode::ClipboardWriteFailed)
        });
        if !retryable || attempt + 1 == PRODUCTION_RETRY_ATTEMPTS {
            return events;
        }
        thread::sleep(PRODUCTION_RETRY_DELAY);
    }
    Vec::new()
}

/// 通过独立 PowerShell 进程读取 Windows 剪切板 Unicode 文本
///
/// @return 剪切板存在文本时返回文本，否则返回 `None`
/// @throws String 独立进程启动、执行或输出解析失败时返回
fn read_clipboard_text_via_process() -> Result<Option<String>, String> {
    let output = run_powershell_script(READ_CLIPBOARD_TEXT_SCRIPT, None)?;
    let output = output.trim();
    if output == "NONE" {
        return Ok(None);
    }
    let encoded = output
        .strip_prefix("TEXT=")
        .ok_or_else(|| "独立 PowerShell 剪切板读取返回了无法识别的结果".to_owned())?;
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|error| format!("独立 PowerShell 读取的剪切板文本不是有效 Base64: {error}"))?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| format!("独立 PowerShell 读取的剪切板文本不是有效 UTF-8: {error}"))
}

/// 通过独立 PowerShell 进程写入 Windows 剪切板 Unicode 文本
///
/// @param text 要写入的纯文本
/// @return 写入成功时返回 `Ok(())`
/// @throws String 独立进程启动或执行失败时返回
fn set_clipboard_text_via_process(text: &str) -> Result<(), String> {
    let payload = STANDARD.encode(text.as_bytes());
    run_powershell_script(SET_CLIPBOARD_TEXT_SCRIPT, Some(payload.as_str())).map(|_| ())
}

/// 通过独立 PowerShell 进程清空 Windows 剪切板
///
/// @return 清空成功时返回 `Ok(())`
/// @throws String 独立进程启动或执行失败时返回
fn clear_clipboard_via_process() -> Result<(), String> {
    run_powershell_script(CLEAR_CLIPBOARD_SCRIPT, None).map(|_| ())
}

/// 运行独立 PowerShell 脚本并按需通过标准输入传递负载
///
/// @param script PowerShell 脚本正文
/// @param stdin_text 需要写入标准输入的内容，没有输入时为 `None`
/// @return 脚本成功退出时的标准输出
/// @throws String 进程启动、输入写入、等待或非零退出时返回
fn run_powershell_script(script: &str, stdin_text: Option<&str>) -> Result<String, String> {
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-STA", "-NonInteractive", "-Command", script])
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动独立 PowerShell 进程: {error}"))?;
    let mut write_error = None;
    if let Some(input) = stdin_text {
        match child.stdin.take() {
            Some(mut stdin) => {
                if let Err(error) = stdin.write_all(input.as_bytes()) {
                    write_error = Some(error);
                }
            }
            None => {
                write_error = Some(io::Error::new(io::ErrorKind::BrokenPipe, "标准输入不可用"));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待独立 PowerShell 进程失败: {error}"))?;
    if let Some(error) = write_error {
        return Err(format!("向独立 PowerShell 进程写入负载失败: {error}"));
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "独立 PowerShell 进程失败，状态 {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("独立 PowerShell 进程输出不是有效 UTF-8: {error}"))
}
