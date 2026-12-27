use super::{
    ApplicationService, CapabilityStatus, CapabilityUnavailableReason, ClipboardObservation,
    ClipboardObservationPort, ClipboardPort, ClipboardRepresentations, PlatformCapabilities,
    PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// X11 selection 所有者
///
/// 保持 X11 连接并为剪切板请求同时提供全部可用 MIME target
#[cfg(any(target_os = "linux", test))]
mod selection_owner {
    use super::PortError;
    use crate::ClipboardRepresentations;
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt as XprotoConnectionExt, CreateWindowAux, EventMask, PropMode,
        SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);

    /// X11 selection 所有者句柄
    ///
    /// 持有后台 selection 所有者的停止标记和线程句柄
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug)]
    pub(crate) struct X11SelectionOwner {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl X11SelectionOwner {
        /// 启动一个后台所有者并立即检查是否成功取得剪切板所有权
        ///
        /// @param representations 要发布的剪切板表示集合
        /// @return 已取得 selection 所有权的所有者句柄
        /// @throws PortError 没有可写回表示或 X11 连接失败时返回
        pub(crate) fn publish(
            representations: &ClipboardRepresentations,
        ) -> Result<Self, PortError> {
            let payloads = selection_payloads(representations);
            if payloads.is_empty() {
                return Err(PortError::new(
                    "clipboard_write_unavailable",
                    "X11 selection 中没有可写回的表示",
                ));
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let handle = thread::spawn(move || {
                run_selection_server(thread_stop, payloads, ready_tx);
            });
            match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
                Ok(Ok(())) => Ok(Self {
                    stop,
                    handle: Some(handle),
                }),
                Ok(Err(error)) => {
                    let _ = handle.join();
                    Err(error)
                }
                Err(_) => {
                    stop.store(true, Ordering::Relaxed);
                    Err(PortError::new(
                        "clipboard_write_unavailable",
                        "X11 selection 所有者启动超时",
                    ))
                }
            }
        }
    }

    impl Drop for X11SelectionOwner {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }

    /// 将表示集合映射为 X11 target 及其原始字节
    ///
    /// @param representations 剪切板表示集合
    /// @return 去重后的 X11 target 与字节内容
    pub(super) fn selection_payloads(
        representations: &ClipboardRepresentations,
    ) -> Vec<(String, Vec<u8>)> {
        crate::native_command::clipboard_payloads(representations)
    }

    /// 将 X11 错误转换为稳定的写回错误
    ///
    /// @param message 面向用户和诊断的错误说明
    /// @return 使用统一写回错误码的端口错误
    fn write_error(message: &str) -> PortError {
        PortError::new("clipboard_write_unavailable", message.to_owned())
    }

    /// 运行 selection 所有者事件循环
    ///
    /// @param stop 后台所有者停止标记
    /// @param payloads 要响应的 target 与原始字节
    /// @param ready 初始化结果通知通道
    fn run_selection_server(
        stop: Arc<AtomicBool>,
        payloads: Vec<(String, Vec<u8>)>,
        ready: mpsc::SyncSender<Result<(), PortError>>,
    ) {
        let selection = match initialize_selection(payloads) {
            Ok(selection) => selection,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let InitializedSelection {
            connection,
            window,
            clipboard,
            targets,
            target_ids,
            targets_data,
        } = selection;
        if ready.send(Ok(())).is_err() {
            return;
        }
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match connection.poll_for_event() {
                Ok(Some(Event::SelectionRequest(request))) => {
                    respond_to_request(
                        &connection,
                        clipboard,
                        targets,
                        &target_ids,
                        &targets_data,
                        request,
                    );
                }
                Ok(Some(Event::SelectionClear(clear))) if clear.selection == clipboard => break,
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Err(_) => break,
            }
        }
        let _ = connection.destroy_window(window);
        let _ = connection.flush();
    }

    /// 已初始化的 X11 selection 所有者状态
    ///
    /// 保存连接、窗口和全部 target 应答数据
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    struct InitializedSelection {
        connection: RustConnection,
        window: Window,
        clipboard: Atom,
        targets: Atom,
        target_ids: Vec<Atom>,
        targets_data: HashMap<Atom, Vec<u8>>,
    }

    /// 初始化 X11 连接、窗口、atom 与 selection 所有权
    ///
    /// @param payloads 要发布的 target 与原始字节
    /// @return 已取得 selection 所有权的连接状态
    /// @throws PortError 连接、窗口创建或所有权取得失败时返回
    fn initialize_selection(
        payloads: Vec<(String, Vec<u8>)>,
    ) -> Result<InitializedSelection, PortError> {
        let (connection, screen_num) = x11rb::connect(None)
            .map_err(|_| write_error("无法连接 X11 服务器，剪切板写回不可用"))?;
        let screen = &connection.setup().roots[screen_num];
        let window = connection
            .generate_id()
            .map_err(|_| write_error("无法分配 X11 剪切板窗口"))?;
        let values = CreateWindowAux::new();
        connection
            .create_window(
                screen.root_depth,
                window,
                screen.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &values,
            )
            .map_err(|_| write_error("无法创建 X11 剪切板窗口"))?
            .check()
            .map_err(|_| write_error("无法创建 X11 剪切板窗口"))?;
        let clipboard = intern_atom(&connection, "CLIPBOARD")?;
        let targets = intern_atom(&connection, "TARGETS")?;
        let mut target_ids = vec![targets];
        let mut targets_data = HashMap::new();
        for (target, data) in payloads {
            let atom = intern_atom(&connection, &target)?;
            target_ids.push(atom);
            targets_data.insert(atom, data);
        }
        connection
            .set_selection_owner(window, clipboard, x11rb::CURRENT_TIME)
            .map_err(|_| write_error("无法取得 X11 剪切板所有权"))?
            .check()
            .map_err(|_| write_error("无法取得 X11 剪切板所有权"))?;
        let owner = connection
            .get_selection_owner(clipboard)
            .map_err(|_| write_error("无法确认 X11 剪切板所有权"))?
            .reply()
            .map_err(|_| write_error("无法确认 X11 剪切板所有权"))?
            .owner;
        if owner != window {
            return Err(write_error("X11 剪切板被其他客户端占用"));
        }
        Ok(InitializedSelection {
            connection,
            window,
            clipboard,
            targets,
            target_ids,
            targets_data,
        })
    }

    /// 创建一个 X11 atom
    ///
    /// @param connection 已连接的 X11 连接
    /// @param name 要创建的 atom 名称
    /// @return 对应的 X11 atom 标识
    /// @throws PortError 创建 atom 请求失败时返回
    fn intern_atom(connection: &RustConnection, name: &str) -> Result<Atom, PortError> {
        connection
            .intern_atom(false, name.as_bytes())
            .map_err(|_| write_error("无法创建 X11 剪切板 atom"))?
            .reply()
            .map(|reply| reply.atom)
            .map_err(|_| write_error("无法创建 X11 剪切板 atom"))
    }

    /// 读取当前 `CLIPBOARD` selection owner 窗口的 `_NET_WM_PID`
    ///
    /// @return 属性存在且为正整数时返回进程标识
    pub(super) fn clipboard_owner_pid() -> Option<u32> {
        let (connection, _) = x11rb::connect(None).ok()?;
        let owner = clipboard_owner(&connection)?;
        let atom = connection
            .intern_atom(false, b"_NET_WM_PID")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let reply = connection
            .get_property(false, owner, atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let pid = reply.value32()?.next()?;
        (pid > 0).then_some(pid)
    }

    /// 返回当前 X11 连接上的 `CLIPBOARD` selection owner 窗口
    ///
    /// @param connection 已连接的 X11 连接
    /// @return owner 存在时返回窗口标识
    fn clipboard_owner(connection: &RustConnection) -> Option<Window> {
        let clipboard = intern_atom(connection, "CLIPBOARD").ok()?;
        let owner = connection
            .get_selection_owner(clipboard)
            .ok()?
            .reply()
            .ok()?
            .owner;
        (owner != AtomEnum::NONE.into()).then_some(owner)
    }

    /// 应答一次 SelectionRequest
    ///
    /// @param connection X11 连接
    /// @param clipboard `CLIPBOARD` 选择原子
    /// @param targets `TARGETS` 原子
    /// @param target_ids 可供客户端发现的全部 target atom
    /// @param targets_data 各 target atom 对应的原始字节
    /// @param request 客户端发送的 selection 请求事件
    fn respond_to_request(
        connection: &RustConnection,
        clipboard: Atom,
        targets: Atom,
        target_ids: &[Atom],
        targets_data: &HashMap<Atom, Vec<u8>>,
        request: SelectionRequestEvent,
    ) {
        let none: Atom = AtomEnum::NONE.into();
        let property = if request.property == none {
            request.target
        } else {
            request.property
        };
        let prepared = if request.selection != clipboard {
            false
        } else if request.target == targets {
            connection
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    target_ids,
                )
                .map_err(|_| ())
                .and_then(|cookie| cookie.check().map_err(|_| ()))
                .is_ok()
        } else if let Some(data) = targets_data.get(&request.target) {
            connection
                .change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    request.target,
                    data,
                )
                .map_err(|_| ())
                .and_then(|cookie| cookie.check().map_err(|_| ()))
                .is_ok()
        } else {
            false
        };
        let notify_property = if prepared { property } else { none };
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: notify_property,
        };
        let _ = connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, event)
            .map_err(|_| ())
            .and_then(|cookie| cookie.check().map_err(|_| ()));
        let _ = connection.flush();
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::ClipboardRepresentation;

        /// 多表示集合应包含所有 MIME target 与纯文本兼容 target
        #[test]
        fn selection_payloads_cover_all_representations() {
            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("plain".into()),
                ClipboardRepresentation::Html("<b>rich</b>".into()),
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: b"{\\rtf1 rich}".to_vec(),
                },
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![137, 80, 78, 71],
                },
                ClipboardRepresentation::File {
                    name: "notes.txt".into(),
                    mime_type: Some("text/plain".into()),
                    uri: "file:///tmp/notes.txt".into(),
                },
            ]);

            let payloads = selection_payloads(&representations);
            let names = payloads
                .iter()
                .map(|(target, _)| target.as_str())
                .collect::<Vec<_>>();
            assert!(names.contains(&"UTF8_STRING"));
            assert!(names.contains(&"text/plain;charset=utf-8"));
            assert!(names.contains(&"text/html"));
            assert!(names.contains(&"text/rtf"));
            assert!(names.contains(&"image/png"));
            assert!(names.contains(&"text/uri-list"));
        }

        /// 纯图片集合不应伪造纯文本表示
        #[test]
        fn image_only_payload_has_no_plain_text() {
            let representations = ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![137, 80, 78, 71],
            }]);
            let payloads = selection_payloads(&representations);
            assert_eq!(payloads.len(), 1);
            assert_eq!(payloads[0].0, "image/png");
        }

        /// 没有可写回表示时不得尝试取得 X11 selection 所有权
        #[test]
        fn publishing_empty_representations_reports_unavailable() {
            let error = X11SelectionOwner::publish(&ClipboardRepresentations::default())
                .expect_err("空表示集合不应启动 selection 所有者");
            assert_eq!(error.code, "clipboard_write_unavailable");
        }

        /// 真实 X11 服务应允许客户端同时读取全部富表示
        #[test]
        #[ignore = "需要可用的 X11 DISPLAY 与 xclip"]
        fn native_selection_owner_serves_every_representation() {
            use std::process::Command;

            #[cfg(target_os = "linux")]
            let mut monitor = super::super::selection_monitor::X11SelectionMonitor::connect()
                .expect("应连接 XFixes CLIPBOARD 变化监听器");
            #[cfg(target_os = "linux")]
            let baseline_generation = monitor.generation().expect("应读取 XFixes 变化令牌基线");

            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("plain".into()),
                ClipboardRepresentation::Html("<b>rich</b>".into()),
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: b"{\\rtf1 rich}".to_vec(),
                },
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![137, 80, 78, 71],
                },
                ClipboardRepresentation::File {
                    name: "notes.txt".into(),
                    mime_type: Some("text/plain".into()),
                    uri: "file:///tmp/notes.txt".into(),
                },
            ]);
            let owner =
                X11SelectionOwner::publish(&representations).expect("应取得 X11 selection 所有权");
            #[cfg(target_os = "linux")]
            let first_generation = wait_for_generation_advance(
                &mut monitor,
                baseline_generation,
                std::time::Duration::from_secs(2),
            );
            #[cfg(target_os = "linux")]
            assert!(
                first_generation > baseline_generation,
                "首次取得 CLIPBOARD 所有权应推进 generation: baseline={baseline_generation}, actual={first_generation}"
            );
            let read = |target: &str| {
                let output = Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", target, "-o"])
                    .output()
                    .expect("xclip 应可执行");
                assert!(
                    output.status.success(),
                    "读取 {target} 失败: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                output.stdout
            };

            assert_eq!(read("UTF8_STRING"), b"plain");
            assert_eq!(read("text/html"), b"<b>rich</b>");
            assert_eq!(read("text/rtf"), b"{\\rtf1 rich}");
            assert_eq!(read("image/png"), [137, 80, 78, 71]);
            assert_eq!(read("text/uri-list"), b"file:///tmp/notes.txt\r\n");

            #[cfg(target_os = "linux")]
            {
                let replacement = X11SelectionOwner::publish(&representations)
                    .expect("相同正文再次复制应重新取得 X11 selection 所有权");
                let replacement_generation = wait_for_generation_advance(
                    &mut monitor,
                    first_generation,
                    std::time::Duration::from_secs(2),
                );
                assert!(
                    replacement_generation > first_generation,
                    "相同正文再次取得 CLIPBOARD 所有权仍应推进 generation: previous={first_generation}, actual={replacement_generation}"
                );
                assert_eq!(read("UTF8_STRING"), b"plain");

                let (connection, _) =
                    x11rb::connect(None).expect("应连接 X11 服务器确认 selection 清理");
                let replacement_owner =
                    clipboard_owner(&connection).expect("清理前 CLIPBOARD 应由测试所有者持有");
                drop(replacement);
                let remaining_owner = wait_for_clipboard_owner_release(
                    &connection,
                    replacement_owner,
                    std::time::Duration::from_secs(2),
                );
                assert_ne!(
                    remaining_owner,
                    Some(replacement_owner),
                    "测试结束时 CLIPBOARD 仍由测试窗口持有"
                );
            }

            drop(owner);
        }

        /// 在有限时间内非阻塞轮询 XFixes 监听器并等待 generation 推进
        ///
        /// @param monitor 待轮询的 X11 变化监听器
        /// @param previous 变化发生前的 generation 基线
        /// @param timeout 最长等待时间
        /// @return 等待结束时的最新 generation
        #[cfg(target_os = "linux")]
        fn wait_for_generation_advance(
            monitor: &mut super::super::selection_monitor::X11SelectionMonitor,
            previous: u64,
            timeout: std::time::Duration,
        ) -> u64 {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let generation = monitor
                    .generation()
                    .expect("应可非阻塞轮询 XFixes 变化事件");
                if generation > previous || std::time::Instant::now() >= deadline {
                    return generation;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        /// 在有限时间内等待测试窗口释放 CLIPBOARD 所有权
        ///
        /// @param connection 用于查询 selection owner 的 X11 连接
        /// @param previous_owner 清理前持有 CLIPBOARD 的窗口
        /// @param timeout 最长等待时间
        /// @return 等待结束时的当前 owner
        #[cfg(target_os = "linux")]
        fn wait_for_clipboard_owner_release(
            connection: &RustConnection,
            previous_owner: Window,
            timeout: std::time::Duration,
        ) -> Option<Window> {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let current_owner = clipboard_owner(connection);
                if current_owner != Some(previous_owner) || std::time::Instant::now() >= deadline {
                    return current_owner;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// X11 XFixes 剪切板所有权变化监听器
///
/// 通过 XFixes `SelectionNotify` 事件区分每次复制动作，即使连续复制的正文完全相同也会推进
/// 单调令牌；命令读取前后使用该令牌复核，避免正文与敏感标记来自不同选择代次
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[cfg(target_os = "linux")]
mod selection_monitor {
    use super::PortError;
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{self, SelectionEventMask};
    use x11rb::protocol::xproto::ConnectionExt;
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    /// 已选定 `CLIPBOARD` 的 XFixes 事件连接
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[derive(Debug)]
    pub(super) struct X11SelectionMonitor {
        connection: RustConnection,
        clipboard: u32,
        generation: u64,
    }

    impl X11SelectionMonitor {
        /// 连接 X11 服务器并订阅 `CLIPBOARD` 所有权变化
        ///
        /// @return 可非阻塞推进变化令牌的监听器
        /// @throws PortError X11 或 XFixes 不可用时返回
        pub(super) fn connect() -> Result<Self, PortError> {
            let (connection, screen_num) = x11rb::connect(None).map_err(|_| monitor_error())?;
            let root = connection.setup().roots[screen_num].root;
            let clipboard = connection
                .intern_atom(false, b"CLIPBOARD")
                .map_err(|_| monitor_error())?
                .reply()
                .map_err(|_| monitor_error())?
                .atom;
            xfixes::query_version(&connection, 5, 0)
                .map_err(|_| monitor_error())?
                .reply()
                .map_err(|_| monitor_error())?;
            let mask = SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE;
            xfixes::select_selection_input(&connection, root, clipboard, mask)
                .map_err(|_| monitor_error())?
                .check()
                .map_err(|_| monitor_error())?;
            connection.flush().map_err(|_| monitor_error())?;
            Ok(Self {
                connection,
                clipboard,
                generation: 0,
            })
        }

        /// 消费当前已到达的所有 XFixes 事件并返回单调变化令牌
        ///
        /// 无新事件时令牌保持不变，上层去重逻辑不会重复投递；每次新的所有权变化即使正文相同
        /// 也会产生新令牌
        ///
        /// @return 当前剪切板选择变化令牌
        /// @throws PortError X11 事件轮询失败时返回
        pub(super) fn generation(&mut self) -> Result<u64, PortError> {
            loop {
                match self.connection.poll_for_event() {
                    Ok(Some(Event::XfixesSelectionNotify(event)))
                        if event.selection == self.clipboard =>
                    {
                        self.generation = self.generation.wrapping_add(1);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(self.generation),
                    Err(_) => return Err(monitor_error()),
                }
            }
        }
    }

    /// 构造不泄露平台原始错误的监听器错误
    ///
    /// @return 稳定 X11 监听错误
    fn monitor_error() -> PortError {
        PortError::new(
            "clipboard_change_monitor_unavailable",
            "X11 XFixes 剪切板变化监听不可用",
        )
    }
}

/// X11 剪贴板命令读取后端
///
/// 抽象 xclip/xsel 命令调用与目标类型声明查询，使 xsel-only 场景可以跨平台注入验证
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[cfg(any(target_os = "linux", test))]
mod command_reader {
    use super::{ClipboardRepresentations, PortError};
    use crate::ClipboardRepresentation;
    use clipboard_domain::SensitiveState;

    /// X11 剪贴板读取所需的命令边界
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    pub(crate) trait X11CommandBackend {
        /// 判断指定命令是否存在且可执行
        ///
        /// @param program 命令名
        /// @return 命令可执行时返回 `true`
        fn command_available(&self, program: &str) -> bool;

        /// 执行命令并读取 UTF-8 标准输出
        ///
        /// @param program 命令名
        /// @param args 命令参数
        /// @return UTF-8 输出
        /// @throws PortError 命令失败或输出不是 UTF-8 时返回
        fn capture(&mut self, program: &str, args: &[&str]) -> Result<String, PortError>;

        /// 执行命令并读取原始标准输出
        ///
        /// @param program 命令名
        /// @param args 命令参数
        /// @return 原始字节输出
        /// @throws PortError 命令失败时返回
        fn capture_bytes(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>, PortError>;
    }

    /// 判断读取错误是否超过剪切板对象大小上限
    ///
    /// @param error 读取返回的端口错误
    /// @return 错误码为超限时返回 `true`
    fn is_size_limit_error(error: &PortError) -> bool {
        error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE
    }

    /// 根据可用工具选择 xclip 或 xsel 的 X11 剪贴板读取器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Debug)]
    pub(crate) struct X11ClipboardCommandReader<B> {
        pub(crate) backend: B,
    }

    impl<B> Default for X11ClipboardCommandReader<B>
    where
        B: Default,
    {
        fn default() -> Self {
            Self {
                backend: B::default(),
            }
        }
    }

    impl<B> X11ClipboardCommandReader<B>
    where
        B: X11CommandBackend,
    {
        /// 使用指定命令后端创建 X11 剪贴板读取器
        ///
        /// @param backend 命令后端
        /// @return X11 剪贴板读取器
        #[cfg(test)]
        pub(crate) fn new(backend: B) -> Self {
            Self { backend }
        }

        /// 读取当前剪切板全部支持的表示并判定敏感状态
        ///
        /// @return 表示集合与敏感状态
        /// @throws PortError 没有可用工具或剪切板没有可支持表示时返回
        pub(crate) fn read_snapshot_parts(
            &mut self,
        ) -> Result<(ClipboardRepresentations, SensitiveState), PortError> {
            let values = self.read_representations()?;
            let sensitive = self.read_sensitive_state()?;
            Ok((ClipboardRepresentations::new(values), sensitive))
        }

        /// 仅在平台变化令牌保持不变时接受完整快照
        ///
        /// 正文、目标类型、敏感标记读取期间若发生选择所有权变化，会丢弃可能混合代际的结果并重试
        ///
        /// @param token 返回当前平台变化令牌的函数
        /// @return 同一变化代次内的表示集合与敏感状态
        /// @throws PortError 令牌读取失败、持续变化或内容读取失败时返回
        #[cfg(test)]
        pub(crate) fn read_snapshot_parts_stable<K>(
            &mut self,
            token: K,
        ) -> Result<(ClipboardRepresentations, SensitiveState), PortError>
        where
            K: FnMut() -> Result<u64, PortError>,
        {
            crate::native_command::read_stable_snapshot(|| self.read_snapshot_parts(), token)
                .map(|(_, parts)| parts)
        }

        /// 判断 xclip 是否可执行
        ///
        /// @return xclip 可执行时返回 `true`
        fn has_xclip(&self) -> bool {
            self.backend.command_available("xclip")
        }

        /// 判断 xsel 是否可执行
        ///
        /// @return xsel 可执行时返回 `true`
        fn has_xsel(&self) -> bool {
            self.backend.command_available("xsel")
        }

        /// 读取全部可支持的剪切板表示
        ///
        /// @return 内容表示列表
        /// @throws PortError 没有可用工具、剪切板没有可支持表示或读取对象超过大小上限时返回
        fn read_representations(&mut self) -> Result<Vec<ClipboardRepresentation>, PortError> {
            let mut values = Vec::new();
            match self.read_plain_text() {
                Ok(text) if !text.is_empty() => {
                    values.push(ClipboardRepresentation::PlainText(text));
                }
                Ok(_) => {}
                Err(error) => {
                    if is_size_limit_error(&error) {
                        return Err(error);
                    }
                    if !self.has_xclip() && !self.has_xsel() {
                        return Err(error);
                    }
                    // 纯图片等没有文本表示时继续尝试读取其他表示
                }
            }
            self.append_html_representation(&mut values)?;
            self.append_bytes_representation(&mut values, "text/rtf")?;
            self.append_bytes_representation(&mut values, "image/png")?;
            self.append_uri_list_representation(&mut values)?;
            if values.is_empty() {
                return Err(PortError::new(
                    "clipboard_read_failed",
                    "当前 X11 剪切板没有可支持的表示",
                ));
            }
            Ok(values)
        }

        /// 读取纯文本表示，优先 xclip 并回退 xsel
        ///
        /// @return 纯文本内容
        /// @throws PortError 没有可用工具、读取失败或读取对象超过大小上限时返回
        fn read_plain_text(&mut self) -> Result<String, PortError> {
            let mut first_error = None;
            if self.has_xclip() {
                match self
                    .backend
                    .capture("xclip", &["-selection", "clipboard", "-o"])
                {
                    Ok(text) => return Ok(text),
                    Err(error) if is_size_limit_error(&error) => return Err(error),
                    Err(error) => first_error = Some(error),
                }
            }
            if self.has_xsel() {
                match self.backend.capture("xsel", &["--clipboard", "--output"]) {
                    Ok(text) => return Ok(text),
                    Err(error) if is_size_limit_error(&error) => return Err(error),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            Err(first_error.unwrap_or_else(|| {
                PortError::new("clipboard_read_failed", "未找到 xclip 或 xsel 剪切板命令")
            }))
        }

        /// 读取指定 X11 target 的原始字节
        ///
        /// xsel 没有 `--target` 选项，无法请求 `TARGETS`、密码管理器提示或富格式 MIME，
        /// 因此这类读取只通过 xclip 完成，缺失时返回错误并保持失败关闭
        ///
        /// @param target 要读取的 X11 target 或 MIME 类型
        /// @return 目标对应的原始字节
        /// @throws PortError 未找到 xclip 或读取失败时返回
        fn read_target_bytes(&mut self, target: &str) -> Result<Vec<u8>, PortError> {
            if self.has_xclip() {
                let args = ["-selection", "clipboard", "-t", target, "-o"];
                return self.backend.capture_bytes("xclip", &args);
            }
            Err(PortError::new(
                "clipboard_read_failed",
                format!("未找到 xclip，无法可靠读取 X11 目标 {target}"),
            ))
        }

        /// 读取指定 X11 target 的 UTF-8 文本
        ///
        /// @param target 要读取的 X11 target 或 MIME 类型
        /// @return 目标对应的 UTF-8 文本
        /// @throws PortError 没有可用工具、读取失败或输出不是 UTF-8 时返回
        fn read_target_text(&mut self, target: &str) -> Result<String, PortError> {
            let bytes = self.read_target_bytes(target)?;
            String::from_utf8(bytes).map_err(|error| {
                PortError::new(
                    "clipboard_read_failed",
                    format!("X11 剪切板目标 {target} 不是 UTF-8: {error}"),
                )
            })
        }

        /// 尝试读取 HTML 表示并追加到集合
        ///
        /// @param values 表示集合
        /// @return 读取成功或目标不可用时返回 `Ok(())`
        /// @throws PortError 目标内容超过大小上限时返回
        fn append_html_representation(
            &mut self,
            values: &mut Vec<ClipboardRepresentation>,
        ) -> Result<(), PortError> {
            match self.read_target_text("text/html") {
                Ok(value) => {
                    if !value.is_empty() {
                        values.push(ClipboardRepresentation::Html(value));
                    }
                    Ok(())
                }
                Err(error) if is_size_limit_error(&error) => Err(error),
                Err(_) => Ok(()),
            }
        }

        /// 尝试读取二进制表示并追加到集合
        ///
        /// @param values 表示集合
        /// @param mime_type 要读取的 MIME 类型
        /// @return 读取成功或目标不可用时返回 `Ok(())`
        /// @throws PortError 目标内容超过大小上限时返回
        fn append_bytes_representation(
            &mut self,
            values: &mut Vec<ClipboardRepresentation>,
            mime_type: &str,
        ) -> Result<(), PortError> {
            match self.read_target_bytes(mime_type) {
                Ok(data) => {
                    if data.is_empty() {
                        return Ok(());
                    }
                    if mime_type.starts_with("image/") {
                        values.push(ClipboardRepresentation::Image {
                            mime_type: mime_type.into(),
                            data,
                        });
                    } else {
                        values.push(ClipboardRepresentation::RichText {
                            mime_type: mime_type.into(),
                            data,
                        });
                    }
                    Ok(())
                }
                Err(error) if is_size_limit_error(&error) => Err(error),
                Err(_) => Ok(()),
            }
        }

        /// 尝试读取 `text/uri-list` 并追加文件和普通 URI 表示
        ///
        /// @param values 表示集合
        /// @return 读取成功或目标不可用时返回 `Ok(())`
        /// @throws PortError 目标内容超过大小上限时返回
        fn append_uri_list_representation(
            &mut self,
            values: &mut Vec<ClipboardRepresentation>,
        ) -> Result<(), PortError> {
            match self.read_target_text("text/uri-list") {
                Ok(value) => {
                    values.extend(crate::native_command::parse_uri_list(&value));
                    Ok(())
                }
                Err(error) if is_size_limit_error(&error) => Err(error),
                Err(_) => Ok(()),
            }
        }

        /// 查询当前剪切板声明的目标类型名称
        ///
        /// xsel 无法请求 `TARGETS`，因此缺失 xclip 时直接返回错误并保持失败关闭
        ///
        /// @return 每行一个目标类型名称
        /// @throws PortError 目标类型声明无法可靠读取时返回
        fn read_targets(&mut self) -> Result<String, PortError> {
            if self.has_xclip() {
                let args = ["-selection", "clipboard", "-t", "TARGETS", "-o"];
                return self.backend.capture("xclip", &args);
            }
            Err(PortError::new(
                "clipboard_read_failed",
                "未找到 xclip，无法可靠查询 X11 剪切板目标类型声明",
            ))
        }

        /// 根据当前目标类型声明和提示值判定敏感状态
        ///
        /// @return 判定后的敏感状态
        /// @throws PortError 剪切板目标或敏感提示输出超过大小上限时返回
        fn read_sensitive_state(&mut self) -> Result<SensitiveState, PortError> {
            let targets = self.read_targets();
            crate::native_command::password_manager_hint_state_from_targets_propagating_size_limit(
                targets,
                || self.read_target_text("x-kde-passwordManagerHint"),
            )
        }
    }
}

/// Linux X11 剪切板来源应用的可用状态
///
/// X11 选择所有权事件可以稳定地报告剪切板变化，但来源窗口属性可能被窗口管理器隐藏
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum X11SourceAppStatus {
    /// 已读取到来源应用信息
    Available(SourceApp),
    /// 当前会话无法读取来源应用信息
    Unavailable { reason: String },
}

impl X11SourceAppStatus {
    /// 创建可用的来源应用状态
    ///
    /// @param source_app 来源应用信息
    /// @return 可用的来源应用状态
    pub fn available(source_app: SourceApp) -> Self {
        Self::Available(source_app)
    }

    /// 创建不可用的来源应用状态
    ///
    /// @param reason 来源应用不可用的原因
    /// @return 不可用的来源应用状态
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    /// 将来源应用状态转换为应用服务使用的可选元数据
    ///
    /// @return 可用时返回来源应用，不可用时返回 `None`
    pub fn into_option(self) -> Option<SourceApp> {
        match self {
            Self::Available(source_app) => Some(source_app),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Linux X11 剪切板支持等级
///
/// Tier A 表示监听、文本读写和应用服务闭环均可提供
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X11CapabilityTier {
    /// X11 首版完整能力等级
    TierA,
}

/// Linux X11 平台能力快照
///
/// 来源应用信息属于可降级元数据，缺失时不影响文本历史和写回能力
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11Capabilities {
    /// 当前 X11 支持等级
    pub tier: X11CapabilityTier,
    /// X11 剪切板监听和文本读写状态
    pub clipboard: CapabilityStatus,
    /// 来源应用属性读取状态
    pub source_app: CapabilityStatus,
    /// X11 全局快捷键状态
    pub global_hotkey: CapabilityStatus,
    /// X11 自动粘贴状态
    pub auto_paste: CapabilityStatus,
    /// X11 原前台窗口恢复状态
    pub foreground_window: CapabilityStatus,
}

impl X11Capabilities {
    /// 创建全部 X11 文本能力可用的 Tier A 快照
    ///
    /// @return X11 Tier A 能力快照
    pub fn tier_a() -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }

    /// 创建来源应用不可用但剪切板闭环仍可用的 Tier A 快照
    ///
    /// @param reason 来源应用属性不可用的原因
    /// @return 带降级来源应用状态的 X11 Tier A 能力快照
    pub fn tier_a_without_source_app(reason: CapabilityUnavailableReason) -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Unavailable { reason },
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }

    /// 根据当前 X11 会话和命令边界探测能力
    ///
    /// @return 带有命令缺失和会话缺失原因的 X11 能力快照
    pub fn from_environment() -> Self {
        let has_display = std::env::var_os("DISPLAY").is_some();
        let xclip_available = has_display && crate::native_command::command_available("xclip");
        let xsel_available = has_display && crate::native_command::command_available("xsel");
        let xdotool_available = has_display && crate::native_command::command_available("xdotool");
        Self::from_probe(
            has_display,
            xclip_available,
            xsel_available,
            xdotool_available,
        )
    }

    /// 根据可注入的环境与命令探测结果创建能力快照
    ///
    /// @param has_display 是否存在可用的 X11 DISPLAY
    /// @param xclip_available xclip 是否可执行
    /// @param xsel_available xsel 是否可执行
    /// @param xdotool_available xdotool 是否可执行
    /// @return 带有稳定降级原因的 X11 能力快照
    fn from_probe(
        has_display: bool,
        xclip_available: bool,
        xsel_available: bool,
        xdotool_available: bool,
    ) -> Self {
        // xsel 不支持 --target，无法可靠查询 TARGETS 与密码管理器提示，
        // 因此只有 xclip 可用时才声明完整的剪切板采集和敏感判定能力
        let clipboard = if has_display && xclip_available {
            CapabilityStatus::Available
        } else if !has_display {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11DisplayUnavailable,
            }
        } else if xsel_available {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11XselOnlyMissingXclip,
            }
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11ClipboardCommandUnavailable,
            }
        };
        let source_app = if has_display {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11DisplayUnavailable,
            }
        };
        let xdotool_status = if xdotool_available {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11XdotoolUnavailable,
            }
        };
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard,
            source_app,
            global_hotkey: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11HotkeyLoopNotConnected,
            },
            auto_paste: xdotool_status,
            foreground_window: xdotool_status,
        }
    }

    /// 将 X11 能力映射到应用服务的通用能力快照
    ///
    /// @return 应用服务可直接消费的平台能力快照
    pub fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            clipboard: self.clipboard,
            global_hotkey: self.global_hotkey,
            auto_paste: self.auto_paste,
            foreground_window: self.foreground_window,
        }
    }
}

/// 根据 `CLIPBOARD` selection owner 的 PID 解析来源应用
///
/// 只使用 selection owner 窗口的 PID，不回退到当前活动窗口，避免后台应用写入剪切板时
/// 被错误归属到用户当前前台应用而绕过来源应用忽略规则
///
/// @param owner_pid 读取 selection owner 窗口 PID 的函数
/// @param process_name 根据 PID 读取进程名的函数
/// @return 可读取时返回来源应用元数据
#[cfg(any(target_os = "linux", test))]
fn source_app_from_selection_owner<W, N>(owner_pid: W, process_name: N) -> Option<SourceApp>
where
    W: FnOnce() -> Option<u32>,
    N: FnOnce(u32) -> Option<String>,
{
    let pid = owner_pid()?;
    crate::native_command::source_app_from_name(&process_name(pid)?)
}

/// Linux X11 剪切板观察到的一次文本快照
///
/// `sequence` 由 XFixes selection-owner 变化或平台适配层提供的单调标识填充
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11ClipboardSnapshot {
    /// X11 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用，无法读取时为 `None`
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl X11ClipboardSnapshot {
    /// 创建一次 X11 纯文本快照
    ///
    /// @param sequence X11 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 X11 采集循环的快照
    pub fn text(
        sequence: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            sequence,
            plain_text: Some(plain_text.clone()),
            source_app,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 X11 剪切板快照
    ///
    /// @param sequence X11 剪切板变化序号
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(sequence: u64, source_app: Option<SourceApp>, observed_at_ms: i64) -> Self {
        Self {
            sequence,
            plain_text: None,
            source_app,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 X11 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 X11 采集循环的快照
    pub fn with_representations(
        sequence: u64,
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            sequence,
            plain_text: representations.plain_text().map(str::to_owned),
            source_app,
            representations,
            sensitive,
            observed_at_ms,
        }
    }

    /// 返回此快照中来源应用的可用状态
    ///
    /// X11 未提供窗口属性时使用稳定的降级原因，不影响文本采集
    ///
    /// @return 来源应用可用或不可用状态
    pub fn source_app_status(&self) -> X11SourceAppStatus {
        self.source_app.clone().map_or_else(
            || X11SourceAppStatus::unavailable("X11 窗口属性不可用"),
            X11SourceAppStatus::available,
        )
    }
}

/// Linux X11 剪切板 API 的最小抽象
///
/// 真实 X11 适配器可以在上层注入 XFixes/X11 句柄，应用服务和测试只依赖此端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait X11ClipboardApi: Send {
    /// 等待并读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>;

    /// 写入纯文本到 X11 系统剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;

    /// 写入剪切板中的全部可用表示
    ///
    /// 默认实现回退到纯文本，原生集成可覆盖以保留 HTML、图片和文件表示
    ///
    /// @param representations 要写回的表示集合
    /// @param _mode 写回模式
    /// @throws PortError 平台 API 写入失败时返回
    fn write_representations(
        &mut self,
        representations: &ClipboardRepresentations,
        _mode: PasteMode,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        self.write_text(&text)
    }
}

/// Linux X11 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，原生 X11 句柄由 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextClipboardAdapter<A> {
    api: A,
}

impl<A> X11TextClipboardAdapter<A> {
    /// 使用 X11 平台 API 创建文本剪切板适配器
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层 X11 平台 API 的可变引用
    ///
    /// @return X11 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>
    where
        A: X11ClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for X11TextClipboardAdapter<A>
where
    A: X11ClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Linux X11 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => self.api.write_text(text),
        }
    }

    fn write_representations(
        &mut self,
        record: &ClipRecord,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        if representations.is_empty() {
            return self.write(record, mode);
        }
        self.api.write_representations(representations, mode)
    }
}

/// Linux X11 文本剪切板采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextCapture<A> {
    adapter: X11TextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> X11TextCapture<A>
where
    A: X11ClipboardApi,
{
    /// 创建 Linux X11 文本采集循环
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: X11TextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 读取一次尚未消费的 X11 剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_sequence == Some(snapshot.sequence) {
            return Ok(None);
        }
        self.last_sequence = Some(snapshot.sequence);
        let representations = if snapshot.representations.is_empty() {
            match snapshot.plain_text {
                Some(plain_text) => ClipboardRepresentations::from_plain_text(plain_text),
                None => return Ok(None),
            }
        } else {
            snapshot.representations
        };
        Ok(Some(
            ClipboardObservation::with_representations_and_sensitive_state(
                representations,
                snapshot.source_app,
                snapshot.observed_at_ms,
                snapshot.sensitive,
            ),
        ))
    }

    /// 轮询一次剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        Ok(self
            .next_observation()?
            .map(|observation| service.capture(observation))
            .unwrap_or_default())
    }

    /// 执行一次 X11 文本采集 runner
    ///
    /// 该方法与 `poll` 等价，便于桌面集成层按 runner 语义接入事件循环
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn run_once(
        &mut self,
        service: &mut ApplicationService,
    ) -> Result<Vec<UiEvent>, PortError> {
        self.poll(service)
    }

    /// 返回已消费的最后变化序号
    ///
    /// @return 最后变化序号，没有消费时为 `None`
    pub fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> X11TextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for X11TextCapture<A>
where
    A: X11ClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// Linux X11 文本采集 runner 的语义别名
///
/// 该别名保留采集循环与应用服务之间的测试 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type X11TextCaptureRunner<A> = X11TextCapture<A>;

/// Linux 平台真实 X11 适配器的编译边界
///
/// 原生 API 由上层桌面集成层实现并通过 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(any(target_os = "linux", test))]
pub mod native {
    use super::{X11ClipboardApi, X11ClipboardSnapshot};
    #[cfg(any(not(target_os = "linux"), test))]
    use crate::native_command::sequence_bytes;
    use crate::native_command::{
        capture, now_ms, run, uri_list_from_representations, write, write_bytes,
        write_with_plain_fallback,
    };
    use crate::{
        AutoPastePort, ClipboardRepresentation, ClipboardRepresentations, ForegroundWindowPort,
        GlobalHotkeyPort, PortError,
    };
    use clipboard_domain::SourceApp;

    /// 系统 xclip/xsel 与 x11rb 组合的 X11 剪贴板命令后端
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Clone, Copy, Debug, Default)]
    struct SystemX11CommandBackend;

    impl super::command_reader::X11CommandBackend for SystemX11CommandBackend {
        fn command_available(&self, program: &str) -> bool {
            crate::native_command::command_available(program)
        }

        fn capture(&mut self, program: &str, args: &[&str]) -> Result<String, PortError> {
            crate::native_command::capture(program, args)
        }

        fn capture_bytes(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>, PortError> {
            crate::native_command::capture_bytes(program, args)
        }
    }

    /// 接入 Linux X11 剪切板
    ///
    /// 写回优先使用原生 selection 所有者同时暴露全部表示，命令适配器用于读取与降级
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug, Default)]
    pub struct X11CommandClipboard {
        selection_owner: Option<super::selection_owner::X11SelectionOwner>,
        reader: super::command_reader::X11ClipboardCommandReader<SystemX11CommandBackend>,
        #[cfg(target_os = "linux")]
        selection_monitor: Option<super::selection_monitor::X11SelectionMonitor>,
    }

    impl X11ClipboardApi for X11CommandClipboard {
        fn next_change(&mut self) -> Result<X11ClipboardSnapshot, crate::PortError> {
            #[cfg(target_os = "linux")]
            {
                let Self {
                    selection_monitor,
                    reader,
                    ..
                } = self;
                let monitor = match selection_monitor {
                    Some(monitor) => monitor,
                    slot => slot.insert(super::selection_monitor::X11SelectionMonitor::connect()?),
                };
                let (sequence, ((representations, sensitive), source_app)) =
                    crate::native_command::read_stable_snapshot(
                        || {
                            let parts = reader.read_snapshot_parts()?;
                            let source_app = current_source_app();
                            Ok((parts, source_app))
                        },
                        || monitor.generation(),
                    )?;
                Ok(X11ClipboardSnapshot::with_representations(
                    sequence,
                    representations,
                    source_app,
                    now_ms(),
                    sensitive,
                ))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let (representations, sensitive) = self.reader.read_snapshot_parts()?;
                Ok(X11ClipboardSnapshot::with_representations(
                    representation_sequence(&representations),
                    representations,
                    current_source_app(),
                    now_ms(),
                    sensitive,
                ))
            }
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            self.selection_owner = None;
            write("xclip", &["-selection", "clipboard", "-in"], text).or_else(|xclip_error| {
                write("xsel", &["--clipboard", "--input"], text).map_err(|_| xclip_error)
            })
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                if let Some(text) = crate::native_command::plain_fallback_text(representations) {
                    let plain = ClipboardRepresentations::from_plain_text(text);
                    if let Ok(owner) = super::selection_owner::X11SelectionOwner::publish(&plain) {
                        self.selection_owner = Some(owner);
                        return Ok(());
                    }
                }
                return write_plain_text(self, representations);
            }
            if let Ok(owner) = super::selection_owner::X11SelectionOwner::publish(representations) {
                self.selection_owner = Some(owner);
                return Ok(());
            }
            for value in representations.iter() {
                let (ClipboardRepresentation::Image { mime_type, data }
                | ClipboardRepresentation::RichText { mime_type, data }) = value
                else {
                    continue;
                };
                if mime_type.eq_ignore_ascii_case("text/html")
                    || mime_type.eq_ignore_ascii_case("text/rtf")
                    || mime_type.eq_ignore_ascii_case("image/png")
                {
                    let args = ["-selection", "clipboard", "-t", mime_type.as_str(), "-in"];
                    return write_with_plain_fallback(
                        self,
                        representations,
                        |_clipboard| write_bytes("xclip", &args, data),
                        |clipboard, text| clipboard.write_text(text),
                    );
                }
            }
            if let Some(html) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_bytes()),
                _ => None,
            }) {
                let args = ["-selection", "clipboard", "-t", "text/html", "-in"];
                return write_with_plain_fallback(
                    self,
                    representations,
                    |_clipboard| write_bytes("xclip", &args, html),
                    |clipboard, text| clipboard.write_text(text),
                );
            }
            if let Some(uri_list) = uri_list_from_representations(representations) {
                let args = ["-selection", "clipboard", "-t", "text/uri-list", "-in"];
                return write_with_plain_fallback(
                    self,
                    representations,
                    |_clipboard| write_bytes("xclip", &args, uri_list.as_bytes()),
                    |clipboard, text| clipboard.write_text(text),
                );
            }
            write_plain_text(self, representations)
        }
    }

    /// 读取 `CLIPBOARD` selection owner 窗口的进程名作为来源应用
    ///
    /// 不回退到当前活动窗口，避免后台应用写入剪切板时被错误归属到用户当前前台应用
    ///
    /// @return 可读取时返回来源应用元数据
    fn current_source_app() -> Option<SourceApp> {
        super::source_app_from_selection_owner(super::selection_owner::clipboard_owner_pid, |pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()
        })
    }

    /// 计算所有表示的变化令牌
    ///
    /// @param representations 剪切板表示集合
    /// @return 稳定的非零变化令牌
    #[cfg(any(not(target_os = "linux"), test))]
    fn representation_sequence(representations: &ClipboardRepresentations) -> u64 {
        let mut bytes = Vec::new();
        for value in representations.iter() {
            match value {
                ClipboardRepresentation::PlainText(text) | ClipboardRepresentation::Html(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                }
                ClipboardRepresentation::RichText { mime_type, data }
                | ClipboardRepresentation::Image { mime_type, data } => {
                    bytes.extend_from_slice(mime_type.as_bytes());
                    bytes.extend_from_slice(data);
                }
                ClipboardRepresentation::File { uri, .. }
                | ClipboardRepresentation::Uri { uri } => bytes.extend_from_slice(uri.as_bytes()),
            }
        }
        sequence_bytes(&bytes)
    }

    /// 用集合中的纯文本表示写回 X11 剪切板
    ///
    /// @param clipboard X11 剪切板端口
    /// @param representations 剪切板表示集合
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有纯文本表示或系统写回失败时返回
    fn write_plain_text(
        clipboard: &mut X11CommandClipboard,
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        crate::native_command::write_plain_fallback(representations, |text| {
            clipboard.write_text(text)
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// URI 列表应转换为文件表示并保留文件类型
        #[test]
        fn uri_list_reader_accepts_file_uris() {
            let values = crate::native_command::parse_uri_list(
                "file:///tmp/report.pdf\r\nhttps://example.com\r\n",
            );
            assert!(matches!(
                &values[0],
                ClipboardRepresentation::File {
                    name,
                    mime_type: Some(mime_type),
                    ..
                } if name == "report.pdf" && mime_type == "application/pdf"
            ));
            assert!(matches!(
                &values[1],
                ClipboardRepresentation::Uri { uri } if uri == "https://example.com"
            ));
        }

        /// 表示集合中图片字节变化时应生成不同变化令牌
        #[test]
        fn representation_sequence_includes_binary_data() {
            let first = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 3],
                },
            ]);
            let second = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 4],
                },
            ]);
            assert_ne!(
                representation_sequence(&first),
                representation_sequence(&second)
            );
        }

        /// 解析 xdotool 活动窗口与进程标识并拒绝无效输出
        #[test]
        fn xdotool_foreground_parsers_validate_window_and_pid() {
            assert_eq!(parse_xdotool_window(" 12345\n").unwrap(), "12345");
            assert_eq!(
                parse_xdotool_window("0").unwrap_err().code,
                "foreground_capture_failed"
            );
            assert_eq!(
                parse_xdotool_window("").unwrap_err().code,
                "foreground_capture_failed"
            );
            assert_eq!(
                parse_xdotool_window("abc").unwrap_err().code,
                "foreground_capture_failed"
            );
            assert_eq!(parse_xdotool_window_pid(" 4321 \n"), Some(4321));
            assert_eq!(parse_xdotool_window_pid("0"), None);
            assert_eq!(parse_xdotool_window_pid(""), None);
            assert_eq!(parse_xdotool_window_pid("unknown"), None);
        }

        /// 重复捕获到 LumaClip 自身时应保留已有外部目标
        #[test]
        fn x11_foreground_keeps_existing_target_when_self_is_foreground() {
            let next = decide_x11_foreground_window(Some("999"), 1000, "42", Some(1000))
                .expect("重复自身应保留已有外部目标");
            assert_eq!(next.as_deref(), Some("999"));
        }

        /// 确认外部进程后应更新前台窗口目标
        #[test]
        fn x11_foreground_updates_external_target() {
            let next = decide_x11_foreground_window(Some("999"), 1000, "42", Some(2000))
                .expect("外部窗口应被保存");
            assert_eq!(next.as_deref(), Some("42"));
        }

        /// 首次捕获即自身时应失败且不写入自身
        #[test]
        fn x11_foreground_rejects_first_self_capture() {
            let error = decide_x11_foreground_window(None, 1000, "42", Some(1000))
                .expect_err("首次自身窗口必须失败");
            assert_eq!(error.code, "foreground_capture_failed");
        }

        /// 无法确认 PID 时应返回捕获失败错误
        #[test]
        fn x11_foreground_rejects_unknown_pid() {
            let error = decide_x11_foreground_window(Some("999"), 1000, "42", None)
                .expect_err("无 PID 必须保守失败");
            assert_eq!(error.code, "foreground_capture_failed");
            let error = decide_x11_foreground_window(None, 1000, "42", None)
                .expect_err("首次无 PID 必须失败");
            assert_eq!(error.code, "foreground_capture_failed");
        }

        /// 曾捕获旧目标后 xdotool 执行失败时应清空旧目标并返回原错误
        #[test]
        fn x11_foreground_clears_existing_target_when_xdotool_fails() {
            let mut active_window = Some("999".to_owned());
            let error = remember_x11_foreground(&mut active_window, 1000, |_, _| {
                Err(PortError::new("clipboard_read_failed", "xdotool 不存在"))
            })
            .expect_err("xdotool 执行失败必须返回错误");
            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(error.message, "xdotool 未返回当前前台窗口");
            assert_eq!(active_window, None, "捕获失败后必须清空旧目标");
        }

        /// 曾捕获旧目标后活动窗口输出无效时应清空旧目标
        #[test]
        fn x11_foreground_clears_existing_target_when_window_output_invalid() {
            for output in ["", "0", "abc"] {
                let mut active_window = Some("999".to_owned());
                let error =
                    remember_x11_foreground(&mut active_window, 1000, |_, _| Ok(output.to_owned()))
                        .expect_err("无效活动窗口输出必须返回错误");
                assert_eq!(error.code, "foreground_capture_failed");
                assert_eq!(active_window, None, "输出 {output:?} 无效时必须清空旧目标");
            }
        }

        /// 曾捕获旧目标后查询窗口进程失败时应清空旧目标
        #[test]
        fn x11_foreground_clears_existing_target_when_pid_command_fails() {
            let mut active_window = Some("999".to_owned());
            let error = remember_x11_foreground(&mut active_window, 1000, |program, args| {
                assert_eq!(program, "xdotool");
                match args.first().copied() {
                    Some("getactivewindow") => Ok("42".to_owned()),
                    Some("getwindowpid") => {
                        Err(PortError::new("clipboard_read_failed", "查询窗口进程失败"))
                    }
                    _ => panic!("意外命令参数: {args:?}"),
                }
            })
            .expect_err("查询窗口进程失败必须返回错误");
            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(error.message, "无法确认当前 X11 前台窗口的进程标识");
            assert_eq!(active_window, None, "无法确认 PID 时必须清空旧目标");
        }

        /// 曾捕获旧目标后无法解析窗口进程标识时应清空旧目标
        #[test]
        fn x11_foreground_clears_existing_target_when_pid_output_invalid() {
            for pid_output in ["", "0", "unknown"] {
                let mut active_window = Some("999".to_owned());
                let error = remember_x11_foreground(&mut active_window, 1000, |_, args| {
                    let command = args.first().copied();
                    match command {
                        Some("getactivewindow") => Ok("42".to_owned()),
                        Some("getwindowpid") => Ok(pid_output.to_owned()),
                        _ => panic!("意外命令参数: {args:?}"),
                    }
                })
                .expect_err("无效 PID 输出必须返回错误");
                assert_eq!(error.code, "foreground_capture_failed");
                assert_eq!(
                    active_window, None,
                    "PID 输出 {pid_output:?} 无效时必须清空旧目标"
                );
            }
        }

        /// 当前前台为 LumaClip 自身时应保留已捕获的外部目标
        #[test]
        fn x11_remember_foreground_keeps_existing_target_when_self_is_foreground() {
            let mut active_window = Some("999".to_owned());
            remember_x11_foreground(&mut active_window, 1000, |_, args| {
                match args.first().copied() {
                    Some("getactivewindow") => Ok("42".to_owned()),
                    Some("getwindowpid") => Ok("1000".to_owned()),
                    _ => panic!("意外命令参数: {args:?}"),
                }
            })
            .expect("自身前台应保留已有外部目标");
            assert_eq!(active_window.as_deref(), Some("999"));
        }

        /// 确认外部进程后应更新已保存的前台窗口
        #[test]
        fn x11_foreground_replaces_existing_target_after_external_capture() {
            let mut active_window = Some("999".to_owned());
            remember_x11_foreground(&mut active_window, 1000, |_, args| {
                match args.first().copied() {
                    Some("getactivewindow") => Ok("42".to_owned()),
                    Some("getwindowpid") => Ok("2000".to_owned()),
                    _ => panic!("意外命令参数: {args:?}"),
                }
            })
            .expect("确认外部进程后应保存新窗口");
            assert_eq!(active_window.as_deref(), Some("42"));
        }

        /// 首次捕获失败时应保持空状态并返回原错误
        #[test]
        fn x11_foreground_first_capture_failure_keeps_empty_state() {
            let mut active_window = None;
            let error = remember_x11_foreground(&mut active_window, 1000, |_, _| {
                Err(PortError::new("clipboard_read_failed", "xdotool 不存在"))
            })
            .expect_err("首次捕获失败必须返回错误");
            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(error.message, "xdotool 未返回当前前台窗口");
            assert_eq!(active_window, None);
        }

        /// 首次捕获即 LumaClip 自身时应失败且不写入自身
        #[test]
        fn x11_foreground_first_self_capture_keeps_empty_state() {
            let mut active_window = None;
            let error = remember_x11_foreground(&mut active_window, 1000, |_, args| {
                match args.first().copied() {
                    Some("getactivewindow") => Ok("42".to_owned()),
                    Some("getwindowpid") => Ok("1000".to_owned()),
                    _ => panic!("意外命令参数: {args:?}"),
                }
            })
            .expect_err("首次捕获自身必须失败");
            assert_eq!(error.code, "foreground_capture_failed");
            assert_eq!(active_window, None);
        }

        /// 旧目标被失败捕获清空后不得再恢复到过期窗口
        #[test]
        fn x11_restore_previous_fails_after_failed_capture_clears_target() {
            let mut foreground = X11CommandForeground {
                active_window: Some("999".to_owned()),
            };
            let error = remember_x11_foreground(&mut foreground.active_window, 1000, |_, _| {
                Err(PortError::new("clipboard_read_failed", "xdotool 不存在"))
            })
            .expect_err("捕获失败必须返回错误");
            assert_eq!(error.code, "foreground_capture_failed");
            let restore_error = foreground
                .restore_previous()
                .expect_err("清空后不得恢复到过期窗口");
            assert_eq!(restore_error.code, "foreground_restore_failed");
            assert_eq!(restore_error.message, "没有可恢复的 X11 前台窗口");
        }
    }

    /// 解析 xdotool 返回的活动窗口标识
    ///
    /// @param output xdotool getactivewindow 的标准输出
    /// @return 非零十进制窗口标识
    /// @throws PortError 输出为空、不是十进制数字或为 0 时返回
    fn parse_xdotool_window(output: &str) -> Result<String, PortError> {
        let window = output.trim();
        if window.is_empty() || window == "0" || !window.chars().all(|value| value.is_ascii_digit())
        {
            return Err(PortError::new(
                "foreground_capture_failed",
                "xdotool 未返回当前前台窗口",
            ));
        }
        Ok(window.to_owned())
    }

    /// 解析 xdotool 返回的窗口进程标识
    ///
    /// @param output xdotool getwindowpid 的标准输出
    /// @return 可确认的正整数进程标识，无法确认时返回 `None`
    fn parse_xdotool_window_pid(output: &str) -> Option<u32> {
        let pid = output.trim();
        if pid.is_empty() || !pid.chars().all(|value| value.is_ascii_digit()) {
            return None;
        }
        let pid = pid.parse::<u32>().ok()?;
        if pid == 0 {
            None
        } else {
            Some(pid)
        }
    }

    /// 决定是否保存捕获到的 X11 前台窗口
    ///
    /// 当前窗口属于 LumaClip 自身时保留已有外部目标；首次即自身或无法确认外部 PID 时
    /// 失败关闭且不写入自身
    ///
    /// @param existing 已保存的外部窗口标识
    /// @param own_pid 当前 LumaClip 进程标识
    /// @param window 当前活动窗口标识
    /// @param window_pid 当前活动窗口的进程标识，无法确认时为 `None`
    /// @return 更新后应保存的外部窗口标识
    /// @throws PortError 首次捕获到自身或无法确认外部 PID 时返回
    fn decide_x11_foreground_window(
        existing: Option<&str>,
        own_pid: u32,
        window: &str,
        window_pid: Option<u32>,
    ) -> Result<Option<String>, PortError> {
        match window_pid {
            Some(pid) if pid == own_pid => {
                if existing.is_some() {
                    Ok(existing.map(str::to_owned))
                } else {
                    Err(PortError::new(
                        "foreground_capture_failed",
                        "当前前台窗口是 LumaClip 自身，且没有可保留的外部目标",
                    ))
                }
            }
            Some(_) => Ok(Some(window.to_owned())),
            None => Err(PortError::new(
                "foreground_capture_failed",
                "无法确认当前 X11 前台窗口的进程标识",
            )),
        }
    }

    /// 执行 xdotool 读取当前 X11 前台窗口标识与进程标识
    ///
    /// @param capture 执行外部命令的捕获函数
    /// @return 当前活动窗口标识与可能无法确认的进程标识
    /// @throws PortError xdotool 执行失败或活动窗口输出无效时返回
    fn capture_x11_foreground_window<F>(mut capture: F) -> Result<(String, Option<u32>), PortError>
    where
        F: FnMut(&str, &[&str]) -> Result<String, PortError>,
    {
        let window_output = capture("xdotool", &["getactivewindow"]).map_err(|_| {
            PortError::new("foreground_capture_failed", "xdotool 未返回当前前台窗口")
        })?;
        let window = parse_xdotool_window(&window_output)?;
        let pid_output = capture("xdotool", &["getwindowpid", window.as_str()]).map_err(|_| {
            PortError::new(
                "foreground_capture_failed",
                "无法确认当前 X11 前台窗口的进程标识",
            )
        })?;
        let window_pid = parse_xdotool_window_pid(&pid_output);
        Ok((window, window_pid))
    }

    /// 使用给定捕获器刷新已保存的 X11 外部前台窗口
    ///
    /// 捕获失败、输出无效或无法确认 PID 时清空旧外部目标后再返回原错误；当前窗口属于
    /// LumaClip 自身时保留已有外部目标，首次即自身时失败关闭
    ///
    /// @param active_window 当前保存的外部窗口标识
    /// @param own_pid 当前 LumaClip 进程标识
    /// @param capture 执行外部命令的捕获函数
    /// @return 捕获成功或自身前台保留旧目标时返回 `Ok(())`
    /// @throws PortError 无法确认当前外部目标或首次捕获到自身时返回
    fn remember_x11_foreground<F>(
        active_window: &mut Option<String>,
        own_pid: u32,
        mut capture: F,
    ) -> Result<(), PortError>
    where
        F: FnMut(&str, &[&str]) -> Result<String, PortError>,
    {
        let captured = match capture_x11_foreground_window(&mut capture) {
            Ok(captured) => captured,
            Err(error) => {
                // 无法确认当前外部目标时失败关闭，防止后续恢复到过期窗口
                *active_window = None;
                return Err(error);
            }
        };
        let (window, window_pid) = captured;
        match decide_x11_foreground_window(active_window.as_deref(), own_pid, &window, window_pid) {
            Ok(next) => {
                *active_window = next;
                Ok(())
            }
            Err(error) => {
                // 无法确认外部 PID 或首次即自身时丢弃旧状态，保持失败关闭
                *active_window = None;
                Err(error)
            }
        }
    }

    /// 通过 `xdotool` 保存并恢复 X11 原前台窗口
    ///
    /// 记录当前活动窗口标识，并在自动粘贴前通过 `windowactivate` 重新激活
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug, Default)]
    pub struct X11CommandForeground {
        active_window: Option<String>,
    }

    impl ForegroundWindowPort for X11CommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            remember_x11_foreground(&mut self.active_window, std::process::id(), capture)
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            let window = self.active_window.as_deref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 X11 前台窗口")
            })?;
            run("xdotool", &["windowactivate", window])
                .map_err(|_| PortError::new("foreground_restore_failed", "无法恢复原前台窗口"))
        }
    }

    /// 通过 `xdotool` 向恢复的 X11 窗口发送 Ctrl+V
    ///
    /// 发送前清除当前修饰键状态，避免残留组合键干扰粘贴
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct X11CommandAutoPaste;

    impl AutoPastePort for X11CommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run("xdotool", &["key", "--clearmodifiers", "ctrl+v"])
                .map_err(|_| PortError::new("auto_paste_failed", "自动粘贴失败，请手动粘贴"))
        }
    }

    /// 通过 X11 会话边界注册全局快捷键
    ///
    /// 当前宿主没有 X11 按键消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct X11CommandGlobalHotkey;

    impl GlobalHotkeyPort for X11CommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "X11 原生热键端口等待宿主消息循环接入",
            ))
        }
    }

    /// Linux X11 原生剪切板边界的兼容别名
    pub type X11NativeBoundary = X11CommandClipboard;
}

/// 非 Linux 构建的 X11 适配器边界
///
/// 本机测试使用 fake API，不链接任何 X11 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(all(not(target_os = "linux"), not(test)))]
pub mod native {
    /// 非 Linux 平台 X11 边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct X11NativeBoundary;
}

#[cfg(test)]
mod platform_tests {
    use super::*;
    use crate::fakes::{FakeAutoPaste, FakeClipboard, FakeForeground, FakeHistory};
    use crate::{ClipboardRepresentation, StaticCapabilities};
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::rc::Rc;

    /// X11/KDE 密码管理器提示应映射为排除敏感状态
    #[test]
    fn password_manager_hint_is_sensitive() {
        assert_eq!(
            crate::native_command::sensitive_state_from_hint("secret"),
            SensitiveState::Excluded
        );
        assert_eq!(
            crate::native_command::sensitive_state_from_hint("normal"),
            SensitiveState::Normal
        );
    }

    /// 仅有 xsel 时不得把无法可靠判定敏感声明的采集能力标为可用
    #[test]
    fn xsel_only_environment_does_not_claim_complete_clipboard_capability() {
        let capabilities = X11Capabilities::from_probe(true, false, true, false);
        assert_eq!(
            capabilities.clipboard,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11XselOnlyMissingXclip,
            }
        );
        assert_eq!(capabilities.source_app, CapabilityStatus::Available);
        assert!(matches!(
            capabilities.foreground_window,
            CapabilityStatus::Unavailable { .. }
        ));

        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            StaticCapabilities::new(capabilities.platform_capabilities()),
        );
        let events = service.capture(ClipboardObservation::new("xsel 普通文本", None, 10));
        assert!(
            matches!(
                events.as_slice(),
                [UiEvent::Error { code }] if *code == clipboard_domain::ErrorCode::ClipboardUnavailable
            ),
            "xsel-only 应返回显式能力错误而不是静默丢弃: {events:?}"
        );
    }

    /// 模拟 xclip/xsel 命令边界的假后端，用于跨平台验证 xsel-only 读取路径
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct FakeX11CommandBackend {
        xclip_available: bool,
        xsel_available: bool,
        values: HashMap<String, Result<String, PortError>>,
        /// 按命令与目标覆盖的读取结果
        program_values: HashMap<(String, String), Result<String, PortError>>,
        calls: Vec<(String, Vec<String>)>,
    }

    impl FakeX11CommandBackend {
        /// 创建只有 xsel 可用的假后端
        ///
        /// @param plain_text 纯文本读取结果
        /// @return xsel-only 假后端
        fn xsel_only(plain_text: &str) -> Self {
            let mut values = HashMap::new();
            values.insert("UTF8_STRING".to_owned(), Ok(plain_text.to_owned()));
            Self {
                xclip_available: false,
                xsel_available: true,
                values,
                program_values: HashMap::new(),
                calls: Vec::new(),
            }
        }

        /// 创建只有 xclip 可用的假后端
        ///
        /// @param plain_text 纯文本读取结果
        /// @return xclip-only 假后端
        fn xclip_only(plain_text: &str) -> Self {
            let mut values = HashMap::new();
            values.insert("UTF8_STRING".to_owned(), Ok(plain_text.to_owned()));
            Self {
                xclip_available: true,
                xsel_available: false,
                values,
                program_values: HashMap::new(),
                calls: Vec::new(),
            }
        }

        /// 创建同时启用 xclip 与 xsel 的假后端
        ///
        /// @param plain_text 纯文本读取结果
        /// @return 双工具可用的假后端
        fn xclip_and_xsel(plain_text: &str) -> Self {
            let mut backend = Self::xclip_only(plain_text);
            backend.xsel_available = true;
            backend
        }

        /// 设置指定目标类型的命令读取结果
        ///
        /// @param target MIME 或 X11 target 名称
        /// @param value 读取结果
        /// @return 更新后的假后端
        fn with_target(mut self, target: &str, value: Result<&str, PortError>) -> Self {
            self.values
                .insert(target.to_owned(), value.map(str::to_owned));
            self
        }

        /// 设置指定命令对指定目标的读取结果
        ///
        /// @param program 命令名
        /// @param target MIME 或 X11 target 名称
        /// @param value 读取结果
        /// @return 更新后的假后端
        fn with_program_target(
            mut self,
            program: &str,
            target: &str,
            value: Result<&str, PortError>,
        ) -> Self {
            self.program_values.insert(
                (program.to_owned(), target.to_owned()),
                value.map(str::to_owned),
            );
            self
        }

        /// 返回与真实工具一致的读取目标名称
        ///
        /// @param program 命令名
        /// @param args 命令参数
        /// @return 参数中显式请求的目标，否则为默认纯文本目标
        fn requested_target(program: &str, args: &[&str]) -> String {
            if program == "xclip" {
                args.windows(2)
                    .find(|pair| pair[0] == "-t")
                    .map_or_else(|| "UTF8_STRING".to_owned(), |pair| pair[1].to_owned())
            } else {
                "UTF8_STRING".to_owned()
            }
        }

        /// 模拟一次命令读取并记录调用参数
        ///
        /// @param program 命令名
        /// @param args 命令参数
        /// @return 目标对应的输出
        /// @throws PortError 命令不可用或目标读取失败时返回
        fn resolve(&mut self, program: &str, args: &[&str]) -> Result<String, PortError> {
            self.calls.push((
                program.to_owned(),
                args.iter().map(|value| (*value).to_owned()).collect(),
            ));
            let available = match program {
                "xclip" => self.xclip_available,
                "xsel" => self.xsel_available,
                _ => false,
            };
            if !available {
                return Err(PortError::new(
                    "clipboard_read_failed",
                    format!("无法执行 {program}"),
                ));
            }
            let target = Self::requested_target(program, args);
            if let Some(result) = self
                .program_values
                .get(&(program.to_owned(), target.clone()))
            {
                return result.clone();
            }
            self.values.get(&target).cloned().unwrap_or_else(|| {
                Err(PortError::new(
                    "clipboard_read_failed",
                    format!("目标 {target} 不可读"),
                ))
            })
        }
    }

    /// 构造剪切板超限错误
    ///
    /// @param target 触发超限的目标名称
    /// @return 使用稳定超限错误码的端口错误
    fn size_limit_error(target: &str) -> PortError {
        PortError::new(
            crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
            format!("{target} 超过剪切板大小上限"),
        )
    }

    impl command_reader::X11CommandBackend for FakeX11CommandBackend {
        fn command_available(&self, program: &str) -> bool {
            match program {
                "xclip" => self.xclip_available,
                "xsel" => self.xsel_available,
                _ => false,
            }
        }

        fn capture(&mut self, program: &str, args: &[&str]) -> Result<String, PortError> {
            self.resolve(program, args)
        }

        fn capture_bytes(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>, PortError> {
            self.resolve(program, args).map(String::into_bytes)
        }
    }

    /// xsel-only 缺少可靠 TARGETS 与提示查询时必须失败关闭，且不得传入不存在的 --target
    #[test]
    fn xsel_only_reader_fails_closed_without_unsupported_target_arguments() {
        let backend = FakeX11CommandBackend::xsel_only("来自 xsel 的普通文本");
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (representations, sensitive) = reader
            .read_snapshot_parts()
            .expect("xsel-only 应读取普通文本");

        assert_eq!(representations.plain_text(), Some("来自 xsel 的普通文本"));
        assert_eq!(
            sensitive,
            SensitiveState::Excluded,
            "无法查询 TARGETS 与密码管理器提示时必须保持失败关闭"
        );
        assert!(
            reader
                .backend
                .calls
                .iter()
                .all(|(program, _)| program == "xsel"),
            "xsel-only 场景不得调用不存在的 xclip: {:?}",
            reader.backend.calls
        );
        assert!(
            reader
                .backend
                .calls
                .iter()
                .all(|(_, args)| !args.iter().any(|arg| arg == "--target")),
            "xsel 不支持 --target 选项: {:?}",
            reader.backend.calls
        );
    }

    /// xclip 读取 TARGETS 与密码管理器提示时应使用稳定参数并保持失败关闭
    #[test]
    fn xclip_reader_reads_targets_and_password_hint_with_stable_arguments() {
        for (hint, expected) in [
            (Ok("public"), SensitiveState::Normal),
            (Ok("normal"), SensitiveState::Normal),
            (Ok("secret"), SensitiveState::Excluded),
            (Ok("unexpected"), SensitiveState::Excluded),
            (
                Err(PortError::new("clipboard_read_failed", "读取提示失败")),
                SensitiveState::Excluded,
            ),
        ] {
            let backend = FakeX11CommandBackend::xclip_only("普通文本")
                .with_target(
                    "TARGETS",
                    Ok("TARGETS\ntext/plain\nx-kde-passwordManagerHint"),
                )
                .with_target("x-kde-passwordManagerHint", hint);
            let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

            let (_, sensitive) = reader
                .read_snapshot_parts()
                .expect("声明提示时仍应读取到纯文本");

            assert_eq!(sensitive, expected);
            let hint_call = reader
                .backend
                .calls
                .iter()
                .find(|(_, args)| {
                    args.windows(2)
                        .any(|pair| pair[0] == "-t" && pair[1] == "x-kde-passwordManagerHint")
                })
                .expect("应通过 xclip 读取密码管理器提示");
            assert_eq!(hint_call.0, "xclip");
            assert_eq!(
                hint_call.1,
                [
                    "-selection",
                    "clipboard",
                    "-t",
                    "x-kde-passwordManagerHint",
                    "-o",
                ]
            );
            let targets_call = reader
                .backend
                .calls
                .iter()
                .find(|(_, args)| {
                    args.windows(2)
                        .any(|pair| pair[0] == "-t" && pair[1] == "TARGETS")
                })
                .expect("应通过 xclip 读取 TARGETS");
            assert_eq!(targets_call.0, "xclip");
            assert_eq!(
                targets_call.1,
                ["-selection", "clipboard", "-t", "TARGETS", "-o"]
            );
            assert!(reader.backend.calls.iter().any(|(program, args)| {
                program == "xclip" && args == &["-selection", "clipboard", "-t", "text/html", "-o"]
            }));
        }
    }

    /// xclip 确认未声明密码管理器提示时普通内容视为非敏感
    #[test]
    fn xclip_reader_keeps_normal_content_and_rich_html() {
        let backend = FakeX11CommandBackend::xclip_only("普通文本")
            .with_target("TARGETS", Ok("TARGETS\ntext/plain\ntext/html"))
            .with_target("text/html", Ok("<p>LumaClip</p>"));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (representations, sensitive) = reader
            .read_snapshot_parts()
            .expect("xclip 应读取纯文本与 HTML");

        assert_eq!(sensitive, SensitiveState::Normal);
        assert_eq!(representations.plain_text(), Some("普通文本"));
        assert!(representations
            .iter()
            .any(|value| matches!(value, ClipboardRepresentation::Html(html) if html == "<p>LumaClip</p>")));
        assert!(reader
            .backend
            .calls
            .iter()
            .all(|(program, _)| program == "xclip"));
    }

    /// TARGETS 查询与提示读取都失败时必须继续 fail-closed
    #[test]
    fn xclip_reader_fails_closed_when_targets_and_hint_unavailable() {
        let backend = FakeX11CommandBackend::xclip_only("普通文本");
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (_, sensitive) = reader.read_snapshot_parts().expect("纯文本本身仍可读取");

        assert_eq!(sensitive, SensitiveState::Excluded);
    }

    /// TARGETS 查询超限时必须透传稳定错误，而不是降级为敏感状态
    #[test]
    fn xclip_targets_size_limit_propagates_from_sensitive_detection() {
        let backend = FakeX11CommandBackend::xclip_only("普通文本")
            .with_target("TARGETS", Err(size_limit_error("TARGETS")))
            .with_target("x-kde-passwordManagerHint", Ok("normal"));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let error = reader
            .read_snapshot_parts()
            .expect_err("TARGETS 超限必须透传，而不是返回普通快照");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// x-kde-passwordManagerHint 查询超限时必须透传稳定错误，而不是失败关闭静默排除
    #[test]
    fn xclip_password_hint_size_limit_propagates_from_sensitive_detection() {
        let backend = FakeX11CommandBackend::xclip_only("普通文本")
            .with_target(
                "TARGETS",
                Ok("TARGETS\ntext/plain\nx-kde-passwordManagerHint"),
            )
            .with_target(
                "x-kde-passwordManagerHint",
                Err(size_limit_error("x-kde-passwordManagerHint")),
            );
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let error = reader
            .read_snapshot_parts()
            .expect_err("敏感提示超限必须透传，而不是返回排除状态");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// xclip 纯文本超限时必须立即失败，不得回退 xsel 或提交辅助表示的部分快照
    #[test]
    fn xclip_plain_text_size_limit_propagates_without_fallback_or_partial_snapshot() {
        for xsel_result in [Ok("来自 xsel 的正文"), Err(size_limit_error("xsel 纯文本"))] {
            let backend = FakeX11CommandBackend::xclip_and_xsel("不会使用")
                .with_target("UTF8_STRING", Err(size_limit_error("xclip 纯文本")))
                .with_program_target("xsel", "UTF8_STRING", xsel_result)
                .with_target("text/html", Ok("<p>部分 HTML</p>"));
            let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

            let error = reader
                .read_snapshot_parts()
                .expect_err("纯文本超限必须直接失败");
            assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
            assert!(
                reader
                    .backend
                    .calls
                    .iter()
                    .all(|(program, _)| program != "xsel"),
                "xclip 超限后不得回退 xsel: {:?}",
                reader.backend.calls
            );
            assert!(
                reader
                    .backend
                    .calls
                    .iter()
                    .all(|(_, args)| !args.windows(2).any(|pair| pair[0] == "-t")),
                "超限后不得继续读取辅助表示: {:?}",
                reader.backend.calls
            );
        }
    }

    /// xsel 回退读取超限时必须透传超限错误，不得被 xclip 的普通失败覆盖或降级为泛化错误
    #[test]
    fn xsel_fallback_size_limit_propagates_instead_of_generic_read_error() {
        let backend = FakeX11CommandBackend::xclip_and_xsel("不会使用")
            .with_program_target(
                "xclip",
                "UTF8_STRING",
                Err(PortError::new("clipboard_read_failed", "xclip 读取失败")),
            )
            .with_program_target("xsel", "UTF8_STRING", Err(size_limit_error("xsel 纯文本")))
            .with_target("text/html", Ok("<p>部分 HTML</p>"));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let error = reader
            .read_snapshot_parts()
            .expect_err("xsel 超限必须直接失败");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        assert_eq!(
            reader
                .backend
                .calls
                .iter()
                .filter(|(program, _)| program == "xclip")
                .count(),
            1,
            "xclip 普通失败后应继续回退 xsel"
        );
        assert_eq!(
            reader
                .backend
                .calls
                .iter()
                .filter(|(program, _)| program == "xsel")
                .count(),
            1,
            "xsel 超限后不得继续读取辅助表示"
        );
        assert_eq!(
            reader.backend.calls.len(),
            2,
            "超限后不得读取 TARGETS 或辅助表示"
        );
    }

    /// 仅 xsel 读取纯文本超限时不得退化为泛化的读取失败错误
    #[test]
    fn xsel_only_plain_text_size_limit_is_not_generalized() {
        let backend = FakeX11CommandBackend::xsel_only("不会使用")
            .with_target("UTF8_STRING", Err(size_limit_error("xsel 纯文本")));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let error = reader
            .read_snapshot_parts()
            .expect_err("xsel-only 超限必须直接失败");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 普通读取失败仍应回退 xsel 并保留可用正文
    #[test]
    fn xclip_generic_failure_still_falls_back_to_xsel_plain_text() {
        let backend = FakeX11CommandBackend::xclip_and_xsel("不会使用")
            .with_program_target(
                "xclip",
                "UTF8_STRING",
                Err(PortError::new("clipboard_read_failed", "xclip 读取失败")),
            )
            .with_program_target("xsel", "UTF8_STRING", Ok("来自 xsel 的正文"))
            .with_target("TARGETS", Ok("TARGETS\ntext/plain"));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (representations, sensitive) = reader
            .read_snapshot_parts()
            .expect("xclip 普通失败时应回退 xsel");
        assert_eq!(representations.plain_text(), Some("来自 xsel 的正文"));
        assert_eq!(sensitive, SensitiveState::Normal);
    }

    /// HTML、富文本、图片和 URI 列表超限时都必须立即失败，不得提交部分快照
    #[test]
    fn auxiliary_representation_size_limit_propagates_without_partial_snapshot() {
        for target in ["text/html", "text/rtf", "image/png", "text/uri-list"] {
            let backend = FakeX11CommandBackend::xclip_only("普通正文")
                .with_target("TARGETS", Ok("TARGETS\ntext/plain"))
                .with_target(target, Err(size_limit_error(target)));
            let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

            let error = reader
                .read_snapshot_parts()
                .expect_err("辅助表示超限必须直接失败");
            assert_eq!(
                error.code,
                crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                "目标 {target} 应透传超限错误"
            );
            assert!(
                reader.backend.calls.iter().all(|(_, args)| !args
                    .windows(2)
                    .any(|pair| pair[0] == "-t" && pair[1] == "TARGETS")),
                "目标 {target} 超限后不得继续读取敏感声明: {:?}",
                reader.backend.calls
            );
        }
    }

    /// 普通不可用或不支持的辅助表示仍应安全降级并保留纯文本
    #[test]
    fn unavailable_auxiliary_representations_still_degrade_safely() {
        let backend = FakeX11CommandBackend::xclip_only("普通正文")
            .with_target("TARGETS", Ok("TARGETS\ntext/plain"))
            .with_target(
                "text/html",
                Err(PortError::new("clipboard_read_failed", "不支持 HTML")),
            )
            .with_target(
                "text/rtf",
                Err(PortError::new("clipboard_read_failed", "不支持 RTF")),
            )
            .with_target(
                "image/png",
                Err(PortError::new("clipboard_read_failed", "不支持图片")),
            )
            .with_target(
                "text/uri-list",
                Err(PortError::new("clipboard_read_failed", "不支持 URI")),
            );
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (representations, sensitive) = reader
            .read_snapshot_parts()
            .expect("普通辅助表示失败应安全降级");
        assert_eq!(representations.plain_text(), Some("普通正文"));
        assert_eq!(representations.len(), 1);
        assert_eq!(sensitive, SensitiveState::Normal);
    }

    /// 普通纯文本不可用时仍应继续读取可用的辅助表示
    #[test]
    fn plain_text_unavailable_still_reads_rich_representation() {
        let backend = FakeX11CommandBackend::xclip_only("不会使用")
            .with_target(
                "UTF8_STRING",
                Err(PortError::new("clipboard_read_failed", "没有纯文本")),
            )
            .with_target("text/html", Ok("<p>仅富文本</p>"));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let (representations, _) = reader
            .read_snapshot_parts()
            .expect("普通纯文本不可用时应保留辅助表示");
        assert_eq!(representations.plain_text(), None);
        assert!(representations.iter().any(
            |value| matches!(value, ClipboardRepresentation::Html(html) if html == "<p>仅富文本</p>")
        ));
    }

    /// 稳定快照读取路径必须透传超限错误
    #[test]
    fn stable_snapshot_reader_propagates_size_limit_error() {
        let backend = FakeX11CommandBackend::xclip_only("不会使用")
            .with_target("UTF8_STRING", Err(size_limit_error("纯文本")));
        let mut reader = command_reader::X11ClipboardCommandReader::new(backend);

        let error = reader
            .read_snapshot_parts_stable(|| Ok(7))
            .expect_err("稳定快照读取必须透传超限错误");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 正文读取后切换到普通内容时必须丢弃混合代次快照，并重新读取稳定的新快照
    #[test]
    fn xclip_reader_discards_sensitive_content_changed_to_normal_before_marker_read() {
        /// 在首次正文读取后从敏感内容切换到普通内容的协议假后端
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct RacingX11Backend {
            generation: Rc<Cell<u64>>,
        }

        impl RacingX11Backend {
            /// 提取命令参数中显式请求的 X11 目标
            ///
            /// @param args 命令参数
            /// @return 参数中的目标名称，未指定时返回默认纯文本目标
            fn target<'a>(args: &'a [&'a str]) -> &'a str {
                args.windows(2)
                    .find(|pair| pair[0] == "-t")
                    .map_or("UTF8_STRING", |pair| pair[1])
            }
        }

        impl command_reader::X11CommandBackend for RacingX11Backend {
            fn command_available(&self, program: &str) -> bool {
                program == "xclip"
            }

            fn capture(&mut self, program: &str, args: &[&str]) -> Result<String, PortError> {
                if program != "xclip" {
                    return Err(PortError::new("clipboard_read_failed", "xclip 不可用"));
                }
                let target = Self::target(args);
                if target == "UTF8_STRING" && self.generation.get() == 1 {
                    // 返回旧代次内容的同时推进平台代次，模拟 A 已被 B 替换
                    self.generation.set(2);
                    return Ok("敏感正文 A".into());
                }
                match (self.generation.get(), target) {
                    (2, "UTF8_STRING") => Ok("普通正文 B".into()),
                    (2, "TARGETS") => Ok("TARGETS\ntext/plain".into()),
                    _ => Err(PortError::new("clipboard_read_failed", "目标不可读")),
                }
            }

            fn capture_bytes(
                &mut self,
                program: &str,
                args: &[&str],
            ) -> Result<Vec<u8>, PortError> {
                self.capture(program, args).map(String::into_bytes)
            }
        }

        let generation = Rc::new(Cell::new(1));
        let mut reader = command_reader::X11ClipboardCommandReader::new(RacingX11Backend {
            generation: Rc::clone(&generation),
        });
        let (representations, sensitive) = reader
            .read_snapshot_parts_stable(|| Ok(generation.get()))
            .expect("重试后应得到稳定的普通快照");

        assert_eq!(representations.plain_text(), Some("普通正文 B"));
        assert_eq!(sensitive, SensitiveState::Normal);
        assert_eq!(generation.get(), 2);
    }

    /// 来源应用只接受 CLIPBOARD selection owner 的 PID，不回退到当前活动窗口
    #[test]
    fn x11_source_app_uses_selection_owner_pid_without_active_window_fallback() {
        let source = source_app_from_selection_owner(
            || Some(4242),
            |pid| {
                assert_eq!(pid, 4242);
                Some("keepassxc\n".into())
            },
        );
        assert_eq!(
            source.as_ref().map(|app| app.process_name.as_str()),
            Some("keepassxc")
        );

        let missing = source_app_from_selection_owner(|| None, |_| Some("editor".into()));
        assert!(
            missing.is_none(),
            "selection owner 无 PID 时不得改用当前活动窗口"
        );
    }
}
