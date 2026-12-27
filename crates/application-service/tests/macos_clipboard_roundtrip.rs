//! macOS 真实剪切板监听与写回的跨进程可见性回归
//!
//! 该测试在真实 NSPasteboard 上写入内容，再用独立进程 `pbpaste`、`osascript`
//! 或 `swift` 读回，证明写回结果不只在本进程内可见，目标应用同样可以取到
//! 真实平台用例默认标记为 ignored；使用 `--ignored` 显式运行时必须能访问真实
//! NSPasteboard，依赖 Swift 的用例还必须能运行 `swift`，缺失能力会直接失败
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台跳过的测试入口
fn main() {}

#[cfg(target_os = "macos")]
/// 在 macOS 主线程运行真实剪切板回归测试
fn main() {
    tests::run();
}

#[cfg(target_os = "macos")]
mod tests {

    use base64::Engine as _;
    use clipboard_domain::{ClipKind, ClipRecord, PasteMode, SensitiveState};
    use lumaclip_application::clipboard_worker::{
        ClipboardIoWorker, ClipboardPauseGate, ClipboardPollResult, ClipboardWorkerError,
        ClipboardWorkerEvent,
    };
    use lumaclip_application::macos::native::{
        probe_native_pasteboard, MacCommandClipboard, MacPasteboardChangeListener,
        MacPasteboardMainThread, MacPasteboardWorkerClient,
    };
    use lumaclip_application::macos::{
        MacClipboardApi, MacClipboardSnapshot, MacTextCapture, MacTextClipboardAdapter,
    };
    use lumaclip_application::macos_helper::{
        HelperClock, HelperErrorCode, HelperFrame, HelperOperation, HelperProcess,
        HelperProcessFactory, HelperReceiveError, HelperTimeouts, HelperTransportError,
        MacPasteboardHelperClipboard, MonotonicHelperClock, StdioHelperProcessFactory,
        HELPER_RESTART_BACKOFF_MS,
    };
    use lumaclip_application::{
        CapabilityStatus, CapabilityUnavailableReason, ClipboardRepresentation,
        ClipboardRepresentations, PortError,
    };
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread, DefinedClass};
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardType,
        NSPasteboardWriting,
    };
    use objc2_foundation::{NSArray, NSData, NSString};
    use std::io::{BufRead, BufReader, Read};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, Instant};

    /// 慢 provider 与挂死 provider 场景允许的最大主线程心跳间隔
    const MAX_MAIN_THREAD_HEARTBEAT: Duration = Duration::from_millis(100);

    /// 独立 Swift provider 脚本模板
    ///
    /// 占位符由测试替换为 Base64 纯文本负载与阻塞毫秒数，子进程在写入粘贴板后进入
    /// 主 RunLoop 响应 AppKit 的 promised data 请求
    const SWIFT_PROVIDER_SCRIPT: &str = r#"
import AppKit
import Darwin
import Foundation

final class DelayedPasteboardProvider: NSObject, NSPasteboardItemDataProvider {
    let payload: String
    let delay: TimeInterval

    init(payload: String, delayMs: UInt64) {
        self.payload = payload
        self.delay = TimeInterval(delayMs) / 1000.0
    }

    func pasteboard(
        _ pasteboard: NSPasteboard?,
        item: NSPasteboardItem,
        provideDataForType pasteboardType: NSPasteboard.PasteboardType
    ) {
        let isMain = Thread.isMainThread ? "true" : "false"
        print("CALLBACK_BEGIN main=\(isMain) type=\(pasteboardType.rawValue)")
        fflush(stdout)
        if delay > 0 {
            Thread.sleep(forTimeInterval: delay)
        }
        item.setString(payload, forType: pasteboardType)
        print("CALLBACK_END main=\(isMain)")
        fflush(stdout)
    }
}

let encodedPayload = "__PAYLOAD_BASE64__"
guard let payloadData = Data(base64Encoded: encodedPayload),
      let payload = String(data: payloadData, encoding: .utf8) else {
    print("PAYLOAD_DECODE_FAILED")
    fflush(stdout)
    exit(3)
}

var retainedProvider: DelayedPasteboardProvider? =
    DelayedPasteboardProvider(payload: payload, delayMs: __DELAY_MS__)
let pasteboard = NSPasteboard.general
pasteboard.clearContents()
let item = NSPasteboardItem()
let type = NSPasteboard.PasteboardType("public.utf8-plain-text")
let accepted = item.setDataProvider(retainedProvider!, forTypes: [type])
let written = pasteboard.writeObjects([item])
if !accepted || !written {
    print("WRITE_FAILED accepted=\(accepted) written=\(written)")
    fflush(stdout)
    exit(2)
}
print("READY pid=\(ProcessInfo.processInfo.processIdentifier)")
fflush(stdout)
RunLoop.main.run()
"#;

    /// 系统粘贴板是多个真实粘贴板测试共用的进程外资源
    ///
    /// 测试在同一个测试进程内并行运行时，会互相覆盖刚写入的内容，因此必须串行访问
    static PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());

    /// 获取系统粘贴板的测试锁
    ///
    /// 某个测试 panic 导致锁中毒时继续使用内部值，让后续测试仍能运行并暴露真实失败
    ///
    /// @return 粘贴板测试锁守卫
    fn lock_pasteboard() -> MutexGuard<'static, ()> {
        PASTEBOARD_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 真实粘贴板测试开始前的全 item 快照
    ///
    /// 每个 item 按类型保存原始字节，避免恢复时只保留纯文本而丢失二进制或其他表示
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    struct SavedPasteboard {
        /// 按原顺序保存的各 item 类型名与原始字节
        items: Vec<Vec<(String, Vec<u8>)>>,
    }

    /// 持有粘贴板锁并在测试结束时恢复原全部 item 的会话
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    struct PasteboardTestSession {
        /// 串行访问系统粘贴板的锁守卫
        _lock: MutexGuard<'static, ()>,
        /// 测试开始前保存的原粘贴板内容
        original: SavedPasteboard,
    }

    impl Drop for PasteboardTestSession {
        fn drop(&mut self) {
            restore_pasteboard(&self.original);
        }
    }

    /// 保存当前系统粘贴板的全部 item 及多表示原始字节
    ///
    /// @return 保留 item 顺序与全部可读表示的快照
    fn snapshot_pasteboard() -> SavedPasteboard {
        let pasteboard = NSPasteboard::generalPasteboard();
        let mut items = Vec::new();
        if let Some(pasteboard_items) = pasteboard.pasteboardItems() {
            for item in pasteboard_items.to_vec() {
                let mut representations = Vec::new();
                for type_name in item.types().to_vec() {
                    let name = type_name.to_string();
                    let bytes = item
                        .dataForType(&type_name)
                        .map(|data| data.to_vec())
                        .or_else(|| {
                            item.stringForType(&type_name)
                                .map(|text| text.to_string().into_bytes())
                        });
                    if let Some(bytes) = bytes {
                        representations.push((name, bytes));
                    }
                }
                items.push(representations);
            }
        }
        if items.is_empty() {
            let mut representations = Vec::new();
            for type_name in pasteboard
                .types()
                .map(|types| types.to_vec())
                .unwrap_or_default()
            {
                let name = type_name.to_string();
                let bytes = pasteboard
                    .dataForType(&type_name)
                    .map(|data| data.to_vec())
                    .or_else(|| {
                        pasteboard
                            .stringForType(&type_name)
                            .map(|text| text.to_string().into_bytes())
                    });
                if let Some(bytes) = bytes {
                    representations.push((name, bytes));
                }
            }
            if !representations.is_empty() {
                items.push(representations);
            }
        }
        SavedPasteboard { items }
    }

    /// 将快照中的全部 item 与多表示恢复回系统粘贴板
    ///
    /// @param saved 测试开始前保存的粘贴板快照
    fn restore_pasteboard(saved: &SavedPasteboard) {
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        if saved.items.is_empty() {
            return;
        }

        let mut objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = Vec::new();
        for representations in &saved.items {
            let item = NSPasteboardItem::new();
            let mut restored_any = false;
            for (name, bytes) in representations {
                let type_name = NSString::from_str(name);
                let data = NSData::with_bytes(bytes.as_slice());
                if item.setData_forType(&data, &type_name) {
                    restored_any = true;
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(bytes) {
                    let value = NSString::from_str(text);
                    if item.setString_forType(&value, &type_name) {
                        restored_any = true;
                    }
                }
            }
            if restored_any {
                objects.push(ProtocolObject::from_retained(item));
            }
        }
        if !objects.is_empty() {
            let array = NSArray::from_retained_slice(&objects);
            let _ = pasteboard.writeObjects(&array);
        }
    }

    /// 校验显式执行的测试会话确实具备所需真实平台能力
    ///
    /// @param requires_swift 当前用例是否依赖独立 Swift 进程
    /// @param native_ready 当前会话能否访问 NSPasteboard
    /// @param swift_ready 当前会话能否运行 swift
    /// @throws Panic 缺少所需能力时直接失败，不允许把未执行的断言计为通过
    fn require_pasteboard_capabilities(
        requires_swift: bool,
        native_ready: bool,
        swift_ready: bool,
    ) {
        assert!(
        native_ready,
        "真实 NSPasteboard 用例被显式执行，但当前会话无法访问 NSPasteboard。请在已登录的交互式 macOS 桌面会话中运行"
    );
        if requires_swift {
            assert!(
            swift_ready,
            "真实 NSPasteboard 跨进程用例被显式执行，但当前会话无法运行 swift。请安装 Xcode Command Line Tools 并在交互式 macOS 桌面会话中运行"
        );
        }
    }

    /// 获取真实粘贴板测试会话
    ///
    /// @param requires_swift 当前用例是否依赖独立 Swift 进程
    /// @return 持有锁与原始快照的会话
    /// @throws Panic 缺少真实 NSPasteboard 或所需 Swift 时必须失败
    fn begin_pasteboard_session(requires_swift: bool) -> PasteboardTestSession {
        let native_ready = pasteboard_available();
        let swift_ready = requires_swift && native_ready && swift_available();
        require_pasteboard_capabilities(requires_swift, native_ready, swift_ready);

        let lock = lock_pasteboard();
        let original = snapshot_pasteboard();
        PasteboardTestSession {
            _lock: lock,
            original,
        }
    }

    /// 执行并捕获闭包 panic，断言稳定失败信息包含指定片段
    ///
    /// @param expected 失败信息必须包含的片段
    /// @param action 预期 panic 的闭包
    /// @throws Panic 闭包未 panic 或失败信息不匹配时触发
    fn expect_panic_containing(expected: &str, action: impl FnOnce()) {
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action));
        std::panic::set_hook(previous_hook);
        let payload = result.expect_err("预期失败但没有触发 panic");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|value| (*value).to_owned())
            })
            .unwrap_or_default();
        assert!(
            message.contains(expected),
            "失败信息未包含 {expected:?}，实际为 {message:?}"
        );
    }

    /// 缺失真实 NSPasteboard 时，显式运行必须失败
    fn explicit_real_pasteboard_run_fails_without_native_pasteboard() {
        expect_panic_containing("无法访问 NSPasteboard", || {
            require_pasteboard_capabilities(false, false, true);
        });
    }

    /// 依赖 Swift 的用例缺失 Swift 时，显式运行必须失败
    fn explicit_real_pasteboard_run_fails_without_required_swift() {
        expect_panic_containing("无法运行 swift", || {
            require_pasteboard_capabilities(true, true, false);
        });
    }

    /// 能力齐备时应允许显式运行，非 Swift 用例不要求 Swift
    fn explicit_real_pasteboard_run_accepts_ready_capabilities() {
        require_pasteboard_capabilities(false, true, false);
        require_pasteboard_capabilities(true, true, true);
    }

    /// 自定义测试入口必须始终在进程主线程执行全部真实 AppKit 用例
    fn test_harness_runs_on_process_main_thread() {
        assert!(
            lumaclip_macos_accessibility::is_process_main_thread(),
            "真实 NSPasteboard 测试入口必须在进程主线程运行"
        );
    }

    /// 在真实主线程服务上持续处理后台客户端请求，直到工作线程结束
    ///
    /// @param server 已绑定当前进程主线程的粘贴板服务
    /// @param worker 使用 owned 客户端访问粘贴板的工作线程
    /// @return 工作线程返回值
    /// @throws Panic 工作线程超时或 panic 时重新触发
    fn service_until_worker_finishes<T>(
        mut server: MacPasteboardMainThread,
        worker: thread::JoinHandle<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            server.service_pending();
            if worker.is_finished() {
                break;
            }
            if Instant::now() >= deadline {
                drop(server);
                panic!("真实 NSPasteboard 主线程桥接任务超时");
            }
            thread::sleep(Duration::from_millis(5));
        }
        drop(server);
        match worker.join() {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// 在进程主线程创建真实粘贴板服务，并通过 owned 客户端运行后台任务
    ///
    /// @param task 在后台线程执行的客户端任务
    /// @return 后台任务返回值
    /// @throws Panic 主线程后端初始化失败或后台任务 panic 时触发
    fn run_via_main_thread_bridge<T, F>(task: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(MacPasteboardWorkerClient) -> T + Send + 'static,
    {
        let server = MacPasteboardMainThread::new().expect("创建真实 NSPasteboard 主线程服务失败");
        let client = server.client();
        let worker = thread::spawn(move || task(client));
        service_until_worker_finishes(server, worker)
    }

    /// 读取系统剪切板的纯文本，读取失败时返回 `None`
    ///
    /// @param args 传给 `pbpaste` 的参数
    /// @return 命令成功时返回标准输出解码结果
    fn read_pasteboard(args: &[&str]) -> Option<String> {
        let output = std::process::Command::new("pbpaste")
            .args(args)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// 判断当前会话能否访问系统剪切板
    ///
    /// @return 可以访问时返回 `true`
    fn pasteboard_available() -> bool {
        probe_native_pasteboard()
    }

    /// 从 AppleScript 的原始数据输出中解析字节
    ///
    /// `osascript` 把二进制数据打印成 `«data PNGf<十六进制>»`，这里取出十六进制部分再解码
    ///
    /// @param output `osascript` 标准输出
    /// @return 解析成功且字节非空时返回原始字节
    fn decode_applescript_data(output: &str) -> Option<Vec<u8>> {
        let start = output.find("«data ")? + "«data ".len();
        let rest = &output[start..];
        let end = rest.find('»')?;
        // 跳过四字符类型码后剩下的才是十六进制内容
        let hex = rest.get(4..end)?;
        if hex.is_empty() || hex.len() % 2 != 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let digits = hex.as_bytes();
        for pair in digits.chunks(2) {
            let pair = std::str::from_utf8(pair).ok()?;
            bytes.push(u8::from_str_radix(pair, 16).ok()?);
        }
        Some(bytes)
    }

    /// 用独立进程读取系统剪切板中的图片
    ///
    /// `pbpaste` 只支持 rtf、ps 和 txt，图片必须改用 AppleScript 的粘贴板类读取
    ///
    /// @return 读取成功时返回图片字节与对应格式
    fn read_pasteboard_image_via_osascript() -> Option<(Vec<u8>, image::ImageFormat)> {
        for (class, format) in [
            ("PNGf", image::ImageFormat::Png),
            ("TIFF", image::ImageFormat::Tiff),
        ] {
            let script =
                format!("set imageData to the clipboard as «class {class}»\nreturn imageData");
            let output = std::process::Command::new("osascript")
                .args(["-e", &script])
                .output()
                .ok()?;
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(bytes) = decode_applescript_data(&text) {
                return Some((bytes, format));
            }
        }
        None
    }

    /// 用独立进程读取系统剪切板中的 HTML 文本
    ///
    /// `pbpaste` 只接受 `rtf`、`ps` 与 `txt` 三种偏好，传入其他值会直接回退成纯文本，
    /// 因此 HTML 表示必须通过 AppleScript 的 `HTML` 粘贴板类读取
    ///
    /// @return 读取成功时返回 UTF-8 HTML 文本
    fn read_pasteboard_html_via_osascript() -> Option<String> {
        let script = "set htmlData to the clipboard as «class HTML»\nreturn htmlData";
        let output = std::process::Command::new("osascript")
            .args(["-e", script])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let bytes = decode_applescript_data(&text)?;
        String::from_utf8(bytes).ok()
    }

    /// 判断当前环境是否可以使用 Swift 驱动的独立 AppKit 进程
    ///
    /// GitHub 的 macOS runner 自带 Swift，缺少 Swift 时依赖它的显式真实用例会失败
    ///
    /// @return `swift --version` 成功时返回 `true`
    fn swift_available() -> bool {
        std::process::Command::new("swift")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// 执行一段独立 Swift 进程的 AppKit 粘贴板脚本
    ///
    /// @param script 传给 `swift -e` 的脚本源码
    /// @return 脚本成功时返回标准输出
    /// @throws Panic 脚本启动或执行失败时触发
    fn run_swift_pasteboard_script(script: &str) -> String {
        let output = std::process::Command::new("swift")
            .args(["-e", script])
            .output()
            .expect("启动 swift 失败");
        assert!(
            output.status.success(),
            "swift 粘贴板脚本失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// 生成一张 2x2 的确定性测试图片
    ///
    /// @param color 图片使用的 RGBA 颜色
    /// @return PNG 编码后的字节
    fn tiny_png_with_color(color: [u8; 4]) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("生成测试 PNG 失败");
        bytes.into_inner()
    }

    /// 生成一张 2x2 的默认颜色测试图片
    ///
    /// @return PNG 编码后的字节
    fn tiny_png() -> Vec<u8> {
        tiny_png_with_color([255, 64, 32, 255])
    }

    /// 生成一张 2x2 的确定性 TIFF 测试图片
    ///
    /// @param color 图片使用的 RGBA 颜色
    /// @return TIFF 编码后的字节
    fn tiny_tiff_with_color(color: [u8; 4]) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Tiff)
            .expect("生成测试 TIFF 失败");
        bytes.into_inner()
    }

    /// 纯文本写回后应能被其他进程按纯文本读到
    fn plain_text_writeback_is_visible_to_another_process() {
        let _session = begin_pasteboard_session(false);

        let marker = format!("lumaclip-roundtrip-{}", std::process::id());
        let mut clipboard = MacCommandClipboard;

        clipboard.write_text(&marker).expect("纯文本写回失败");
        let read_back = read_pasteboard(&[]).expect("其他进程读取剪切板失败");

        assert_eq!(read_back.trim_end_matches('\n'), marker);
    }

    /// 真实 changeCount 监听器应检测到外部写入并返回对应文本
    fn change_listener_detects_real_pasteboard_change() {
        let _session = begin_pasteboard_session(false);

        let marker = format!("lumaclip-change-{}", std::process::id());
        let mut clipboard = MacCommandClipboard;
        let mut listener = MacPasteboardChangeListener::with_interval(Duration::from_millis(10))
            .expect("创建真实 changeCount 监听器失败");
        clipboard.write_text(&marker).expect("写入剪切板标记失败");
        let snapshot = listener.next_change().expect("监听器未检测到剪切板变化");

        assert!(
            snapshot
                .plain_text()
                .map(|text| text.trim_end_matches('\n'))
                == Some(marker.as_str()),
            "监听器读回的文本与写入不一致：{:?}",
            snapshot.plain_text()
        );
        assert!(snapshot.change_count > 0, "变化令牌应大于 0");
    }

    /// 连续两次变化必须各自绑定对应内容与敏感标记，不能复用旧变化计数
    fn change_listener_keeps_change_count_and_sensitive_state_per_snapshot() {
        let _session = begin_pasteboard_session(true);

        let mut clipboard = MacCommandClipboard;
        let mut listener = MacPasteboardChangeListener::with_interval(Duration::from_millis(5))
            .expect("创建真实 changeCount 监听器失败");
        let sensitive_marker = format!("lumaclip-sensitive-{}", std::process::id());
        let normal_marker = format!("lumaclip-normal-{}", std::process::id());
        let set_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pb = NSPasteboard.general
pb.clearContents()
let item = NSPasteboardItem()
_ = item.setString("{sensitive_marker}", forType: .string)
_ = item.setString("1", forType: NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"))
print(pb.writeObjects([item]))
"#
        ));
        assert!(
            set_output.trim().ends_with("true"),
            "独立进程写入敏感标记粘贴板失败：{set_output}"
        );
        let sensitive_snapshot = listener.next_change().expect("监听器未检测到敏感内容变化");

        clipboard
            .write_text(&normal_marker)
            .expect("写入普通内容失败");
        let normal_snapshot = listener
            .next_change()
            .expect("监听器未检测到后续普通内容变化");

        assert_eq!(sensitive_snapshot.sensitive, SensitiveState::Excluded);
        assert_eq!(
            sensitive_snapshot.plain_text(),
            Some(sensitive_marker.as_str())
        );
        assert_eq!(normal_snapshot.sensitive, SensitiveState::Normal);
        assert_eq!(normal_snapshot.plain_text(), Some(normal_marker.as_str()));
        assert!(
            normal_snapshot.change_count > sensitive_snapshot.change_count,
            "后续变化应拥有更新的 changeCount"
        );
        assert_eq!(listener.last_change_count(), normal_snapshot.change_count);
    }

    /// 多表示写回后应同时保留纯文本与 HTML 两种表示
    fn rich_writeback_keeps_plain_text_and_html_for_other_processes() {
        let _session = begin_pasteboard_session(false);

        let marker = format!("lumaclip-rich-{}", std::process::id());
        let html = format!("<p><strong>{marker}</strong></p>");
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText(marker.clone()),
            ClipboardRepresentation::Html(html.clone()),
        ]);
        let mut clipboard = MacCommandClipboard;

        clipboard
            .write_representations(&representations, PasteMode::Default)
            .expect("多表示写回失败");

        let plain = read_pasteboard(&[]).expect("其他进程读取纯文本失败");
        let read_html = read_pasteboard_html_via_osascript();

        assert_eq!(plain.trim_end_matches('\n'), marker);
        let read_html = read_html.expect("AppKit 可用时其他进程应能读到 HTML 表示");
        assert!(
            read_html.contains(&marker),
            "HTML 表示应包含写入的标记文本，实际为 {read_html}"
        );
    }

    /// 图片写回后应能被其他进程解码为同一张图
    ///
    /// 系统可能重新编码 PNG，因此比较解码后的尺寸与像素而不是原始字节
    fn image_writeback_is_visible_to_another_process() {
        let _session = begin_pasteboard_session(false);

        let png = tiny_png();
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: png,
        }]);
        let mut clipboard = MacCommandClipboard;

        clipboard
            .write_representations(&representations, PasteMode::Default)
            .expect("图片写回失败");

        let read_back = read_pasteboard_image_via_osascript();
        let (read_back, format) = read_back.expect("其他进程没有读到图片表示");
        let decoded =
            image::load_from_memory_with_format(&read_back, format).unwrap_or_else(|error| {
                panic!(
                    "其他进程读到的字节不是有效图片：{error}，长度 {}，开头 {:?}",
                    read_back.len(),
                    read_back.iter().take(8).copied().collect::<Vec<_>>()
                )
            });
        let rgba = decoded.to_rgba8();
        assert_eq!(rgba.dimensions(), (2, 2), "读回图片尺寸应与写回一致");
        assert_eq!(
            rgba.get_pixel(0, 0).0,
            [255, 64, 32, 255],
            "读回像素应与写回一致"
        );
    }

    /// RTF 写回后应同时保留纯文本，并让其他进程读到原始 RTF 字节
    fn rich_text_writeback_is_visible_to_another_process() {
        let _session = begin_pasteboard_session(true);

        let marker = format!("lumaclip-rtf-{}", std::process::id());
        let rtf = format!("{{\\rtf1\\ansi\\deff0 {marker}}}");
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText(marker.clone()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: rtf.as_bytes().to_vec(),
            },
        ]);
        let mut clipboard = MacCommandClipboard;

        clipboard
            .write_representations(&representations, PasteMode::Default)
            .expect("RTF 多表示写回失败");

        let plain = read_pasteboard(&[]).expect("其他进程读取纯文本失败");
        let encoded_rtf = run_swift_pasteboard_script(
            r#"import AppKit
let pb = NSPasteboard.general
let data = pb.data(forType: NSPasteboard.PasteboardType("public.rtf"))
print(data?.base64EncodedString() ?? "")
"#,
        );

        assert_eq!(plain.trim_end_matches('\n'), marker);
        let rtf_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded_rtf.trim())
            .expect("其他进程返回的 RTF 字节不是有效 Base64");
        assert_eq!(
            rtf_bytes,
            rtf.as_bytes(),
            "其他进程读到的 RTF 字节与写回不一致"
        );
    }

    /// 两个独立 PNG 与两个独立 RTF 应在跨进程 NSPasteboard 中保持为可恢复的多 item
    fn multiple_same_kind_representations_roundtrip_through_real_pasteboard() {
        let _session = begin_pasteboard_session(true);

        let first_png = tiny_png_with_color([255, 0, 0, 255]);
        let second_png = tiny_png_with_color([0, 0, 255, 255]);
        let first_rtf = br"{\rtf1 first independent value}".to_vec();
        let second_rtf = br"{\rtf1 second independent value}".to_vec();
        let representations = ClipboardRepresentations::from_groups([
            [ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: first_png.clone(),
            }],
            [ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: second_png.clone(),
            }],
            [ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: first_rtf.clone(),
            }],
            [ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: second_rtf.clone(),
            }],
        ]);
        let mut clipboard = MacCommandClipboard;

        clipboard
            .write_representations(&representations, PasteMode::Default)
            .expect("多个同类表示写回失败");
        let written = run_swift_pasteboard_script(
            r#"import AppKit
let pasteboard = NSPasteboard.general
for item in pasteboard.pasteboardItems ?? [] {
    if let data = item.data(forType: NSPasteboard.PasteboardType("public.png")) {
        print("png:" + data.base64EncodedString())
    }
    if let data = item.data(forType: NSPasteboard.PasteboardType("public.rtf")) {
        print("rtf:" + data.base64EncodedString())
    }
}
"#,
        );
        let mut written_pngs = Vec::new();
        let mut written_rtfs = Vec::new();
        for line in written.split_whitespace() {
            if let Some(encoded) = line.strip_prefix("png:") {
                written_pngs.push(
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .expect("其他进程返回的 PNG 字节不是有效 Base64"),
                );
            } else if let Some(encoded) = line.strip_prefix("rtf:") {
                written_rtfs.push(
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .expect("其他进程返回的 RTF 字节不是有效 Base64"),
                );
            }
        }
        assert_eq!(written_pngs, vec![first_png.clone(), second_png.clone()]);
        assert_eq!(written_rtfs, vec![first_rtf.clone(), second_rtf.clone()]);

        let first_png_base64 = base64::engine::general_purpose::STANDARD.encode(&first_png);
        let second_png_base64 = base64::engine::general_purpose::STANDARD.encode(&second_png);
        let first_rtf_base64 = base64::engine::general_purpose::STANDARD.encode(&first_rtf);
        let second_rtf_base64 = base64::engine::general_purpose::STANDARD.encode(&second_rtf);
        let write_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pasteboard = NSPasteboard.general
pasteboard.clearContents()
let firstPng = NSPasteboardItem()
_ = firstPng.setData(Data(base64Encoded: "{first_png_base64}")!, forType: NSPasteboard.PasteboardType("public.png"))
let secondPng = NSPasteboardItem()
_ = secondPng.setData(Data(base64Encoded: "{second_png_base64}")!, forType: NSPasteboard.PasteboardType("public.png"))
let firstRtf = NSPasteboardItem()
_ = firstRtf.setData(Data(base64Encoded: "{first_rtf_base64}")!, forType: NSPasteboard.PasteboardType("public.rtf"))
let secondRtf = NSPasteboardItem()
_ = secondRtf.setData(Data(base64Encoded: "{second_rtf_base64}")!, forType: NSPasteboard.PasteboardType("public.rtf"))
print(pasteboard.writeObjects([firstPng, secondPng, firstRtf, secondRtf]))
"#
        ));
        assert!(
            write_output.trim().ends_with("true"),
            "独立进程写入多 PNG 与多 RTF 失败：{write_output}"
        );

        let snapshot = clipboard.next_change().expect("读取跨进程多表示粘贴板失败");
        assert_eq!(snapshot.representations, representations);
    }

    /// 密码管理器设置的隐藏内容标记应被真实粘贴板快照识别为敏感内容
    fn sensitive_pasteboard_marker_is_detected_from_real_pasteboard() {
        let _session = begin_pasteboard_session(true);

        let marker = format!("lumaclip-concealed-{}", std::process::id());
        let set_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pb = NSPasteboard.general
pb.clearContents()
let item = NSPasteboardItem()
_ = item.setString("{marker}", forType: .string)
_ = item.setString("1", forType: NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"))
print(pb.writeObjects([item]))
"#
        ));
        let mut clipboard = MacCommandClipboard;
        let snapshot = clipboard.next_change();

        assert!(
            set_output.trim().ends_with("true"),
            "独立进程写入敏感标记粘贴板失败：{set_output}"
        );
        let snapshot = snapshot.expect("读取带隐藏标记的粘贴板失败");
        assert_eq!(
            snapshot.sensitive,
            SensitiveState::Excluded,
            "NSPasteboard 隐藏标记未被识别为敏感内容"
        );
    }

    /// `CanIncludeInClipboardHistory` 必须按值判断：0 排除，1 允许进入历史
    fn can_include_in_clipboard_history_marker_respects_value() {
        let _session = begin_pasteboard_session(true);

        let mut clipboard = MacCommandClipboard;
        let cases = [
            (
                r#"item.setString("0", forType: marker)"#,
                SensitiveState::Excluded,
            ),
            (
                r#"item.setString("1", forType: marker)"#,
                SensitiveState::Normal,
            ),
            (
                r#"item.setData(Data([0]), forType: marker)"#,
                SensitiveState::Excluded,
            ),
            (
                r#"item.setData(Data([1]), forType: marker)"#,
                SensitiveState::Normal,
            ),
        ];
        for (index, (assignment, expected)) in cases.into_iter().enumerate() {
            let marker = format!("lumaclip-history-marker-{}-{index}", std::process::id());
            let set_output = run_swift_pasteboard_script(&format!(
                r#"import AppKit
let pb = NSPasteboard.general
pb.clearContents()
let item = NSPasteboardItem()
_ = item.setString("{marker}", forType: .string)
let marker = NSPasteboard.PasteboardType("org.nspasteboard.canIncludeInClipboardHistory")
_ = {assignment}
print(pb.writeObjects([item]))
"#
            ));
            let snapshot = clipboard.next_change();
            assert!(
                set_output.trim().ends_with("true"),
                "独立进程写入历史开关标记失败：{set_output}"
            );
            let snapshot = snapshot.expect("读取带历史开关标记的粘贴板失败");
            assert_eq!(
                snapshot.sensitive, expected,
                "历史开关标记 {assignment} 的敏感状态不符合取值约定"
            );
        }
    }

    /// 文件和普通 URL 应能通过真实 NSPasteboard 与独立 AppKit 进程往返
    ///
    /// 两个表示分别放在独立 item 中，验证多 item 写回后其他进程仍能按类型取到
    fn file_and_uri_representations_roundtrip_through_real_pasteboard() {
        let _session = begin_pasteboard_session(true);

        let file_uri = "file:///etc/hosts";
        let page_uri = "https://example.com/a?b=1";
        let set_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pb = NSPasteboard.general
pb.clearContents()
let fileItem = NSPasteboardItem()
_ = fileItem.setString("{file_uri}", forType: NSPasteboard.PasteboardType("public.file-url"))
let urlItem = NSPasteboardItem()
_ = urlItem.setString("{page_uri}", forType: NSPasteboard.PasteboardType("public.url"))
print(pb.writeObjects([fileItem, urlItem]))
"#
        ));

        let mut clipboard = MacCommandClipboard;
        let snapshot = clipboard.next_change();
        let file = ClipboardRepresentation::File {
            name: "hosts".into(),
            mime_type: None,
            uri: file_uri.into(),
        };
        let link = ClipboardRepresentation::Uri {
            uri: page_uri.into(),
        };
        let write_result = clipboard.write_representations(
            &ClipboardRepresentations::new([file, link]),
            PasteMode::Default,
        );
        let read_back = if write_result.is_ok() {
            run_swift_pasteboard_script(
                r#"import AppKit
let pb = NSPasteboard.general
print(pb.string(forType: NSPasteboard.PasteboardType("public.file-url")) ?? "nil")
print(pb.string(forType: NSPasteboard.PasteboardType("public.url")) ?? "nil")
"#,
            )
        } else {
            String::new()
        };

        assert!(
            set_output.trim().ends_with("true"),
            "独立进程写入粘贴板失败：{set_output}"
        );
        let snapshot = snapshot.expect("读取文件与 URI 粘贴板失败");
        assert!(
        snapshot.representations.iter().any(|value| matches!(
            value,
            ClipboardRepresentation::File { name, uri, .. } if name == "hosts" && uri == file_uri
        )),
        "未读到文件表示：{:?}",
        snapshot.representations
    );
        assert!(
            snapshot.representations.iter().any(|value| matches!(
                value,
                ClipboardRepresentation::Uri { uri } if uri == page_uri
            )),
            "未读到 URI 表示：{:?}",
            snapshot.representations
        );
        write_result.expect("文件与 URI 写回失败");
        let lines: Vec<&str> = read_back.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some(file_uri),
            "文件 URL 未写回：{read_back}"
        );
        assert_eq!(
            lines.get(1).copied(),
            Some(page_uri),
            "普通 URL 未写回：{read_back}"
        );
    }

    /// 真实监听器应接收仅含 public.png 的新变化并读回对应像素
    fn image_only_change_listener_reads_real_png_without_plain_text() {
        let _session = begin_pasteboard_session(true);

        let encoded_png = base64::engine::general_purpose::STANDARD.encode(tiny_png());
        let mut listener = MacPasteboardChangeListener::with_interval(Duration::from_millis(10))
            .expect("创建真实 changeCount 监听器失败");
        let previous_count = listener.last_change_count();
        let set_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pb = NSPasteboard.general
pb.clearContents()
let item = NSPasteboardItem()
let data = Data(base64Encoded: "{encoded_png}")!
let setResult = item.setData(data, forType: NSPasteboard.PasteboardType("public.png"))
let writeResult = pb.writeObjects([item])
print(setResult)
print(writeResult)
"#
        ));
        let results: Vec<&str> = set_output.split_whitespace().collect();
        assert_eq!(
            results.as_slice(),
            ["true", "true"],
            "独立进程仅写入 public.png 失败：{set_output}"
        );

        let snapshot = listener
            .next_change()
            .expect("监听器未检测到纯图片粘贴板变化");
        assert!(
            snapshot.change_count > previous_count,
            "纯图片写入应推进 changeCount"
        );
        assert_eq!(listener.last_change_count(), snapshot.change_count);
        assert!(
            snapshot.plain_text().is_none(),
            "仅写入 public.png 时不应伪造纯文本：{:?}",
            snapshot.plain_text()
        );
        assert!(
            snapshot
                .representations
                .iter()
                .all(|value| matches!(value, ClipboardRepresentation::Image { .. })),
            "仅写入 public.png 时不应出现非图片表示：{:?}",
            snapshot.representations
        );
        let png_data = snapshot
            .representations
            .iter()
            .find_map(|value| match value {
                ClipboardRepresentation::Image { mime_type, data } if mime_type == "image/png" => {
                    Some(data.as_slice())
                }
                _ => None,
            })
            .expect("监听器未读回 public.png 表示");
        let decoded = image::load_from_memory_with_format(png_data, image::ImageFormat::Png)
            .expect("监听器读回的 public.png 不是有效 PNG");
        let rgba = decoded.to_rgba8();
        assert_eq!(rgba.dimensions(), (2, 2), "读回图片尺寸应与写入一致");
        assert!(
            rgba.pixels().all(|pixel| pixel.0 == [255, 64, 32, 255]),
            "监听器读回的 PNG 像素应与写入一致"
        );
    }

    /// 独立 PNG-only item 与 TIFF-only item 经过读取与再写回后必须保持为两个 item
    fn independent_png_and_tiff_items_roundtrip_preserve_item_boundaries() {
        let _session = begin_pasteboard_session(true);

        let png = tiny_png_with_color([255, 0, 0, 255]);
        let tiff = tiny_tiff_with_color([0, 0, 255, 255]);
        let png_base64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let tiff_base64 = base64::engine::general_purpose::STANDARD.encode(&tiff);
        let set_output = run_swift_pasteboard_script(&format!(
            r#"import AppKit
let pasteboard = NSPasteboard.general
pasteboard.clearContents()
let pngItem = NSPasteboardItem()
_ = pngItem.setData(Data(base64Encoded: "{png_base64}")!, forType: NSPasteboard.PasteboardType("public.png"))
let tiffItem = NSPasteboardItem()
_ = tiffItem.setData(Data(base64Encoded: "{tiff_base64}")!, forType: NSPasteboard.PasteboardType("public.tiff"))
print(pasteboard.writeObjects([pngItem, tiffItem]))
"#
        ));
        assert!(
            set_output.trim().ends_with("true"),
            "独立进程写入 PNG-only 与 TIFF-only item 失败：{set_output}"
        );

        let mut clipboard = MacCommandClipboard;
        let snapshot = clipboard
            .next_change()
            .expect("读取独立 PNG-only 与 TIFF-only item 失败");
        let groups = snapshot.representations.groups();
        assert_eq!(groups.len(), 2, "两个独立图片 item 必须保留为两个分组");
        assert_eq!(groups[0].len(), 1, "PNG-only item 不应并入 TIFF 表示");
        assert_eq!(groups[1].len(), 1, "TIFF-only item 不应并入 PNG 表示");
        assert!(matches!(
            groups[0][0],
            ClipboardRepresentation::Image { mime_type, data }
                if mime_type == "image/png" && data == &png
        ));
        assert!(matches!(
            groups[1][0],
            ClipboardRepresentation::Image { mime_type, data }
                if mime_type == "image/tiff" && data == &tiff
        ));

        clipboard
            .write_representations(&snapshot.representations, PasteMode::Default)
            .expect("按分组写回独立 PNG-only 与 TIFF-only item 失败");
        let inspected = run_swift_pasteboard_script(
            r#"import AppKit
let pasteboard = NSPasteboard.general
for item in pasteboard.pasteboardItems ?? [] {
    let png = item.data(forType: NSPasteboard.PasteboardType("public.png"))?.base64EncodedString() ?? ""
    let tiff = item.data(forType: NSPasteboard.PasteboardType("public.tiff"))?.base64EncodedString() ?? ""
    print("item|\(png)|\(tiff)")
}
"#,
        );
        let lines = inspected
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 2, "写回后必须仍是两个独立 item：{inspected}");
        assert_eq!(
            lines[0].trim(),
            format!("item|{png_base64}|"),
            "首个 item 必须只保留原始 PNG 数据：{inspected}"
        );
        assert_eq!(
            lines[1].trim(),
            format!("item||{tiff_base64}"),
            "第二个 item 必须只保留原始 TIFF 数据：{inspected}"
        );

        let second_snapshot = clipboard
            .next_change()
            .expect("写回后重新读取独立 PNG 与 TIFF item 失败");
        assert_eq!(second_snapshot.representations.groups().len(), 2);
        assert_eq!(second_snapshot.representations, snapshot.representations);
    }

    /// 独立 HTML item 与 RTF item 经过读取与再写回后必须保持为两个 item
    ///
    /// AppKit 会为 RTF item 自动派生同组纯文本，该真实表示应在写回后完整保留
    fn independent_html_and_rtf_items_roundtrip_preserve_item_boundaries() {
        let _session = begin_pasteboard_session(true);
        run_via_main_thread_bridge(|client| {
            let html = "<p>independent html item marker</p>";
            let derived_rtf_plain_text = "independent rtf item marker";
            let rtf = br"{\rtf1 independent rtf item marker}".to_vec();
            let rtf_base64 = base64::engine::general_purpose::STANDARD.encode(&rtf);
            let set_output = run_swift_pasteboard_script(&format!(
                r#"import AppKit
let pasteboard = NSPasteboard.general
pasteboard.clearContents()
let htmlItem = NSPasteboardItem()
_ = htmlItem.setString("{html}", forType: NSPasteboard.PasteboardType("public.html"))
let rtfItem = NSPasteboardItem()
_ = rtfItem.setData(Data(base64Encoded: "{rtf_base64}")!, forType: NSPasteboard.PasteboardType("public.rtf"))
print(pasteboard.writeObjects([htmlItem, rtfItem]))
"#
            ));
            assert!(
                set_output.trim().ends_with("true"),
                "独立进程写入 HTML item 与 RTF item 失败：{set_output}"
            );

            let snapshot = client
                .poll_change()
                .expect("读取独立 HTML 与 RTF item 失败")
                .expect("监听器未检测到 HTML 与 RTF 变化");
            let groups = snapshot.representations.groups();
            assert_eq!(groups.len(), 2, "HTML 与 RTF 必须保留为两个独立分组");
            assert_eq!(groups[0], vec![&ClipboardRepresentation::Html(html.into())]);
            let initial_rtf_group = &groups[1];
            let initial_rtf_plain_text =
                initial_rtf_group
                    .iter()
                    .copied()
                    .find_map(|representation| match representation {
                        ClipboardRepresentation::PlainText(text) => Some(text.as_str()),
                        _ => None,
                    });
            assert_eq!(
            initial_rtf_group.len(),
            1 + usize::from(initial_rtf_plain_text.is_some()),
            "RTF item 只能包含原始 RTF 与 AppKit 可能派生的纯文本，实际为 {initial_rtf_group:?}"
        );
            if let Some(text) = initial_rtf_plain_text {
                assert_eq!(
                    text, derived_rtf_plain_text,
                    "AppKit 首次派生的纯文本应与 RTF 正文一致"
                );
            }
            assert!(
                initial_rtf_group
                    .iter()
                    .copied()
                    .any(|representation| matches!(
                        representation,
                        ClipboardRepresentation::RichText { mime_type, data }
                            if mime_type == "text/rtf" && data == &rtf
                    )),
                "RTF item 缺少原始 RTF 字节：{initial_rtf_group:?}"
            );

            let inspect_html_and_rtf_items = || {
                let inspected = run_swift_pasteboard_script(
                    r#"import AppKit
let pasteboard = NSPasteboard.general
for item in pasteboard.pasteboardItems ?? [] {
    let html = item.string(forType: NSPasteboard.PasteboardType("public.html")) ?? ""
    let rtf = item.data(forType: NSPasteboard.PasteboardType("public.rtf"))?.base64EncodedString() ?? ""
    print("item|\(html)|\(rtf)")
}
"#,
                );
                let lines = inspected
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .collect::<Vec<_>>();
                assert_eq!(lines.len(), 2, "写回后必须仍是两个独立 item：{inspected}");
                assert_eq!(
                    lines[0].trim(),
                    format!("item|{html}|"),
                    "首个 item 必须只保留原始 HTML：{inspected}"
                );
                assert_eq!(
                    lines[1].trim(),
                    format!("item||{rtf_base64}"),
                    "第二个 item 必须只保留原始 RTF：{inspected}"
                );
            };

            client
                .write_representations(&snapshot.representations, PasteMode::Default)
                .expect("按分组写回独立 HTML 与 RTF item 失败");
            inspect_html_and_rtf_items();

            let second_snapshot = client
                .poll_change()
                .expect("写回后重新读取独立 HTML 与 RTF item 失败")
                .expect("监听器未检测到写回后的 HTML 与 RTF 变化");
            let second_groups = second_snapshot.representations.groups();
            assert_eq!(
                second_groups.len(),
                2,
                "写回后重新读取时 HTML 与 RTF 仍必须保留为两个独立分组"
            );
            assert_eq!(
                second_groups[0], groups[0],
                "写回后 HTML item 的表示应与写回前一致"
            );
            let second_rtf_group = &second_groups[1];
            assert_eq!(
            second_rtf_group.len(),
            2,
            "写回后 RTF item 应同时包含 AppKit 派生的纯文本与原始 RTF，实际为 {second_rtf_group:?}"
        );
            assert!(
                second_rtf_group
                    .iter()
                    .copied()
                    .any(|representation| matches!(
                        representation,
                        ClipboardRepresentation::PlainText(text) if text == derived_rtf_plain_text
                    )),
                "写回后 RTF item 不得丢失 AppKit 派生的同组纯文本：{second_rtf_group:?}"
            );
            assert!(
                second_rtf_group
                    .iter()
                    .copied()
                    .any(|representation| matches!(
                        representation,
                        ClipboardRepresentation::RichText { mime_type, data }
                            if mime_type == "text/rtf" && data == &rtf
                    )),
                "写回后 RTF item 必须保留原始 RTF 字节：{second_rtf_group:?}"
            );

            client
                .write_representations(&second_snapshot.representations, PasteMode::Default)
                .expect("按含派生纯文本的分组再次写回独立 HTML 与 RTF item 失败");
            inspect_html_and_rtf_items();
            let third_snapshot = client
                .poll_change()
                .expect("再次写回后重新读取独立 HTML 与 RTF item 失败")
                .expect("监听器未检测到再次写回后的 HTML 与 RTF 变化");
            assert_eq!(
                third_snapshot.representations, second_snapshot.representations,
                "写回含派生纯文本的分组后再次读取，item 边界与全部真实表示应保持稳定"
            );
        });
    }

    /// 真实 AppKit 变化令牌监听器应从当前 changeCount 开始，不重复消费已有内容
    fn change_listener_starts_at_current_pasteboard_count() {
        let _session = begin_pasteboard_session(false);
        let listener = MacPasteboardChangeListener::with_interval(Duration::from_millis(1))
            .expect("创建真实 changeCount 监听器失败");
        let current = NSPasteboard::generalPasteboard().changeCount().max(0) as u64;
        assert_eq!(listener.last_change_count(), current);
    }

    /// 真实 NSPasteboardItemDataProvider 测试使用的回调记录与内容
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct RecordingProviderIvars {
        /// provider 回调被调用的总次数
        invocations: Arc<AtomicUsize>,
        /// provider 回调发生在进程主线程的次数
        main_thread_invocations: Arc<AtomicUsize>,
        /// provider 提供给粘贴板的纯文本内容
        payload: String,
    }

    define_class!(
        // SAFETY: NSObject 不要求子类实现额外约束，本类不实现 Drop
        /// 记录回调次数、线程归属并向粘贴板写入测试文本的 provider
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        #[unsafe(super(NSObject))]
        #[ivars = RecordingProviderIvars]
        struct RecordingPasteboardProvider;

        // SAFETY: NSObjectProtocol 没有额外安全约束
        unsafe impl NSObjectProtocol for RecordingPasteboardProvider {}

        // SAFETY: 回调签名与 NSPasteboardItemDataProvider 协议一致
        unsafe impl NSPasteboardItemDataProvider for RecordingPasteboardProvider {
            /// 记录回调次数、线程归属并向粘贴板写入测试文本
            ///
            /// @param _pasteboard 发起请求的粘贴板
            /// @param item 当前粘贴板条目
            /// @param pasteboard_type 请求写入的数据类型
            #[unsafe(method(pasteboard:item:provideDataForType:))]
            fn provide_data_for_type(
                &self,
                _pasteboard: Option<&NSPasteboard>,
                item: &NSPasteboardItem,
                pasteboard_type: &NSPasteboardType,
            ) {
                self.ivars().invocations.fetch_add(1, Ordering::SeqCst);
                if lumaclip_macos_accessibility::is_process_main_thread() {
                    self.ivars()
                        .main_thread_invocations
                        .fetch_add(1, Ordering::SeqCst);
                }
                let payload = NSString::from_str(&self.ivars().payload);
                let _ = item.setString_forType(&payload, pasteboard_type);
            }
        }
    );

    impl RecordingPasteboardProvider {
        /// 创建带独立记录计数的 provider 对象
        ///
        /// @param ivars provider 记录与提供内容
        /// @return 可由 AppKit 保留的 provider 对象
        fn new(ivars: RecordingProviderIvars) -> Retained<Self> {
            let object = Self::alloc().set_ivars(ivars);
            unsafe { msg_send![super(object), init] }
        }
    }

    /// 可配置延迟和大体积负载的基准 provider 状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct BenchmarkProviderIvars {
        /// provider 回调被调用的总次数
        invocations: Arc<AtomicUsize>,
        /// provider 回调等待的毫秒数
        delay_ms: Arc<AtomicU64>,
        /// 请求 `public.png` 时返回的零填充字节数
        png_bytes: Arc<AtomicUsize>,
        /// 普通文本类型返回的负载
        payload: String,
    }

    /// 基准 provider 轮询结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    type BenchmarkPollOutcome = Result<Option<MacClipboardSnapshot>, PortError>;

    define_class!(
        // SAFETY: NSObject 不要求子类实现额外约束，本类不实现 Drop
        /// 按配置延迟响应并写入测试图片或文本负载的基准 provider
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        #[unsafe(super(NSObject))]
        #[ivars = BenchmarkProviderIvars]
        struct BenchmarkPasteboardProvider;

        // SAFETY: NSObjectProtocol 没有额外安全约束
        unsafe impl NSObjectProtocol for BenchmarkPasteboardProvider {}

        // SAFETY: 回调签名与 NSPasteboardItemDataProvider 协议一致
        unsafe impl NSPasteboardItemDataProvider for BenchmarkPasteboardProvider {
            /// 按配置延迟响应并写入测试图片或文本负载
            ///
            /// @param _pasteboard 发起请求的粘贴板
            /// @param item 当前粘贴板条目
            /// @param pasteboard_type 请求写入的数据类型
            #[unsafe(method(pasteboard:item:provideDataForType:))]
            fn provide_data_for_type(
                &self,
                _pasteboard: Option<&NSPasteboard>,
                item: &NSPasteboardItem,
                pasteboard_type: &NSPasteboardType,
            ) {
                self.ivars().invocations.fetch_add(1, Ordering::SeqCst);
                let delay_ms = self.ivars().delay_ms.load(Ordering::SeqCst);
                if delay_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_ms));
                }
                let png_bytes = self.ivars().png_bytes.load(Ordering::SeqCst);
                if png_bytes > 0 && pasteboard_type.to_string() == "public.png" {
                    let bytes = vec![0u8; png_bytes];
                    let data = NSData::with_bytes(&bytes);
                    let _ = item.setData_forType(&data, pasteboard_type);
                    return;
                }
                let payload = NSString::from_str(&self.ivars().payload);
                let _ = item.setString_forType(&payload, pasteboard_type);
            }
        }
    );

    impl BenchmarkPasteboardProvider {
        /// 创建可控制延迟和大体积负载的基准 provider
        ///
        /// @param ivars provider 计数、延迟与负载状态
        /// @return 可由 AppKit 保留的 provider 对象
        fn new(ivars: BenchmarkProviderIvars) -> Retained<Self> {
            let object = Self::alloc().set_ivars(ivars);
            unsafe { msg_send![super(object), init] }
        }
    }

    /// 真实 NSPasteboardItemDataProvider 回调必须发生在进程主线程
    fn provider_callback_records_process_main_thread() {
        let _session = begin_pasteboard_session(false);
        let invocations = Arc::new(AtomicUsize::new(0));
        let main_thread_invocations = Arc::new(AtomicUsize::new(0));
        let marker = format!("lumaclip-provider-{}", std::process::id());

        let server = MacPasteboardMainThread::new().expect("创建真实 NSPasteboard 主线程服务失败");
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        let item = NSPasteboardItem::new();
        let type_name = NSString::from_str("public.utf8-plain-text");
        let types = NSArray::from_retained_slice(&[type_name]);
        let provider = RecordingPasteboardProvider::new(RecordingProviderIvars {
            invocations: Arc::clone(&invocations),
            main_thread_invocations: Arc::clone(&main_thread_invocations),
            payload: marker.clone(),
        });
        let provider = ProtocolObject::from_retained(provider);
        assert!(
            item.setDataProvider_forTypes(&provider, &types),
            "NSPasteboardItem 应接受真实 data provider"
        );
        let objects = [ProtocolObject::from_retained(item)];
        let array = NSArray::from_retained_slice(&objects);
        assert!(
            pasteboard.writeObjects(&array),
            "写入 provider-backed NSPasteboardItem 失败"
        );

        let client = server.client();
        let worker = thread::spawn(move || client.poll_change());
        let snapshot = service_until_worker_finishes(server, worker)
            .expect("主线程桥接读取 provider-backed 粘贴板失败")
            .expect("监听器未检测到 provider-backed 内容变化");

        assert_eq!(snapshot.plain_text(), Some(marker.as_str()));
        let calls = invocations.load(Ordering::SeqCst);
        let main_calls = main_thread_invocations.load(Ordering::SeqCst);
        assert!(
            calls > 0,
            "NSPasteboardItemDataProvider 回调未被 AppKit 调用"
        );
        assert_eq!(
            main_calls, calls,
            "NSPasteboardItemDataProvider 回调不得在非主线程执行"
        );
        drop(provider);
    }

    /// 真实慢 provider 与 50 MiB 内容的主线程同步物化延迟基准
    fn provider_promise_latency_benchmark() {
        let _session = begin_pasteboard_session(false);
        let run_case = |type_name: &str,
                        payload: &str,
                        delay_ms: u64,
                        png_bytes: usize|
         -> (BenchmarkPollOutcome, Duration, Duration, usize) {
            let invocations = Arc::new(AtomicUsize::new(0));
            let delay = Arc::new(AtomicU64::new(delay_ms));
            let png_bytes_state = Arc::new(AtomicUsize::new(png_bytes));
            let server =
                MacPasteboardMainThread::new().expect("创建真实 NSPasteboard 主线程服务失败");
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            let item = NSPasteboardItem::new();
            let type_name = NSString::from_str(type_name);
            let types = NSArray::from_retained_slice(&[type_name]);
            let provider = BenchmarkPasteboardProvider::new(BenchmarkProviderIvars {
                invocations: Arc::clone(&invocations),
                delay_ms: Arc::clone(&delay),
                png_bytes: Arc::clone(&png_bytes_state),
                payload: payload.to_owned(),
            });
            let provider = ProtocolObject::from_retained(provider);
            assert!(
                item.setDataProvider_forTypes(&provider, &types),
                "NSPasteboardItem 应接受基准 data provider"
            );
            let objects = [ProtocolObject::from_retained(item)];
            let array = NSArray::from_retained_slice(&objects);
            let write_started = Instant::now();
            assert!(
                pasteboard.writeObjects(&array),
                "写入基准 provider-backed 粘贴板 item 失败"
            );
            let write_elapsed = write_started.elapsed();

            let client = server.client();
            let poll_started = Instant::now();
            let worker = thread::spawn(move || client.poll_change());
            let result = service_until_worker_finishes(server, worker);
            let poll_elapsed = poll_started.elapsed();
            let invocations = invocations.load(Ordering::SeqCst);
            drop(provider);
            (result, write_elapsed, poll_elapsed, invocations)
        };

        let slow_delay_ms = 150;
        let (slow_result, slow_write, slow_poll, slow_invocations) =
            run_case("public.utf8-plain-text", "slow-provider", slow_delay_ms, 0);
        let slow_snapshot = slow_result
            .expect("慢 provider 读取不应失败")
            .expect("慢 provider 应产生纯文本快照");
        assert_eq!(slow_snapshot.plain_text(), Some("slow-provider"));
        assert!(slow_invocations > 0, "慢 provider 回调必须被 AppKit 调用");
        let slow_total = slow_write + slow_poll;
        assert!(
            slow_total >= Duration::from_millis(slow_delay_ms),
            "同步 provider 延迟必须体现在主线程写入或读取耗时中：write={slow_write:?} poll={slow_poll:?}"
        );
        println!(
            "benchmark.macos_slow_provider_write_ms={:.3}",
            slow_write.as_secs_f64() * 1_000.0
        );
        println!(
            "benchmark.macos_slow_provider_poll_ms={:.3}",
            slow_poll.as_secs_f64() * 1_000.0
        );
        println!(
            "benchmark.macos_slow_provider_total_ms={:.3}",
            slow_total.as_secs_f64() * 1_000.0
        );

        let large_bytes = 50 * 1024 * 1024;
        let (large_result, large_write, large_poll, large_invocations) =
            run_case("public.png", "", 0, large_bytes);
        let large_error = large_result.expect_err("50 MiB 内容必须触发大小上限错误");
        assert_eq!(
            large_error.code,
            lumaclip_application::CLIPBOARD_SIZE_LIMIT_ERROR_CODE
        );
        assert!(
            large_invocations > 0,
            "50 MiB provider 回调必须被 AppKit 调用"
        );
        let large_total = large_write + large_poll;
        println!(
            "benchmark.macos_50mib_write_ms={:.3}",
            large_write.as_secs_f64() * 1_000.0
        );
        println!(
            "benchmark.macos_50mib_poll_ms={:.3}",
            large_poll.as_secs_f64() * 1_000.0
        );
        println!(
            "benchmark.macos_50mib_total_ms={:.3}",
            large_total.as_secs_f64() * 1_000.0
        );
    }

    /// 旧式 NSFilenamesPboardType 必须通过主线程 AppKit 属性列表直接读取
    fn legacy_filenames_pboard_type_reads_via_appkit_property_list() {
        let _session = begin_pasteboard_session(true);
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        let legacy_type = NSString::from_str("NSFilenamesPboardType");
        let types = NSArray::from_slice(&[&*legacy_type]);
        unsafe {
            pasteboard.declareTypes_owner(&types, None);
        }
        let raw_paths = [
            "legacy-line\nbreak.txt",
            " legacy-leading.txt",
            "legacy-trailing.txt ",
            "legacy-back\\slash.txt",
        ];
        let objects = raw_paths
            .iter()
            .map(|path| NSString::from_str(path))
            .collect::<Vec<_>>();
        let refs = objects.iter().map(|path| &**path).collect::<Vec<_>>();
        let array = NSArray::from_slice(&refs);
        let array_obj: Retained<AnyObject> = array.into();
        assert!(
            unsafe { pasteboard.setPropertyList_forType(&array_obj, &legacy_type) },
            "同进程写入旧式文件列表失败"
        );

        let mut clipboard = MacCommandClipboard;
        let snapshot = clipboard.next_change().expect("读取旧式文件列表失败");
        assert_eq!(snapshot.representations.len(), raw_paths.len());
        assert_eq!(snapshot.representations.groups().len(), raw_paths.len());
        for (representation, expected_name) in snapshot.representations.iter().zip(raw_paths) {
            assert!(
                matches!(representation, ClipboardRepresentation::File { name, .. } if name == expected_name),
                "旧式文件列表未保留原始名称 {expected_name:?}：{:?}",
                snapshot.representations
            );
        }
    }

    /// 主线程能力快照不得启动 osascript 等外部自动化命令
    fn main_thread_capabilities_snapshot_does_not_run_external_automation_probe() {
        let capabilities = MacCommandClipboard.capabilities();
        assert_eq!(
            capabilities.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteProbingInBackground,
            }
        );
    }

    /// 真实 helper 子进程生命周期观测状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[derive(Clone, Default)]
    struct HelperLifecycleState {
        /// 已启动的 helper 进程数量
        spawns: Arc<AtomicUsize>,
        /// 已调用 terminate_and_reap 的 helper 进程数量
        reaps: Arc<AtomicUsize>,
        /// 最近一次 helper 进程被回收的单调时刻
        last_reap_at: Arc<Mutex<Option<Instant>>>,
        /// 最近一次新 helper 进程启动的单调时刻
        last_spawn_at: Arc<Mutex<Option<Instant>>>,
        /// 监督层执行过的退避等待时长
        clock_sleeps: Arc<Mutex<Vec<Duration>>>,
    }

    /// 包装生产 stdio helper 工厂并记录真实进程生命周期
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct TrackingHelperFactory {
        /// 生产 stdio helper 进程工厂
        inner: StdioHelperProcessFactory,
        /// 生命周期观测状态
        state: HelperLifecycleState,
    }

    impl TrackingHelperFactory {
        /// 创建带生命周期观测的真实 stdio helper 工厂
        ///
        /// @param executable 真实 helper 可执行文件路径
        /// @param state 生命周期观测状态
        /// @return 包装后的进程工厂
        fn new(executable: &Path, state: HelperLifecycleState) -> Self {
            Self {
                inner: StdioHelperProcessFactory::new(executable),
                state,
            }
        }
    }

    impl HelperProcessFactory for TrackingHelperFactory {
        /// 启动真实 stdio helper 进程并记录启动时刻
        ///
        /// @return 可发送请求帧的真实 helper 进程包装
        /// @throws HelperErrorCode 子进程无法启动时返回
        fn spawn(&mut self) -> Result<Box<dyn HelperProcess>, HelperErrorCode> {
            let process = self.inner.spawn()?;
            self.state.spawns.fetch_add(1, Ordering::SeqCst);
            *self
                .state
                .last_spawn_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
            Ok(Box::new(TrackingHelperProcess {
                inner: process,
                state: self.state.clone(),
                reaped: false,
            }))
        }
    }

    /// 包装真实 stdio helper 进程并记录 terminate_and_reap 调用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct TrackingHelperProcess {
        /// 生产 stdio helper 进程
        inner: Box<dyn HelperProcess>,
        /// 生命周期观测状态
        state: HelperLifecycleState,
        /// 是否已经执行过终止回收
        reaped: bool,
    }

    impl HelperProcess for TrackingHelperProcess {
        /// 委托真实 helper 进程发送请求帧
        ///
        /// @param frame 待发送请求帧
        /// @return 真实管道写入结果
        /// @throws HelperTransportError 管道关闭或编码失败时返回
        fn send(&mut self, frame: &HelperFrame) -> Result<(), HelperTransportError> {
            self.inner.send(frame)
        }

        /// 委托真实 helper 进程等待响应帧
        ///
        /// @param timeout 等待上限
        /// @return 真实管道响应或接收错误
        /// @throws HelperReceiveError 超时、关闭或协议非法时返回
        fn recv_timeout(&mut self, timeout: Duration) -> Result<HelperFrame, HelperReceiveError> {
            self.inner.recv_timeout(timeout)
        }

        /// 终止并回收真实 helper 子进程并记录唯一一次回收
        fn terminate_and_reap(&mut self) {
            if self.reaped {
                return;
            }
            self.reaped = true;
            self.inner.terminate_and_reap();
            *self
                .state
                .last_reap_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
            self.state.reaps.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for TrackingHelperProcess {
        /// 在进程包装析构时确保真实 helper 被回收
        fn drop(&mut self) {
            self.terminate_and_reap();
        }
    }

    /// 包装生产单调时钟并记录监督层退避等待
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct TrackingHelperClock {
        /// 生产单调时钟
        inner: MonotonicHelperClock,
        /// 生命周期观测状态
        state: HelperLifecycleState,
    }

    impl TrackingHelperClock {
        /// 创建带退避观测的生产单调时钟包装
        ///
        /// @param state 生命周期观测状态
        /// @return 包装后的单调时钟
        fn new(state: HelperLifecycleState) -> Self {
            Self {
                inner: MonotonicHelperClock::default(),
                state,
            }
        }
    }

    impl HelperClock for TrackingHelperClock {
        /// 返回真实单调时钟当前值
        ///
        /// @return 自时钟起点以来的时长
        fn now(&mut self) -> Duration {
            self.inner.now()
        }

        /// 记录并执行真实退避等待
        ///
        /// @param duration 本次等待时长
        fn sleep(&mut self, duration: Duration) {
            self.state
                .clock_sleeps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(duration);
            self.inner.sleep(duration);
        }
    }

    /// 确保测试失败或 panic 时回收真实剪贴板 worker 线程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct ClipboardWorkerGuard {
        /// 真实剪贴板 I/O worker 句柄
        worker: Option<ClipboardIoWorker>,
    }

    impl ClipboardWorkerGuard {
        /// 创建真实剪贴板 worker 清理守卫
        ///
        /// @param worker 已启动的真实剪贴板 worker
        /// @return 持有 worker 的守卫
        fn new(worker: ClipboardIoWorker) -> Self {
            Self {
                worker: Some(worker),
            }
        }

        /// 返回当前存活的真实 worker 引用
        ///
        /// @return worker 引用
        /// @throws Panic worker 已被停止时触发
        fn worker(&self) -> &ClipboardIoWorker {
            self.worker.as_ref().expect("剪贴板 worker 已经停止")
        }

        /// 请求 worker 关闭并等待线程退出
        ///
        /// @return worker 正常退出时返回 Ok
        /// @throws ClipboardWorkerError 工作线程异常退出时返回
        fn stop(&mut self) -> Result<(), ClipboardWorkerError> {
            let Some(worker) = self.worker.take() else {
                return Ok(());
            };
            let _ = worker.request_shutdown();
            worker.join()
        }
    }

    impl Drop for ClipboardWorkerGuard {
        /// 在守卫析构时确保真实 worker 线程退出
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    /// 主线程心跳间隔记录器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct HeartbeatMonitor {
        /// 上一次心跳时刻
        last_tick: Instant,
        /// 已记录的最大心跳间隔
        max_interval: Duration,
        /// 已记录的心跳次数
        ticks: usize,
    }

    impl HeartbeatMonitor {
        /// 创建从当前时刻开始记录的心跳监控器
        ///
        /// @return 新的心跳监控器
        fn new() -> Self {
            Self {
                last_tick: Instant::now(),
                max_interval: Duration::ZERO,
                ticks: 0,
            }
        }

        /// 记录一次主线程心跳并更新最大间隔
        fn tick(&mut self) {
            let now = Instant::now();
            let interval = now.saturating_duration_since(self.last_tick);
            self.max_interval = self.max_interval.max(interval);
            self.last_tick = now;
            self.ticks = self.ticks.saturating_add(1);
        }

        /// 返回已记录的最大心跳间隔
        ///
        /// @return 最大心跳间隔
        fn max_interval(&self) -> Duration {
            self.max_interval
        }

        /// 返回已记录的心跳次数
        ///
        /// @return 心跳次数
        fn ticks(&self) -> usize {
            self.ticks
        }
    }

    /// 返回可写的 Swift 模块缓存目录
    ///
    /// @return 优先复用环境中的模块缓存目录，否则使用系统临时目录下的共享缓存
    fn swift_module_cache_path() -> PathBuf {
        std::env::var_os("CLANG_MODULE_CACHE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("lumaclip-swift-module-cache"))
    }

    /// 在 Swift provider 初始化完成前保护已启动的子进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct PendingSwiftChild {
        /// 尚未移交的 Swift 子进程
        child: Option<Child>,
    }

    impl PendingSwiftChild {
        /// 接管刚启动的 Swift 子进程
        ///
        /// @param child 刚启动的 Swift 子进程
        /// @return 初始化阶段清理守卫
        fn new(child: Child) -> Self {
            Self { child: Some(child) }
        }

        /// 返回待移交的子进程可变引用
        ///
        /// @return 子进程可变引用
        /// @throws Panic 子进程已经被移交时触发
        fn child_mut(&mut self) -> &mut Child {
            self.child.as_mut().expect("Swift 子进程已经移交")
        }

        /// 解除初始化守卫并移交子进程所有权
        ///
        /// @return 已启动的 Swift 子进程
        /// @throws Panic 子进程不存在时触发
        fn take(mut self) -> Child {
            self.child.take().expect("Swift 子进程不存在")
        }
    }

    impl Drop for PendingSwiftChild {
        /// 在初始化提前失败或 panic 时终止并回收 Swift 子进程
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// 独立 Swift provider 子进程
    ///
    /// 该进程在自身主 RunLoop 中持有 NSPasteboardItemDataProvider，使 helper 读取
    /// promised data 时真实阻塞在跨进程 AppKit fulfillment
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct SwiftProvider {
        /// Swift 子进程句柄
        child: Child,
        /// 已收集的标准输出行
        lines: Arc<Mutex<Vec<String>>>,
        /// 已收集的标准错误输出
        stderr: Arc<Mutex<String>>,
        /// 标准输出读取线程
        stdout_reader: Option<thread::JoinHandle<()>>,
        /// 标准错误读取线程
        stderr_reader: Option<thread::JoinHandle<()>>,
    }

    impl SwiftProvider {
        /// 启动独立 Swift provider 进程并等待 READY 标记
        ///
        /// @param payload provider 提供的纯文本内容
        /// @param delay_ms provideDataForType 回调内的阻塞毫秒数
        /// @return 已进入主 RunLoop 且就绪的 provider 子进程
        /// @throws Panic Swift 启动失败、提前退出或等待就绪超时时触发
        fn spawn(payload: &str, delay_ms: u64) -> Self {
            let swift_cache = swift_module_cache_path();
            std::fs::create_dir_all(&swift_cache).expect("创建 Swift 模块缓存目录失败");
            let payload_base64 =
                base64::engine::general_purpose::STANDARD.encode(payload.as_bytes());
            let script = SWIFT_PROVIDER_SCRIPT
                .replace("__PAYLOAD_BASE64__", &payload_base64)
                .replace("__DELAY_MS__", &delay_ms.to_string());
            let child = Command::new("swift")
                .arg("-e")
                .arg(&script)
                .env("CLANG_MODULE_CACHE_PATH", &swift_cache)
                .env("SWIFT_MODULECACHE_PATH", &swift_cache)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("启动独立 Swift provider 进程失败");
            let mut pending_child = PendingSwiftChild::new(child);
            let Some(stdout) = pending_child.child_mut().stdout.take() else {
                panic!("独立 Swift provider 缺少标准输出管道");
            };
            let Some(stderr) = pending_child.child_mut().stderr.take() else {
                panic!("独立 Swift provider 缺少标准错误管道");
            };
            let lines = Arc::new(Mutex::new(Vec::new()));
            let reader_lines = Arc::clone(&lines);
            let stdout_reader = thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let line = line.trim().to_owned();
                    if !line.is_empty() {
                        reader_lines
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(line);
                    }
                }
            });
            let stderr_buffer = Arc::new(Mutex::new(String::new()));
            let reader_stderr = Arc::clone(&stderr_buffer);
            let stderr_reader = thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut output = String::new();
                let _ = reader.read_to_string(&mut output);
                reader_stderr
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_str(&output);
            });
            let child = pending_child.take();
            let mut provider = Self {
                child,
                lines,
                stderr: stderr_buffer,
                stdout_reader: Some(stdout_reader),
                stderr_reader: Some(stderr_reader),
            };
            provider.wait_until_ready(Duration::from_secs(60));
            provider
        }

        /// 等待 Swift 进程输出 READY 标记
        ///
        /// @param timeout 等待就绪的最长时间
        /// @throws Panic 子进程提前退出、写入失败或等待超时时触发
        fn wait_until_ready(&mut self, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            loop {
                let lines = self.line_snapshot();
                if lines.iter().any(|line| line.starts_with("READY")) {
                    return;
                }
                if lines.iter().any(|line| {
                    line.starts_with("WRITE_FAILED") || line.starts_with("PAYLOAD_DECODE_FAILED")
                }) {
                    self.fail_with_diagnostics("独立 Swift provider 写入失败");
                }
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        self.fail_with_diagnostics(&format!(
                            "独立 Swift provider 提前退出：{status:?}"
                        ));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.fail_with_diagnostics(&format!(
                            "检查独立 Swift provider 状态失败：{error}"
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    self.fail_with_diagnostics("等待独立 Swift provider 就绪超时");
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// 返回当前已收集的 Swift 标准输出行副本
        ///
        /// @return 标准输出行列表
        fn line_snapshot(&self) -> Vec<String> {
            self.lines
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        /// 判断是否已收集到指定前缀的输出行
        ///
        /// @param prefix 行前缀
        /// @return 存在匹配行时返回 true
        fn has_line_prefix(&self, prefix: &str) -> bool {
            self.lines
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|line| line.starts_with(prefix))
        }

        /// 在限定时间内等待指定前缀的输出行
        ///
        /// @param prefix 行前缀
        /// @param timeout 等待上限
        /// @return 在超时前观察到匹配行时返回 true
        fn wait_for_line_prefix(&self, prefix: &str, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                if self.has_line_prefix(prefix) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// 终止并回收 Swift 子进程和读取线程后带诊断信息触发 panic
        ///
        /// @param reason 失败原因
        /// @throws Panic 总是触发
        fn fail_with_diagnostics(&mut self, reason: &str) -> ! {
            let _ = self.child.kill();
            let status = self.child.wait().ok();
            if let Some(reader) = self.stdout_reader.take() {
                let _ = reader.join();
            }
            if let Some(reader) = self.stderr_reader.take() {
                let _ = reader.join();
            }
            let lines = self.line_snapshot();
            let stderr = self
                .stderr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            panic!("{reason}，status={status:?}，stdout={lines:?}，stderr={stderr:?}");
        }
    }

    impl Drop for SwiftProvider {
        /// 在 provider 守卫析构时终止并回收 Swift 子进程
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(reader) = self.stdout_reader.take() {
                let _ = reader.join();
            }
            if let Some(reader) = self.stderr_reader.take() {
                let _ = reader.join();
            }
        }
    }

    /// 创建测试用纯文本历史条目
    ///
    /// @param text 纯文本正文
    /// @return 可用于真实写回的历史条目
    fn helper_clip_record(text: &str) -> ClipRecord {
        ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: text.to_owned(),
            plain_text: Some(text.to_owned()),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 以约 1ms 心跳间隔等待匹配的 worker 完成事件
    ///
    /// @param worker 真实剪贴板 I/O worker
    /// @param heartbeat 主线程心跳监控器
    /// @param timeout 等待上限
    /// @param description 超时诊断描述
    /// @param predicate 目标事件判定函数
    /// @return 匹配事件与等待耗时
    /// @throws Panic 等待超时、worker 通道关闭或事件不匹配时触发
    fn wait_for_worker_event<F>(
        worker: &ClipboardIoWorker,
        heartbeat: &mut HeartbeatMonitor,
        timeout: Duration,
        description: &str,
        predicate: F,
    ) -> (ClipboardWorkerEvent, Duration)
    where
        F: Fn(&ClipboardWorkerEvent) -> bool,
    {
        let started = Instant::now();
        let deadline = started + timeout;
        loop {
            heartbeat.tick();
            if let Some(event) = worker
                .try_recv_event()
                .expect("读取剪贴板 worker 完成事件失败")
            {
                if predicate(&event) {
                    return (event, started.elapsed());
                }
            }
            if Instant::now() >= deadline {
                panic!("等待 {description} 超时（{} ms）", timeout.as_millis());
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// 真实 helper 在慢 provider 与挂死 provider 下保持主线程心跳并完成超时恢复
    ///
    /// @throws Panic 真实粘贴板、helper、provider 或超时恢复任一断言失败时触发
    fn real_helper_slow_and_hung_provider_reads_do_not_block_main_thread() {
        let _session = begin_pasteboard_session(true);
        let lifecycle = HelperLifecycleState::default();
        let helper = MacPasteboardHelperClipboard::new(
            TrackingHelperFactory::new(
                Path::new(env!("CARGO_BIN_EXE_lumaclip-macos-pasteboard-helper")),
                lifecycle.clone(),
            ),
            TrackingHelperClock::new(lifecycle.clone()),
            HelperTimeouts::default(),
        );
        let pause_gate = ClipboardPauseGate::new();
        let observer = MacTextCapture::new(helper.clone());
        let clipboard = MacTextClipboardAdapter::new(helper.clone());
        let worker = ClipboardIoWorker::spawn(observer, clipboard, pause_gate)
            .expect("启动真实 macOS 剪贴板 worker 失败");
        let mut worker = ClipboardWorkerGuard::new(worker);

        let mut baseline_heartbeat = HeartbeatMonitor::new();
        wait_for_worker_event(
            worker.worker(),
            &mut baseline_heartbeat,
            Duration::from_secs(5),
            "helper 初始 changeCount 基线",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::PollCompleted {
                        result: Ok(ClipboardPollResult::Idle),
                        ..
                    }
                )
            },
        );
        let baseline_diagnostics = helper.diagnostics();
        let baseline_spawns = lifecycle.spawns.load(Ordering::SeqCst);
        let baseline_reaps = lifecycle.reaps.load(Ordering::SeqCst);
        assert!(
            baseline_diagnostics.generation >= 1,
            "基线轮询通过后应至少存在一代 helper：{baseline_diagnostics:?}"
        );
        assert!(
            baseline_spawns >= 1,
            "基线轮询通过后应至少启动过一个 helper 进程"
        );
        assert!(
            baseline_reaps < baseline_spawns,
            "基线轮询通过后必须仍有存活 helper：spawns={baseline_spawns} reaps={baseline_reaps}"
        );

        let slow_marker = format!("lumaclip-slow-provider-{}", std::process::id());
        let slow_delay_ms = 150;
        let slow_provider = SwiftProvider::spawn(&slow_marker, slow_delay_ms);
        let mut slow_heartbeat = HeartbeatMonitor::new();
        let (slow_event, slow_elapsed) = wait_for_worker_event(
            worker.worker(),
            &mut slow_heartbeat,
            Duration::from_secs(5),
            "慢 provider 完整快照",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::PollCompleted {
                        result: Ok(ClipboardPollResult::Observed { observation, .. }),
                        ..
                    } if observation.plain_text() == slow_marker.as_str()
                )
            },
        );
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Observed { observation, .. }),
            ..
        } = slow_event
        else {
            panic!("慢 provider 应返回完整观察结果");
        };
        assert_eq!(
            observation
                .representations
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec![ClipboardRepresentation::PlainText(slow_marker.clone())],
            "慢 provider 快照应完整包含纯文本表示"
        );
        assert_eq!(
            observation.representations.groups().len(),
            1,
            "慢 provider 快照应保留单个 item 分组"
        );
        assert!(
            slow_provider.wait_for_line_prefix("CALLBACK_BEGIN", Duration::from_secs(1)),
            "慢 provider 未收到 AppKit fulfillment 回调：{:?}",
            slow_provider.line_snapshot()
        );
        assert!(
            slow_provider.wait_for_line_prefix("CALLBACK_END", Duration::from_secs(1)),
            "慢 provider 回调应已完成：{:?}",
            slow_provider.line_snapshot()
        );
        assert!(
            slow_provider.has_line_prefix("CALLBACK_BEGIN main=true"),
            "慢 provider 回调必须在 Swift 主线程执行：{:?}",
            slow_provider.line_snapshot()
        );
        assert!(
            slow_elapsed >= Duration::from_millis(slow_delay_ms - 30),
            "慢 provider 读取耗时 {slow_elapsed:?} 未覆盖配置的 {slow_delay_ms}ms 阻塞"
        );
        assert!(
            slow_elapsed < Duration::from_millis(900),
            "慢 provider 应在默认 ReadSnapshot 超时前返回，实际耗时 {slow_elapsed:?}"
        );
        let slow_max_heartbeat = slow_heartbeat.max_interval();
        assert!(
            slow_max_heartbeat < MAX_MAIN_THREAD_HEARTBEAT,
            "慢 provider 读取期间主线程心跳最大间隔 {slow_max_heartbeat:?} 超过上限 {MAX_MAIN_THREAD_HEARTBEAT:?}"
        );
        assert!(
            slow_heartbeat.ticks() > 10,
            "主线程应以约 1ms 间隔持续轮询，实际仅 {} 次",
            slow_heartbeat.ticks()
        );
        println!(
            "macos_helper_slow_provider_ms={:.3}",
            slow_elapsed.as_secs_f64() * 1_000.0
        );
        println!(
            "macos_helper_slow_max_heartbeat_ms={:.3}",
            slow_max_heartbeat.as_secs_f64() * 1_000.0
        );
        drop(slow_provider);

        let pre_timeout_started_at = Instant::now();
        let pre_timeout_diagnostics = helper.diagnostics();
        let pre_timeout_spawns = lifecycle.spawns.load(Ordering::SeqCst);
        let pre_timeout_reaps = lifecycle.reaps.load(Ordering::SeqCst);
        let pre_timeout_sleeps = lifecycle
            .clock_sleeps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        let hung_marker = format!("lumaclip-hung-provider-{}", std::process::id());
        let hung_delay_ms = 10_000;
        let hung_provider = SwiftProvider::spawn(&hung_marker, hung_delay_ms);
        let mut hung_heartbeat = HeartbeatMonitor::new();
        let (hung_event, hung_elapsed) = wait_for_worker_event(
            worker.worker(),
            &mut hung_heartbeat,
            Duration::from_secs(5),
            "挂死 provider 触发 ReadSnapshot 超时",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::PollCompleted {
                        result: Err(error),
                        ..
                    } if error.error.code == HelperErrorCode::HelperTimedOut.as_str()
                )
            },
        );
        let timeout_observed_at = Instant::now();
        let ClipboardWorkerEvent::PollCompleted {
            result: Err(timeout_error),
            platform_revision,
            ..
        } = hung_event
        else {
            panic!("挂死 provider 应返回稳定超时错误");
        };
        assert_eq!(
            timeout_error.error.code,
            HelperErrorCode::HelperTimedOut.as_str(),
            "挂死 provider 必须产生稳定 helper 超时错误"
        );
        assert!(
            timeout_error.change_observed,
            "挂死 provider 读取失败前已经观察到粘贴板变化"
        );
        assert!(
            hung_elapsed >= Duration::from_millis(900),
            "挂死 provider 应在约 1s 的 ReadSnapshot 超时后返回，实际耗时 {hung_elapsed:?}"
        );
        assert!(
            hung_elapsed < Duration::from_millis(3_000),
            "挂死 provider 超时测试耗时过长：{hung_elapsed:?}"
        );
        let hung_max_heartbeat = hung_heartbeat.max_interval();
        assert!(
            hung_max_heartbeat < MAX_MAIN_THREAD_HEARTBEAT,
            "挂死 provider 读取期间主线程心跳最大间隔 {hung_max_heartbeat:?} 超过上限 {MAX_MAIN_THREAD_HEARTBEAT:?}"
        );
        assert!(
            hung_heartbeat.ticks() > 100,
            "挂死 provider 等待期间主线程应以约 1ms 间隔持续轮询，实际仅 {} 次",
            hung_heartbeat.ticks()
        );
        let hung_lines = hung_provider.line_snapshot();
        assert!(
            hung_lines
                .iter()
                .any(|line| line.starts_with("CALLBACK_BEGIN main=true")),
            "挂死 provider 的 AppKit fulfillment 回调必须已在 Swift 主线程开始：{hung_lines:?}"
        );
        assert!(
            !hung_lines
                .iter()
                .any(|line| line.starts_with("CALLBACK_END")),
            "helper 应在挂死 provider fulfillment 完成前超时：{hung_lines:?}"
        );
        let after_timeout = helper.diagnostics();
        let reaps_after_timeout = lifecycle.reaps.load(Ordering::SeqCst);
        let spawns_after_timeout = lifecycle.spawns.load(Ordering::SeqCst);
        assert!(
            after_timeout.restart_count > pre_timeout_diagnostics.restart_count,
            "ReadSnapshot 超时后必须新增一次 helper 重启计划：before={pre_timeout_diagnostics:?} after={after_timeout:?}"
        );
        assert_eq!(
            after_timeout.last_timeout,
            Some(HelperOperation::ReadSnapshot),
            "监督层应记录 ReadSnapshot 超时"
        );
        assert_eq!(
            after_timeout.quarantined_change_count, platform_revision,
            "失败变化版本应进入隔离状态"
        );
        assert_eq!(
            after_timeout.generation, pre_timeout_diagnostics.generation,
            "超时回收当前 helper 后、恢复请求前代次不应推进"
        );
        assert!(
            reaps_after_timeout > pre_timeout_reaps,
            "超时后生产监督路径必须新增 terminate_and_reap 回收：before={pre_timeout_reaps} after={reaps_after_timeout}"
        );
        assert_eq!(
            spawns_after_timeout, pre_timeout_spawns,
            "超时完成但恢复请求尚未发起时不应提前启动新 helper"
        );
        println!(
            "macos_helper_timeout_generation={}",
            after_timeout.generation
        );
        println!(
            "macos_helper_timeout_restart_count={}",
            after_timeout.restart_count
        );
        println!("macos_helper_reaps_after_timeout={}", reaps_after_timeout);
        println!(
            "macos_helper_hung_provider_timeout_ms={:.3}",
            hung_elapsed.as_secs_f64() * 1_000.0
        );
        println!(
            "macos_helper_hung_max_heartbeat_ms={:.3}",
            hung_max_heartbeat.as_secs_f64() * 1_000.0
        );

        drop(hung_provider);

        worker
            .worker()
            .begin_write_fence(1)
            .expect("建立恢复写回栅栏失败");
        let mut recovery_heartbeat = HeartbeatMonitor::new();
        wait_for_worker_event(
            worker.worker(),
            &mut recovery_heartbeat,
            Duration::from_secs(2),
            "恢复写回栅栏就绪",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::WriteFenceReady { request_id: 1 }
                )
            },
        );
        let recovery_marker = format!("lumaclip-helper-recovery-{}", std::process::id());
        let recovery_record = helper_clip_record(&recovery_marker);
        let recovery_representations =
            ClipboardRepresentations::from_plain_text(recovery_marker.clone());
        worker
            .worker()
            .write_within_fence(
                1,
                recovery_record,
                recovery_representations.clone(),
                PasteMode::Default,
            )
            .expect("提交恢复文本写回失败");
        let (write_event, _) = wait_for_worker_event(
            worker.worker(),
            &mut recovery_heartbeat,
            Duration::from_secs(5),
            "退避后新 helper 完成文本写回",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::WriteCompleted { request_id: 1, .. }
                )
            },
        );
        let ClipboardWorkerEvent::WriteCompleted { token, .. } = write_event else {
            panic!("恢复写回应返回 WriteCompleted");
        };
        assert!(
            token.write_revision.is_some(),
            "helper 写回应返回精确变化版本"
        );
        assert_eq!(
            token.representations, recovery_representations,
            "写回令牌应保留恢复文本表示"
        );
        let (recovery_event, _) = wait_for_worker_event(
            worker.worker(),
            &mut recovery_heartbeat,
            Duration::from_secs(5),
            "新 helper 代次读取恢复文本",
            |event| {
                matches!(
                    event,
                    ClipboardWorkerEvent::PollCompleted {
                        result: Ok(ClipboardPollResult::Observed { observation, .. }),
                        ..
                    } if observation.plain_text() == recovery_marker.as_str()
                )
            },
        );
        let ClipboardWorkerEvent::PollCompleted {
            result: Ok(ClipboardPollResult::Observed { observation, .. }),
            ..
        } = recovery_event
        else {
            panic!("新 helper 代次应读到恢复文本");
        };
        assert_eq!(
            observation
                .representations
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec![ClipboardRepresentation::PlainText(recovery_marker.clone())],
            "恢复后的普通文本快照应完整一致"
        );
        assert_eq!(
            observation.representations.groups().len(),
            1,
            "恢复后的普通文本快照应保留单个 item 分组"
        );
        let recovery_max_heartbeat = recovery_heartbeat.max_interval();
        assert!(
            recovery_max_heartbeat < MAX_MAIN_THREAD_HEARTBEAT,
            "退避重启期间主线程心跳最大间隔 {recovery_max_heartbeat:?} 超过上限 {MAX_MAIN_THREAD_HEARTBEAT:?}"
        );
        let after_recovery = helper.diagnostics();
        assert!(
            after_recovery.generation > after_timeout.generation,
            "恢复请求应启动新的 helper 代次：before={after_timeout:?} after={after_recovery:?}"
        );
        assert!(
            after_recovery.restart_count >= after_timeout.restart_count,
            "恢复后重启计数不应回退：before={after_timeout:?} after={after_recovery:?}"
        );
        assert!(
            lifecycle.spawns.load(Ordering::SeqCst) > pre_timeout_spawns,
            "恢复请求必须启动新的 helper 进程：before={pre_timeout_spawns} after={}",
            lifecycle.spawns.load(Ordering::SeqCst)
        );
        assert_eq!(
            after_recovery.last_write_revision, token.write_revision,
            "诊断快照应保留精确写回版本"
        );
        assert_eq!(
            after_recovery.last_timeout, None,
            "成功恢复请求应清除最近超时标记"
        );
        let reaped_at = (*lifecycle
            .last_reap_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
        .expect("超时后应记录 helper 回收时间");
        assert!(
            reaped_at >= pre_timeout_started_at,
            "最近一次 helper 回收必须来自本次挂死超时：reaped_at={reaped_at:?} phase_start={pre_timeout_started_at:?}"
        );
        let spawned_at = (*lifecycle
            .last_spawn_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
        .expect("恢复后应记录新 helper 启动时间");
        assert!(
            spawned_at.duration_since(reaped_at)
                >= Duration::from_millis(HELPER_RESTART_BACKOFF_MS[0].saturating_sub(10)),
            "新 helper 应在首次退避窗口后启动：reaped_at={reaped_at:?} spawned_at={spawned_at:?}"
        );
        let sleeps = lifecycle
            .clock_sleeps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let recovery_sleeps = sleeps.get(pre_timeout_sleeps..).unwrap_or(&[]);
        assert!(
            recovery_sleeps.iter().any(|duration| {
                *duration > Duration::ZERO
                    && *duration <= Duration::from_millis(HELPER_RESTART_BACKOFF_MS[0])
            }),
            "恢复请求应真实经历监督层退避等待，基线等待数={pre_timeout_sleeps} 全部记录={sleeps:?}"
        );
        println!(
            "macos_helper_recovery_generation={}",
            after_recovery.generation
        );
        println!(
            "macos_helper_recovery_restart_count={}",
            after_recovery.restart_count
        );
        println!(
            "macos_helper_recovery_max_heartbeat_ms={:.3}",
            recovery_max_heartbeat.as_secs_f64() * 1_000.0
        );
        println!(
            "macos_helper_restart_delay_ms={:.3}",
            spawned_at.duration_since(reaped_at).as_secs_f64() * 1_000.0
        );
        println!(
            "macos_helper_backoff_sleep_ms={:?}",
            sleeps
                .iter()
                .map(|duration| duration.as_secs_f64() * 1_000.0)
                .collect::<Vec<_>>()
        );
        assert!(
            timeout_observed_at.elapsed() < Duration::from_secs(10),
            "恢复流程总耗时超出预期"
        );

        worker.stop().expect("关闭真实剪贴板 worker 失败");
        helper.shutdown().expect("关闭真实 helper 失败");
        assert_eq!(
            lifecycle.reaps.load(Ordering::SeqCst),
            lifecycle.spawns.load(Ordering::SeqCst),
            "测试结束时所有 helper 进程都必须被 kill/wait 回收"
        );
        println!(
            "macos_helper_final_spawns={} macos_helper_final_reaps={}",
            lifecycle.spawns.load(Ordering::SeqCst),
            lifecycle.reaps.load(Ordering::SeqCst)
        );
    }

    /// 单条真实平台测试的运行描述
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct PlatformTest {
        /// 测试过滤使用的稳定名称
        name: &'static str,
        /// 是否默认跳过，仅在显式 `--ignored` 时执行
        ignored: bool,
        /// 在进程主线程执行的用例函数
        run: fn(),
    }

    /// 返回全部真实平台测试注册表
    ///
    /// @return 按固定顺序排列的测试描述
    fn platform_tests() -> &'static [PlatformTest] {
        &[
            PlatformTest {
                name: "test_harness_runs_on_process_main_thread",
                ignored: false,
                run: test_harness_runs_on_process_main_thread,
            },
            PlatformTest {
                name: "explicit_real_pasteboard_run_fails_without_native_pasteboard",
                ignored: false,
                run: explicit_real_pasteboard_run_fails_without_native_pasteboard,
            },
            PlatformTest {
                name: "explicit_real_pasteboard_run_fails_without_required_swift",
                ignored: false,
                run: explicit_real_pasteboard_run_fails_without_required_swift,
            },
            PlatformTest {
                name: "explicit_real_pasteboard_run_accepts_ready_capabilities",
                ignored: false,
                run: explicit_real_pasteboard_run_accepts_ready_capabilities,
            },
            PlatformTest {
                name: "plain_text_writeback_is_visible_to_another_process",
                ignored: true,
                run: plain_text_writeback_is_visible_to_another_process,
            },
            PlatformTest {
                name: "change_listener_detects_real_pasteboard_change",
                ignored: true,
                run: change_listener_detects_real_pasteboard_change,
            },
            PlatformTest {
                name: "change_listener_keeps_change_count_and_sensitive_state_per_snapshot",
                ignored: true,
                run: change_listener_keeps_change_count_and_sensitive_state_per_snapshot,
            },
            PlatformTest {
                name: "rich_writeback_keeps_plain_text_and_html_for_other_processes",
                ignored: true,
                run: rich_writeback_keeps_plain_text_and_html_for_other_processes,
            },
            PlatformTest {
                name: "image_writeback_is_visible_to_another_process",
                ignored: true,
                run: image_writeback_is_visible_to_another_process,
            },
            PlatformTest {
                name: "rich_text_writeback_is_visible_to_another_process",
                ignored: true,
                run: rich_text_writeback_is_visible_to_another_process,
            },
            PlatformTest {
                name: "multiple_same_kind_representations_roundtrip_through_real_pasteboard",
                ignored: true,
                run: multiple_same_kind_representations_roundtrip_through_real_pasteboard,
            },
            PlatformTest {
                name: "sensitive_pasteboard_marker_is_detected_from_real_pasteboard",
                ignored: true,
                run: sensitive_pasteboard_marker_is_detected_from_real_pasteboard,
            },
            PlatformTest {
                name: "can_include_in_clipboard_history_marker_respects_value",
                ignored: true,
                run: can_include_in_clipboard_history_marker_respects_value,
            },
            PlatformTest {
                name: "file_and_uri_representations_roundtrip_through_real_pasteboard",
                ignored: true,
                run: file_and_uri_representations_roundtrip_through_real_pasteboard,
            },
            PlatformTest {
                name: "image_only_change_listener_reads_real_png_without_plain_text",
                ignored: true,
                run: image_only_change_listener_reads_real_png_without_plain_text,
            },
            PlatformTest {
                name: "independent_png_and_tiff_items_roundtrip_preserve_item_boundaries",
                ignored: true,
                run: independent_png_and_tiff_items_roundtrip_preserve_item_boundaries,
            },
            PlatformTest {
                name: "independent_html_and_rtf_items_roundtrip_preserve_item_boundaries",
                ignored: true,
                run: independent_html_and_rtf_items_roundtrip_preserve_item_boundaries,
            },
            PlatformTest {
                name: "change_listener_starts_at_current_pasteboard_count",
                ignored: true,
                run: change_listener_starts_at_current_pasteboard_count,
            },
            PlatformTest {
                name: "provider_callback_records_process_main_thread",
                ignored: true,
                run: provider_callback_records_process_main_thread,
            },
            PlatformTest {
                name: "provider_promise_latency_benchmark",
                ignored: true,
                run: provider_promise_latency_benchmark,
            },
            PlatformTest {
                name: "real_helper_slow_and_hung_provider_reads_do_not_block_main_thread",
                ignored: true,
                run: real_helper_slow_and_hung_provider_reads_do_not_block_main_thread,
            },
            PlatformTest {
                name: "legacy_filenames_pboard_type_reads_via_appkit_property_list",
                ignored: true,
                run: legacy_filenames_pboard_type_reads_via_appkit_property_list,
            },
            PlatformTest {
                name: "main_thread_capabilities_snapshot_does_not_run_external_automation_probe",
                ignored: true,
                run: main_thread_capabilities_snapshot_does_not_run_external_automation_probe,
            },
        ]
    }

    /// 解析测试参数并在进程主线程串行运行真实平台用例
    ///
    /// 测试覆盖真实 AppKit 主线程约束，因此忽略 libtest 的测试线程数量并始终在主线程执行
    pub fn run() {
        let mut filters = Vec::new();
        let mut ignored_only = false;
        let mut include_ignored = false;
        let mut list = false;
        let mut exact = false;
        let mut arguments = std::env::args().skip(1);
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--ignored" => ignored_only = true,
                "--include-ignored" => include_ignored = true,
                "--list" => list = true,
                "--exact" => exact = true,
                "--test-threads" => {
                    let _ = arguments.next();
                }
                _ if argument.starts_with("--test-threads=") => {}
                _ if argument.starts_with("--") => {}
                _ => filters.push(argument),
            }
        }

        let tests = platform_tests();
        if list {
            for test in tests {
                println!("{}: test", test.name);
            }
            return;
        }

        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut ignored = 0usize;
        for test in tests {
            let matches_filter = filters.is_empty()
                || filters.iter().any(|filter| {
                    if exact {
                        test.name == filter.as_str()
                    } else {
                        test.name.contains(filter.as_str())
                    }
                });
            if !matches_filter {
                continue;
            }
            let should_run = if include_ignored {
                true
            } else if ignored_only {
                test.ignored
            } else {
                !test.ignored
            };
            if !should_run {
                if !ignored_only && test.ignored {
                    println!("test {} ... ignored", test.name);
                    ignored += 1;
                }
                continue;
            }
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test.run));
            match outcome {
                Ok(()) => {
                    println!("test {} ... ok", test.name);
                    passed += 1;
                }
                Err(payload) => {
                    failed += 1;
                    println!("test {} ... FAILED", test.name);
                    let message = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| {
                            payload
                                .downcast_ref::<&str>()
                                .map(|value| (*value).to_owned())
                        })
                        .unwrap_or_default();
                    if !message.is_empty() {
                        eprintln!("{}: {}", test.name, message);
                    }
                }
            }
        }
        println!(
            "\ntest result: {}. {} passed; {} failed; {} ignored",
            if failed == 0 { "ok" } else { "FAILED" },
            passed,
            failed,
            ignored
        );
        if failed > 0 {
            std::process::exit(1);
        }
    }
}
