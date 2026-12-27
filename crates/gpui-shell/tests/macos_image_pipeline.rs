//! macOS 真实图片剪切板到宿主投影的端到端验收
//!
//! 该测试在真实 `NSPasteboard` 写入一张大图，再经过生产 helper 子进程、
//! `ClipboardIoWorker`、`CaptureStorageActor`、`AsyncThumbnailStore` 和
//! `AsyncResidentHost`，校验后台缩略图生成、Library 完整图片表示与宿主 tick 停顿
//!
//! 真实桌面用例默认标记为 ignored；使用 `--ignored --exact` 显式运行时必须能访问
//! 真实 `NSPasteboard`、运行 `/usr/bin/swift` 并能找到 helper 可执行文件
//!
//! @author LumaClip Contributors
//! @since 2026-12-29

#[cfg(target_os = "macos")]
mod macos_tests {
    use clipboard_domain::ClipKind;
    use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
    use lumaclip_application::capture_actor::{CaptureStorageActor, CaptureStorageCore};
    use lumaclip_application::clipboard_worker::{ClipboardIoWorker, ClipboardPauseGate};
    use lumaclip_application::fakes::FakeDeferredForeground;
    use lumaclip_application::history::{HistoryClock, PersistentHistory};
    use lumaclip_application::macos::{MacClipboardApi, MacTextCapture, MacTextClipboardAdapter};
    use lumaclip_application::macos_helper::StdioMacPasteboardHelperClipboard;
    use lumaclip_application::update::UpdateState;
    use lumaclip_application::{
        AsyncThumbnailStore, ClipboardRepresentation, PlatformCapabilities,
        MAX_CLIPBOARD_OBJECT_BYTES,
    };
    use lumaclip_gpui_shell::{
        AsyncResidentHost, KeyInput, LibraryState, ShellInput, ShellProjection, ShellView, UiState,
    };
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// 端到端图片宽度
    const IMAGE_WIDTH: u32 = 2048;

    /// 端到端图片高度
    const IMAGE_HEIGHT: u32 = 2048;

    /// 等待真实图片完成采集、搜索、缩略图和详情投影的最长时间
    const PIPELINE_TIMEOUT: Duration = Duration::from_secs(60);

    /// 宿主单次 `dispatch_pending` 允许的最大停顿
    const MAX_HOST_TICK: Duration = Duration::from_millis(150);

    /// 宿主空轮询后的短暂等待
    const HOST_IDLE_WAIT: Duration = Duration::from_millis(1);

    /// 同进程测试临时目录序号
    static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 固定历史时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct FixedClock(i64);

    impl HistoryClock for FixedClock {
        /// 返回固定 Unix 毫秒时间戳
        ///
        /// @return 固定的历史时间戳
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// 管理测试独占临时目录并在析构时清理
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct TestWorkspace {
        /// 本次测试独占的临时根目录
        root: PathBuf,
    }

    impl TestWorkspace {
        /// 创建本次测试独占的临时目录
        ///
        /// @return 已创建的临时工作区
        /// @throws 临时目录创建失败时 panic
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default();
            let sequence = WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "lumaclip-macos-image-pipeline-{}-{timestamp}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("创建端到端测试临时目录失败");
            Self { root }
        }

        /// 返回测试临时根目录
        ///
        /// @return 临时目录路径
        fn root(&self) -> &Path {
            &self.root
        }
    }

    impl Drop for TestWorkspace {
        /// 清理本次测试创建的临时目录
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// 持有系统剪贴板原始快照并在结束时恢复
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct PasteboardSnapshotGuard {
        /// Swift 快照与恢复脚本路径
        script_path: PathBuf,
        /// 二进制属性列表快照路径
        state_path: PathBuf,
        /// 是否仍需恢复
        active: bool,
    }

    impl PasteboardSnapshotGuard {
        /// 保存当前系统剪贴板的全部 item 与表示
        ///
        /// @param root 测试临时目录
        /// @return 可在析构时恢复剪贴板的守卫
        /// @throws Swift 进程无法运行或快照失败时 panic
        fn capture(root: &Path) -> Self {
            let script_path = root.join("pasteboard_snapshot.swift");
            let state_path = root.join("pasteboard_snapshot.plist");
            fs::write(&script_path, PASTEBOARD_SNAPSHOT_SCRIPT).expect("写入剪贴板快照脚本失败");
            run_swift(
                &script_path,
                &["snapshot", state_path.to_str().expect("路径必须为 UTF-8")],
            );
            Self {
                script_path,
                state_path,
                active: true,
            }
        }

        /// 恢复测试开始前的系统剪贴板
        ///
        /// @throws 恢复脚本失败时 panic
        fn restore(&mut self) {
            if !self.active {
                return;
            }
            self.active = false;
            run_swift(
                &self.script_path,
                &[
                    "restore",
                    self.state_path.to_str().expect("路径必须为 UTF-8"),
                ],
            );
        }
    }

    impl Drop for PasteboardSnapshotGuard {
        /// 在 panic 或正常结束时尽力恢复原剪贴板
        fn drop(&mut self) {
            if self.active {
                self.active = false;
                if let Err(error) = try_run_swift(
                    &self.script_path,
                    &["restore", self.state_path.to_str().unwrap_or_default()],
                ) {
                    eprintln!("恢复剪贴板快照失败：{error}");
                }
            }
        }
    }

    /// 独立 Swift 进程使用的剪贴板完整快照与恢复脚本
    const PASTEBOARD_SNAPSHOT_SCRIPT: &str = r#"
import AppKit
import Darwin
import Foundation

let arguments = CommandLine.arguments
guard arguments.count == 3 else {
    print("USAGE_ERROR")
    exit(2)
}
let mode = arguments[1]
let statePath = arguments[2]
let pasteboard = NSPasteboard.general

if mode == "snapshot" {
    var items = [[[String: Any]]]()
    if let pasteboardItems = pasteboard.pasteboardItems {
        for item in pasteboardItems {
            var representations = [[String: Any]]()
            for pastedType in item.types {
                let typeName = pastedType.rawValue
                if let data = item.data(forType: pastedType) {
                    representations.append([
                        "type": typeName,
                        "kind": "data",
                        "payload": data
                    ])
                } else if let text = item.string(forType: pastedType) {
                    representations.append([
                        "type": typeName,
                        "kind": "string",
                        "payload": text
                    ])
                }
            }
            items.append(representations)
        }
    }
    let plist = try PropertyListSerialization.data(
        fromPropertyList: items,
        format: .binary,
        options: 0
    )
    try plist.write(to: URL(fileURLWithPath: statePath), options: .atomic)
} else if mode == "restore" {
    let plist = try Data(contentsOf: URL(fileURLWithPath: statePath))
    guard let decoded = try PropertyListSerialization.propertyList(
        from: plist,
        options: [],
        format: nil
    ) as? [[[String: Any]]] else {
        print("SNAPSHOT_FORMAT_ERROR")
        exit(4)
    }
    _ = pasteboard.clearContents()
    if decoded.isEmpty {
        exit(0)
    }
    var objects = [NSPasteboardItem]()
    for representations in decoded {
        let item = NSPasteboardItem()
        var restored = false
        for representation in representations {
            guard let typeName = representation["type"] as? String,
                  let kind = representation["kind"] as? String else {
                continue
            }
            let pastedType = NSPasteboard.PasteboardType(typeName)
            if kind == "data", let data = representation["payload"] as? Data {
                if item.setData(data, forType: pastedType) {
                    restored = true
                }
            } else if kind == "string",
                      let text = representation["payload"] as? String {
                if item.setString(text, forType: pastedType) {
                    restored = true
                }
            }
        }
        if restored {
            objects.append(item)
        }
    }
    if !objects.isEmpty && !pasteboard.writeObjects(objects) {
        print("RESTORE_WRITE_FAILED")
        exit(5)
    }
} else {
    exit(3)
}
"#;

    /// 独立 Swift 进程使用的 PNG 写入脚本
    const WRITE_PNG_SCRIPT: &str = r#"
import AppKit
import Darwin
import Foundation

guard CommandLine.arguments.count == 2 else {
    print("USAGE_ERROR")
    exit(2)
}
let sourcePath = CommandLine.arguments[1]
let data = try Data(contentsOf: URL(fileURLWithPath: sourcePath))
let pasteboard = NSPasteboard.general
_ = pasteboard.clearContents()
let item = NSPasteboardItem()
let pngType = NSPasteboard.PasteboardType("public.png")
guard item.setData(data, forType: pngType) else {
    print("SET_PNG_FAILED")
    exit(3)
}
guard pasteboard.writeObjects([item]) else {
    print("WRITE_PNG_FAILED")
    exit(4)
}
"#;

    /// 运行 Swift 脚本并返回标准输出
    ///
    /// @param script 脚本路径
    /// @param arguments 脚本参数
    /// @return 脚本标准输出
    /// @throws 脚本启动失败或非零退出时 panic
    fn run_swift(script: &Path, arguments: &[&str]) -> String {
        try_run_swift(script, arguments).unwrap_or_else(|error| panic!("{error}"))
    }

    /// 尝试运行 Swift 脚本并返回标准输出
    ///
    /// @param script 脚本路径
    /// @param arguments 脚本参数
    /// @return 成功时返回脚本标准输出
    /// @throws 脚本无法启动或非零退出时返回错误说明
    fn try_run_swift(script: &Path, arguments: &[&str]) -> Result<String, String> {
        let output = Command::new("/usr/bin/swift")
            .arg(script)
            .args(arguments)
            .output()
            .map_err(|error| format!("无法启动 /usr/bin/swift：{error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Swift 脚本文本执行失败（status={}）：stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// 解析 helper 可执行文件路径
    ///
    /// 优先读取显式环境变量，其次从测试可执行文件祖先目录定位同工作区构建产物
    ///
    /// @return helper 可执行文件路径
    /// @throws 未找到 helper 时 panic
    fn resolve_helper_path() -> PathBuf {
        if let Some(path) = std::env::var_os("LUMACLIP_MACOS_PASTEBOARD_HELPER") {
            let path = PathBuf::from(path);
            assert!(
                path.is_file(),
                "LUMACLIP_MACOS_PASTEBOARD_HELPER 指向的文件不存在：{}",
                path.display()
            );
            return path;
        }
        let current = std::env::current_exe().expect("无法读取测试可执行文件路径");
        for ancestor in current.ancestors().skip(1) {
            let candidate = ancestor.join("lumaclip-macos-pasteboard-helper");
            if candidate.is_file() {
                return candidate;
            }
        }
        panic!(
            "未找到 lumaclip-macos-pasteboard-helper；请先构建 helper 或设置 LUMACLIP_MACOS_PASTEBOARD_HELPER"
        );
    }

    /// 计算测试图片指定像素的确定性 RGBA 值
    ///
    /// @param x 像素横坐标
    /// @param y 像素纵坐标
    /// @return 对应 RGBA 像素
    fn expected_pixel(x: u32, y: u32) -> [u8; 4] {
        let red = ((x * 255) / (IMAGE_WIDTH - 1)) as u8;
        let green = ((y * 255) / (IMAGE_HEIGHT - 1)) as u8;
        let stripe = (x / 64) as u8;
        let band = (y / 64) as u8;
        let blue = stripe.wrapping_mul(17).wrapping_add(band.wrapping_mul(29));
        [red, green, blue, 255]
    }

    /// 生成确定性大图 PNG
    ///
    /// @return PNG 字节
    /// @throws PNG 编码失败时 panic
    fn build_source_png() -> Vec<u8> {
        let image =
            RgbaImage::from_fn(IMAGE_WIDTH, IMAGE_HEIGHT, |x, y| Rgba(expected_pixel(x, y)));
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("编码端到端测试 PNG 失败");
        assert!(!png.is_empty(), "端到端测试 PNG 不能为空");
        assert!(
            png.len() <= MAX_CLIPBOARD_OBJECT_BYTES,
            "端到端测试 PNG 必须位于单项大小上限内，实际 {} bytes",
            png.len()
        );
        png
    }

    /// 真实大图从系统剪贴板到缩略图与 Library 投影的完整异步链路
    ///
    /// @throws 真实桌面、helper、超时、投影、缩略图、图片完整性或宿主停顿断言失败时 panic
    #[test]
    #[ignore = "需要交互式 macOS 桌面、Swift 与 lumaclip-macos-pasteboard-helper"]
    fn real_image_clipboard_reaches_host_projection_and_thumbnail_cache() {
        let workspace = TestWorkspace::new();
        let mut snapshot = PasteboardSnapshotGuard::capture(workspace.root());
        let helper_path = resolve_helper_path();

        let source_png = build_source_png();
        let source_png_path = workspace.root().join("source-image.png");
        fs::write(&source_png_path, &source_png).expect("写入端到端源图片失败");
        let write_script_path = workspace.root().join("write_png.swift");
        fs::write(&write_script_path, WRITE_PNG_SCRIPT).expect("写入 PNG 剪贴板脚本失败");

        let helper = StdioMacPasteboardHelperClipboard::from_executable(helper_path);
        let mut baseline_api = helper.clone();
        let mut baseline_attempts = 0;
        let baseline = loop {
            baseline_attempts += 1;
            match baseline_api.poll_change() {
                Ok(baseline) => break baseline,
                Err(error) if baseline_attempts < 2 => {
                    eprintln!(
                        "真实 helper 首次启动未就绪，准备重试：{error:?}，diagnostics={:?}",
                        helper.diagnostics()
                    );
                    thread::sleep(Duration::from_millis(150));
                }
                Err(error) => panic!(
                    "真实 helper 初始变化计数探测失败：{error:?}，diagnostics={:?}",
                    helper.diagnostics()
                ),
            }
        };
        assert!(baseline.is_none(), "首次变化计数探测只应建立基线");
        let baseline_restart_count = helper.diagnostics().restart_count;

        let pause_gate = ClipboardPauseGate::new();
        let worker = ClipboardIoWorker::spawn(
            MacTextCapture::new(helper.clone()),
            MacTextClipboardAdapter::new(helper.clone()),
            pause_gate.clone(),
        )
        .expect("启动真实 macOS 剪贴板 worker 失败");
        let thumbnail_store = AsyncThumbnailStore::new(1);
        let thumbnail_cache = thumbnail_store.cache();
        let history_path = workspace.root().join("history");
        let history = PersistentHistory::open_with_clock(history_path, FixedClock(1_000_000))
            .expect("打开端到端测试历史失败");
        let actor = CaptureStorageActor::spawn(
            CaptureStorageCore::new(history)
                .with_pause_gate(pause_gate)
                .with_thumbnail(thumbnail_store),
        )
        .expect("启动端到端捕获存储 actor 失败");
        let view = ShellView {
            running: true,
            quick_picker_visible: false,
            quick_picker_empty: true,
            settings_visible: false,
            library_visible: false,
            capture_paused: false,
            auto_paste_enabled: false,
            auto_check_updates: false,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            update_state: UpdateState::Idle,
            update_in_place_supported: false,
            capabilities: PlatformCapabilities::available(),
            ui: UiState::default(),
            library: LibraryState::default(),
        };
        let mut host = AsyncResidentHost::new(
            actor,
            worker,
            None,
            Box::new(FakeDeferredForeground::new("editor")),
            thumbnail_cache.clone(),
            ShellProjection::new(view),
        );
        host.request_open_library()
            .expect("打开 Library 初始搜索失败");
        wait_for_host(
            &mut host,
            PIPELINE_TIMEOUT,
            "Library 初始空搜索",
            |host| {
                host.applied_search().is_some_and(|applied| {
                    applied.revision == host.history_revision() && applied.page.total == 0
                })
            },
        );

        run_swift(
            &write_script_path,
            &[source_png_path.to_str().expect("源图片路径必须为 UTF-8")],
        );

        let started = Instant::now();
        let mut max_host_tick = Duration::ZERO;
        let deadline = started + PIPELINE_TIMEOUT;
        let (record_id, thumbnail_key) = loop {
            let tick_started = Instant::now();
            host.dispatch_pending();
            max_host_tick = max_host_tick.max(tick_started.elapsed());

            let key = host.applied_search().and_then(|applied| {
                if applied.revision != host.history_revision() || applied.page.total != 1 {
                    return None;
                }
                let record = applied.page.items.first()?;
                (record.kind == ClipKind::Image).then(|| {
                    host.projection()
                        .thumbnail_key(record.id)
                        .map(|value| (record.id, value.to_owned()))
                })?
            });
            if let Some((id, key)) = key {
                if thumbnail_cache.get(&key).is_some() {
                    break (id, key);
                }
            }
            assert!(
                Instant::now() < deadline,
                "等待真实图片完成采集、搜索和缩略图后台生成超时"
            );
            thread::sleep(HOST_IDLE_WAIT);
        };

        assert!(
            thumbnail_key.starts_with("image:"),
            "图片缩略图缓存键格式不正确：{thumbnail_key}"
        );
        let artifact = thumbnail_cache
            .get(&thumbnail_key)
            .expect("缩略图缓存应在完成校验时命中");
        assert_eq!(
            artifact.mime_type, "image/png",
            "缩略图 MIME 类型必须为 image/png"
        );
        assert_eq!(
            (artifact.width, artifact.height),
            (256, 256),
            "2048×2048 源图应生成 256×256 缩略图"
        );
        assert!(
            artifact
                .data
                .starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
            "缩略图必须具有 PNG 签名"
        );
        let thumbnail = image::load_from_memory_with_format(&artifact.data, ImageFormat::Png)
            .expect("缩略图产物必须可被解码");
        assert_eq!(
            thumbnail.dimensions(),
            (256, 256),
            "缩略图解码尺寸必须与产物元数据一致"
        );

        host.dispatch_input(ShellInput::Key(KeyInput::ArrowDown))
            .expect("在 Library 聚焦首个图片条目失败");
        wait_for_host(
            &mut host,
            PIPELINE_TIMEOUT,
            "Library 图片完整表示",
            |host| host.library_preview_representations().is_some(),
        );
        let representations = host
            .library_preview_representations()
            .expect("Library 详情投影应包含图片表示");
        let preview_png = representations
            .iter()
            .find_map(|representation| match representation {
                ClipboardRepresentation::Image { mime_type, data } if mime_type == "image/png" => {
                    Some(data.as_slice())
                }
                _ => None,
            })
            .expect("Library 详情必须保留原始 public.png 表示");
        assert_eq!(
            preview_png, source_png,
            "真实 helper 应原样保留 public.png 字节"
        );
        let preview_image = image::load_from_memory_with_format(preview_png, ImageFormat::Png)
            .expect("Library 详情 PNG 必须可解码");
        let rgba = preview_image.to_rgba8();
        assert_eq!(
            rgba.dimensions(),
            (IMAGE_WIDTH, IMAGE_HEIGHT),
            "Library 详情图片尺寸必须与写入一致"
        );
        for (x, y) in [
            (0, 0),
            (IMAGE_WIDTH - 1, 0),
            (0, IMAGE_HEIGHT - 1),
            (IMAGE_WIDTH / 2, IMAGE_HEIGHT / 2),
            (1234, 1777),
        ] {
            assert_eq!(
                rgba.get_pixel(x, y).0,
                expected_pixel(x, y),
                "Library 详情图片像素 ({x},{y}) 应与写入一致"
            );
        }
        assert!(
            max_host_tick < MAX_HOST_TICK,
            "宿主单次 dispatch_pending 最大停顿 {max_host_tick:?} 超过上限 {MAX_HOST_TICK:?}"
        );
        let events = host.take_ui_events();
        if let Some((code, message)) = events.iter().find_map(|event| match event {
            clipboard_domain::UiEvent::Error { code } => Some((code.as_str(), code.as_str())),
            _ => None,
        }) {
            panic!("端到端宿主产生错误 {code}: {message}");
        }
        let pipeline_ms = started.elapsed().as_secs_f64() * 1_000.0;
        println!(
            "macos_image_pipeline.host_tick_max_ms={:.3}",
            max_host_tick.as_secs_f64() * 1_000.0
        );
        println!("macos_image_pipeline.elapsed_ms={pipeline_ms:.3}");
        println!("macos_image_pipeline.record_id={record_id}");
        println!("macos_image_pipeline.source_png_bytes={}", source_png.len());
        println!(
            "macos_image_pipeline.thumbnail_png_bytes={}",
            artifact.data.len()
        );

        drop(host);
        helper
            .shutdown()
            .expect("关闭真实 macOS pasteboard helper 失败");
        let diagnostics = helper.diagnostics();
        assert!(
            diagnostics.generation >= 1,
            "真实 helper 应至少启动过一代进程：{diagnostics:?}"
        );
        assert_eq!(
            diagnostics.restart_count, baseline_restart_count,
            "基线建立后的真实图片链路不应再触发 helper 重启：{diagnostics:?}"
        );
        snapshot.restore();
    }

    /// 在超时前持续驱动宿主直到条件成立
    ///
    /// @param host 异步常驻宿主
    /// @param timeout 最长等待时间
    /// @param description 等待目标的中文说明
    /// @param condition 条件成立时返回 `true`
    /// @throws 等待超时时 panic
    fn wait_for_host<F>(
        host: &mut AsyncResidentHost,
        timeout: Duration,
        description: &str,
        mut condition: F,
    ) where
        F: FnMut(&AsyncResidentHost) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            host.dispatch_pending();
            if condition(host) {
                return;
            }
            assert!(Instant::now() < deadline, "等待{description}超时");
            thread::sleep(HOST_IDLE_WAIT);
        }
    }
}
