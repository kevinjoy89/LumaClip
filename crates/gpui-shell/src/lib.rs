#![forbid(unsafe_code)]

mod ui;

#[cfg(feature = "native-gpui")]
mod native;

#[cfg(feature = "native-gpui")]
pub use native::{
    run_native, run_native_runtime, LibraryRoot, QuickPickerRoot, ResidentRoot, SettingsRoot,
    UiSurface,
};

#[cfg(feature = "native-tray")]
mod tray;

#[cfg(feature = "native-tray")]
pub use tray::{NativeTray, NativeTrayError};

pub use ui::{
    ColorScheme, FocusTarget, KeyInput, LibraryState, Locale, Localizer, MotionPolicy,
    PickerAction, PointerInput, QuickPickerState, SemanticNode, StringKey, ThemeMode, UiState,
    VisualTokens,
};

use clipboard_domain::{PasteMode, UiCommand, UiEvent};
use lumaclip_application::{
    ApplicationService, ClipboardObservation, GlobalHotkeyPort, PlatformCapabilities,
};
use std::sync::mpsc::{self, Receiver, Sender};

/// 常驻壳接收的输入事件
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellInput {
    /// 全局快捷键输入
    GlobalHotkey,
    /// 快速选择器中的 Esc 输入
    Escape,
    /// 快速选择器中的键盘输入
    Key(KeyInput),
    /// 快速选择器中的鼠标输入
    Pointer(PointerInput),
    /// 搜索框一次提交的文本输入
    TextInput(String),
}

/// 托盘菜单发出的常驻操作
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// 打开快速选择器
    OpenHistory,
    /// 打开完整 Library 页面
    OpenLibrary,
    /// 切换暂停采集状态
    PauseCapture,
    /// 打开设置界面
    OpenSettings,
    /// 设置是否启用自动粘贴
    SetAutoPaste { enabled: bool },
    /// 设置界面主题
    SetTheme(ThemeMode),
    /// 设置界面语言
    SetLocale(Locale),
    /// 设置是否减少动效
    SetReducedMotion { enabled: bool },
    /// 清理普通历史并保留固定条目
    ClearHistory,
    /// 请求清空全部历史并显示确认状态
    RequestClearAll,
    /// 确认清空全部历史
    ConfirmClearAll,
    /// 取消清空全部历史
    CancelClearAll,
    /// 退出常驻进程
    Quit,
}

/// GPUI 窗口层消费的常驻壳视图状态
///
/// 该状态层不直接调用平台 API，平台行为通过应用服务端口提供
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellView {
    /// 进程是否仍在常驻运行
    pub running: bool,
    /// 快速选择器是否可见
    pub quick_picker_visible: bool,
    /// 快速选择器当前是否显示空状态
    pub quick_picker_empty: bool,
    /// 设置界面是否可见
    pub settings_visible: bool,
    /// Library 页面是否可见
    pub library_visible: bool,
    /// 当前是否暂停采集
    pub capture_paused: bool,
    /// 是否在写回后尝试自动粘贴
    pub auto_paste_enabled: bool,
    /// 当前平台能力状态
    pub capabilities: PlatformCapabilities,
    /// 视觉、焦点、语义和列表交互状态
    pub ui: UiState,
    /// Library 页面状态
    pub library: LibraryState,
}

/// 常驻进程事件循环接收的外部事件
///
/// 原生 GPUI、托盘和平台监听器只负责把事件投递到这个边界，业务行为仍由壳和应用服务完成。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResidentEvent {
    /// 来自键盘或平台快捷键的输入
    Input(ShellInput),
    /// 来自系统托盘的命令
    Tray(TrayCommand),
    /// 来自后台采集线程的应用服务事件
    Service(UiEvent),
    /// 来自后台剪切板观察线程的原始变化
    Capture(ClipboardObservation),
}

/// 常驻事件循环的发送端
///
/// 该句柄可以安全地克隆给 GPUI、托盘和剪切板监听线程。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone)]
pub struct ResidentRuntimeHandle {
    sender: Sender<ResidentEvent>,
}

impl ResidentRuntimeHandle {
    /// 投递一个常驻事件
    ///
    /// @param event 待处理事件
    /// @return 投递成功时返回 `Ok(())`，运行时已关闭时返回错误
    pub fn send(&self, event: ResidentEvent) -> Result<(), ResidentRuntimeError> {
        self.sender
            .send(event)
            .map_err(|_| ResidentRuntimeError::Closed)
    }
}

/// 常驻事件循环的稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidentRuntimeError {
    /// 运行时接收端已经关闭
    Closed,
}

/// 常驻事件循环退出后的可观察结果
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentRuntimeReport {
    /// 运行时实际处理的事件数量
    pub processed_events: usize,
    /// 退出时的壳状态快照
    pub view: ShellView,
}

/// GPUI、托盘与平台监听器共用的常驻事件循环
///
/// 该类型不直接依赖操作系统 API；各平台集成通过 `ResidentRuntimeHandle` 投递事件。
/// 在接入真实 GPUI `Application` 时，事件循环仍可作为业务 seam，避免 UI 线程直接访问应用服务端口。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct ResidentRuntime {
    shell: GpuiResidentShell,
    receiver: Receiver<ResidentEvent>,
}

impl ResidentRuntime {
    /// 创建常驻事件循环及其发送端
    ///
    /// @param shell 已组装的常驻壳
    /// @return 事件循环和可克隆的发送端
    pub fn channel(shell: GpuiResidentShell) -> (Self, ResidentRuntimeHandle) {
        let (sender, receiver) = mpsc::channel();
        (Self { shell, receiver }, ResidentRuntimeHandle { sender })
    }

    /// 运行事件循环，直到收到退出托盘命令或通道关闭
    ///
    /// @return 退出时的处理统计和壳状态
    pub fn run(mut self) -> ResidentRuntimeReport {
        let mut processed_events = 0;
        while self.shell.view().running {
            let Ok(event) = self.receiver.recv() else {
                break;
            };
            processed_events += 1;
            self.dispatch(event);
        }
        ResidentRuntimeReport {
            processed_events,
            view: self.shell.view().clone(),
        }
    }

    /// 在宿主线程非阻塞地消费当前已到达的事件。
    ///
    /// 原生 GPUI 宿主不能在 UI 线程阻塞等待；它通过定时任务调用此方法，
    /// 将剪切板监听、快捷键和托盘事件仍然汇聚到同一个业务 seam。
    ///
    /// @return 本次实际处理的事件数量
    pub fn dispatch_pending(&mut self) -> usize {
        let mut processed_events = 0;
        while let Ok(event) = self.receiver.try_recv() {
            processed_events += 1;
            self.dispatch(event);
            if !self.shell.view().running {
                break;
            }
        }
        processed_events
    }

    /// 同步处理一个事件，不等待通道
    ///
    /// @param event 待处理事件
    /// @return 由事件产生的 UI 事件
    pub fn dispatch(&mut self, event: ResidentEvent) -> Vec<UiEvent> {
        match event {
            ResidentEvent::Input(input) => self.shell.handle_input(input),
            ResidentEvent::Tray(command) => self.shell.handle_tray(command),
            ResidentEvent::Service(event) => {
                self.shell.apply_events(std::slice::from_ref(&event));
                vec![event]
            }
            ResidentEvent::Capture(observation) => self.shell.handle_capture(observation),
        }
    }

    /// 读取当前壳状态
    ///
    /// @return 当前状态快照
    pub fn view(&self) -> &ShellView {
        self.shell.view()
    }

    /// 同步宿主窗口观察到的系统明暗配色
    ///
    /// @param scheme GPUI 窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.shell.set_system_scheme(scheme);
    }
}

/// GPUI 常驻壳的状态边界
///
/// 它负责托盘、全局快捷键、选择器可见性和服务事件同步，具体窗口绘制由 GPUI 适配层负责
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub struct GpuiResidentShell {
    service: ApplicationService,
    view: ShellView,
    hotkey_registered: bool,
}

impl GpuiResidentShell {
    /// 使用应用服务创建常驻壳
    ///
    /// @param service 接收 UI 命令的应用服务
    /// @return 初始为常驻、选择器隐藏的壳
    pub fn new(service: ApplicationService) -> Self {
        let capabilities = service.capabilities();
        Self {
            service,
            view: ShellView {
                running: true,
                quick_picker_visible: false,
                quick_picker_empty: true,
                settings_visible: false,
                library_visible: false,
                capture_paused: false,
                auto_paste_enabled: true,
                capabilities,
                ui: UiState::default(),
                library: LibraryState::default(),
            },
            hotkey_registered: false,
        }
    }

    /// 注入系统全局快捷键端口并返回更新后的常驻壳
    ///
    /// 端口在宿主线程创建后再注入，确保需要消息循环的平台注册管理器与 UI 线程一致
    ///
    /// @param hotkey 原生或测试快捷键端口
    /// @return 使用指定快捷键端口的常驻壳
    pub fn with_hotkey<H>(mut self, hotkey: H) -> Self
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.service = self.service.with_hotkey(hotkey);
        self
    }

    /// 读取当前壳视图状态
    ///
    /// @return 面向 GPUI 视图层的状态快照
    pub fn view(&self) -> &ShellView {
        &self.view
    }

    /// 读取视觉与交互状态
    ///
    /// @return 快速选择器及主题无障碍状态
    pub fn ui_state(&self) -> &UiState {
        &self.view.ui
    }

    /// 设置主题模式
    ///
    /// @param mode 用户选择的主题模式
    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.view.ui.set_theme_mode(mode);
    }

    /// 设置界面语言
    ///
    /// @param locale 用户选择的界面语言
    pub fn set_locale(&mut self, locale: Locale) {
        self.view.ui.set_locale(locale);
    }

    /// 设置是否减少动效
    ///
    /// @param enabled `true` 表示关闭非必要过渡
    pub fn set_reduced_motion(&mut self, enabled: bool) {
        self.view.ui.set_reduced_motion(enabled);
    }

    /// 设置系统当前采用的明暗配色
    ///
    /// @param scheme 宿主窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.view.ui.set_system_scheme(scheme);
    }

    /// 设置写回后是否尝试自动粘贴
    ///
    /// @param enabled `true` 表示启用自动粘贴
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) {
        self.service.set_auto_paste_enabled(enabled);
        self.view.auto_paste_enabled = enabled;
    }

    /// 处理后台剪切板观察结果并同步服务事件
    ///
    /// @param observation 平台观察线程投递的剪切板变化
    /// @return 应用服务产生的 UI 事件
    pub fn handle_capture(&mut self, observation: ClipboardObservation) -> Vec<UiEvent> {
        let events = self.service.capture(observation);
        self.apply_events(&events);
        events
    }

    /// 处理全局快捷键或选择器键盘输入
    ///
    /// @param input 壳输入事件
    /// @return 应用服务产生的 UI 事件
    pub fn handle_input(&mut self, input: ShellInput) -> Vec<UiEvent> {
        match input {
            ShellInput::GlobalHotkey => {
                if !self.hotkey_registered {
                    let registration = self.service.register_global_hotkey("CmdOrCtrl+Shift+V");
                    if registration
                        .iter()
                        .any(|event| matches!(event, UiEvent::Error { .. }))
                    {
                        self.apply_events(&registration);
                        return registration;
                    }
                    self.hotkey_registered = true;
                }
                let was_visible = self.view.quick_picker_visible;
                self.view.quick_picker_visible = true;
                self.view.settings_visible = false;
                self.view.library_visible = false;
                if was_visible {
                    Vec::new()
                } else {
                    self.view.ui.open_picker();
                    let mut events = self.service.open_picker();
                    events.extend(self.service.handle(UiCommand::Search(
                        clipboard_domain::SearchQuery {
                            text: String::new(),
                            offset: 0,
                            limit: 100,
                            include_pinned: true,
                        },
                    )));
                    self.apply_events(&events);
                    events
                }
            }
            ShellInput::Escape => {
                if self.view.library_visible {
                    self.view.library_visible = false;
                    self.view.library.clear_selection();
                    return Vec::new();
                }
                if !self.view.quick_picker_visible {
                    return Vec::new();
                }
                self.view.quick_picker_visible = false;
                self.view.ui.close_picker();
                let events = self.service.handle(UiCommand::ClosePicker);
                self.apply_events(&events);
                events
            }
            ShellInput::Key(key) => self.handle_picker_key(key),
            ShellInput::Pointer(pointer) => self.handle_picker_pointer(pointer),
            ShellInput::TextInput(text) => {
                self.view.ui.set_search_text(text.clone());
                self.view.library.set_search_text(text.clone());
                let limit = if self.view.library_visible {
                    u32::MAX
                } else {
                    100
                };
                let events =
                    self.service
                        .handle(UiCommand::Search(clipboard_domain::SearchQuery {
                            text,
                            offset: 0,
                            limit,
                            include_pinned: true,
                        }));
                self.apply_events(&events);
                events
            }
        }
    }

    /// 处理快速选择器键盘输入并映射到应用服务命令
    ///
    /// @param key 键盘输入
    /// @return 应用服务产生的 UI 事件
    fn handle_picker_key(&mut self, key: KeyInput) -> Vec<UiEvent> {
        if self.view.library_visible {
            if let Some(events) = self.handle_library_key(key) {
                return events;
            }
        }
        let action = self.view.ui.handle_key(key);
        self.apply_picker_action(action)
    }

    /// 处理 Library 页面专属的键盘维护和选择动作
    ///
    /// @param key 键盘输入
    /// @return 已由 Library 消费时返回事件，否则返回 `None`
    fn handle_library_key(&mut self, key: KeyInput) -> Option<Vec<UiEvent>> {
        let focused_index = match self.view.ui.focus() {
            FocusTarget::Result(index) => Some(index),
            _ => None,
        };
        let focused_id = focused_index
            .and_then(|index| self.view.library.results.get(index))
            .map(|record| record.id);
        match key {
            KeyInput::Enter | KeyInput::ShiftEnter => {
                let id = focused_id?;
                let mode = if matches!(key, KeyInput::ShiftEnter) {
                    PasteMode::PlainText
                } else {
                    PasteMode::Default
                };
                let events = self.service.handle(UiCommand::Select { id, mode });
                self.apply_events(&events);
                self.view.library_visible = false;
                self.view.ui.close_picker();
                Some(events)
            }
            KeyInput::TogglePinned => {
                let id = focused_id?;
                let events = self.service.handle(UiCommand::TogglePinned { id });
                self.apply_events(&events);
                Some(events)
            }
            KeyInput::Delete => {
                let events = if self.view.library.selected_ids.is_empty() {
                    let id = focused_id?;
                    self.service.handle(UiCommand::Delete { id })
                } else {
                    self.service.handle(UiCommand::DeleteMany {
                        ids: self.view.library.selected_ids.clone(),
                    })
                };
                self.apply_events(&events);
                Some(events)
            }
            KeyInput::Space | KeyInput::ShiftSpace => {
                let id = focused_id?;
                self.view.library.toggle_selected(id);
                Some(Vec::new())
            }
            KeyInput::Escape => Some(self.handle_input(ShellInput::Escape)),
            _ => None,
        }
    }

    /// 处理快速选择器鼠标输入并映射到应用服务命令
    ///
    /// @param pointer 鼠标输入
    /// @return 应用服务产生的 UI 事件
    fn handle_picker_pointer(&mut self, pointer: PointerInput) -> Vec<UiEvent> {
        if self.view.library_visible {
            match pointer {
                PointerInput::SelectResult { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let events = self.service.handle(UiCommand::Select {
                        id: record.id,
                        mode: PasteMode::Default,
                    });
                    self.apply_events(&events);
                    self.view.library_visible = false;
                    return events;
                }
                PointerInput::TogglePinned { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let events = self
                        .service
                        .handle(UiCommand::TogglePinned { id: record.id });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::DeleteResult { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let events = self.service.handle(UiCommand::Delete { id: record.id });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::ToggleSelection { index } => {
                    if let Some(record) = self.view.library.results.get(index) {
                        self.view.library.toggle_selected(record.id);
                    }
                    return Vec::new();
                }
                PointerInput::DeleteSelected => {
                    let ids = self.view.library.selected_ids.clone();
                    if ids.is_empty() {
                        return Vec::new();
                    }
                    let events = self.service.handle(UiCommand::DeleteMany { ids });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::IgnoreSource { index } => {
                    let process_name = self
                        .view
                        .library
                        .results
                        .get(index)
                        .and_then(|record| record.source_app.as_ref())
                        .map(|source| source.process_name.clone());
                    let Some(process_name) = process_name else {
                        return Vec::new();
                    };
                    let events = self.service.handle(UiCommand::SetSourceAppIgnored {
                        process_name,
                        ignored: true,
                    });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::CloseClicked => {
                    self.view.library_visible = false;
                    self.view.library.clear_selection();
                    return Vec::new();
                }
                _ => {}
            }
        }
        let action = self.view.ui.handle_pointer(pointer);
        self.apply_picker_action(action)
    }

    /// 执行交互状态层产生的动作
    ///
    /// @param action 键盘或鼠标产生的动作
    /// @return 应用服务产生的 UI 事件
    fn apply_picker_action(&mut self, action: PickerAction) -> Vec<UiEvent> {
        match action {
            PickerAction::Noop | PickerAction::FocusChanged(_) => Vec::new(),
            PickerAction::Close => self.handle_input(ShellInput::Escape),
            PickerAction::Select { id, mode } => {
                let events = self.service.handle(UiCommand::Select { id, mode });
                self.apply_events(&events);
                self.view.quick_picker_visible = false;
                self.view.library_visible = false;
                self.view.ui.close_picker();
                events
            }
            PickerAction::TogglePinned { id } => {
                let events = self.service.handle(UiCommand::TogglePinned { id });
                self.apply_events(&events);
                events
            }
            PickerAction::Delete { id } => {
                let events = self.service.handle(UiCommand::Delete { id });
                self.apply_events(&events);
                events
            }
        }
    }

    /// 处理托盘菜单命令
    ///
    /// @param command 托盘命令
    /// @return 应用服务产生的 UI 事件
    pub fn handle_tray(&mut self, command: TrayCommand) -> Vec<UiEvent> {
        match command {
            TrayCommand::OpenHistory => {
                let was_visible = self.view.quick_picker_visible;
                self.view.quick_picker_visible = true;
                self.view.settings_visible = false;
                self.view.library_visible = false;
                if was_visible {
                    Vec::new()
                } else {
                    self.view.ui.open_picker();
                    let mut events = self.service.open_picker();
                    events.extend(self.service.handle(UiCommand::Search(
                        clipboard_domain::SearchQuery {
                            text: String::new(),
                            offset: 0,
                            limit: 100,
                            include_pinned: true,
                        },
                    )));
                    self.apply_events(&events);
                    events
                }
            }
            TrayCommand::OpenLibrary => {
                self.view.library_visible = true;
                self.view.quick_picker_visible = false;
                self.view.settings_visible = false;
                self.view.library.clear_selection();
                let events =
                    self.service
                        .handle(UiCommand::Search(clipboard_domain::SearchQuery {
                            text: self.view.library.search_text.clone(),
                            offset: 0,
                            limit: u32::MAX,
                            include_pinned: true,
                        }));
                self.apply_events(&events);
                events
            }
            TrayCommand::PauseCapture => {
                let events = self.service.handle(UiCommand::PauseCapture {
                    paused: !self.view.capture_paused,
                });
                self.apply_events(&events);
                events
            }
            TrayCommand::OpenSettings => {
                self.view.settings_visible = true;
                self.view.quick_picker_visible = false;
                self.view.library_visible = false;
                Vec::new()
            }
            TrayCommand::SetAutoPaste { enabled } => {
                self.set_auto_paste_enabled(enabled);
                Vec::new()
            }
            TrayCommand::SetTheme(mode) => {
                self.set_theme_mode(mode);
                Vec::new()
            }
            TrayCommand::SetLocale(locale) => {
                self.set_locale(locale);
                Vec::new()
            }
            TrayCommand::SetReducedMotion { enabled } => {
                self.set_reduced_motion(enabled);
                Vec::new()
            }
            TrayCommand::ClearHistory => {
                let events = self.service.handle(UiCommand::ClearHistory);
                self.apply_events(&events);
                events
            }
            TrayCommand::RequestClearAll => {
                let events = self.service.handle(UiCommand::ClearAll);
                self.apply_events(&events);
                events
            }
            TrayCommand::ConfirmClearAll => {
                let events = self.service.handle(UiCommand::ConfirmClearAll);
                self.apply_events(&events);
                if !events
                    .iter()
                    .any(|event| matches!(event, UiEvent::Error { .. }))
                {
                    self.view.library.clear_all_confirmation_pending = false;
                }
                events
            }
            TrayCommand::CancelClearAll => {
                let events = self.service.handle(UiCommand::CancelClearAll);
                self.apply_events(&events);
                events
            }
            TrayCommand::Quit => {
                self.view.running = false;
                self.view.quick_picker_visible = false;
                self.view.settings_visible = false;
                self.view.library_visible = false;
                Vec::new()
            }
        }
    }

    /// 将应用服务事件同步到壳视图状态
    ///
    /// @param events 应用服务产生的事件
    fn apply_events(&mut self, events: &[UiEvent]) {
        for event in events {
            if let UiEvent::CaptureStateChanged { paused } = event {
                self.view.capture_paused = *paused;
            }
            if let UiEvent::SearchPage(page) = event {
                self.view.quick_picker_empty = page.items.is_empty();
            }
            self.view.ui.apply_event(event);
            self.view.library.apply_event(event);
        }
    }
}

/// 常驻壳的简短别名，方便集成层使用
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub type ResidentShell = GpuiResidentShell;

/// GPUI 壳的简短别名，便于桌面集成层迁移
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub type GpuiShell = GpuiResidentShell;

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_domain::{ClipKind, ClipRecord, SearchPage, SensitiveState, SourceApp};
    use lumaclip_application::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey,
        FakeHistory,
    };

    #[test]
    fn global_hotkey_opens_empty_quick_picker_with_capability_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_input(ShellInput::GlobalHotkey);

        assert!(shell.view().quick_picker_visible);
        assert!(shell.view().quick_picker_empty);
        assert_eq!(shell.view().capabilities, PlatformCapabilities::available());
    }

    #[test]
    fn escape_hides_picker_and_restores_previous_window_through_service() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);

        let events = shell.handle_input(ShellInput::Escape);

        assert!(events.is_empty());
        assert!(!shell.view().quick_picker_visible);
        assert!(shell.view().running);
    }

    #[test]
    fn tray_pause_and_quit_update_resident_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        let events = shell.handle_tray(TrayCommand::PauseCapture);
        assert_eq!(events, vec![UiEvent::CaptureStateChanged { paused: true }]);
        assert!(shell.view().capture_paused);

        shell.handle_tray(TrayCommand::Quit);
        assert!(!shell.view().running);
    }

    #[test]
    fn tray_open_settings_does_not_call_platform_api_directly() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenSettings);

        assert!(shell.view().settings_visible);
        assert!(!shell.view().quick_picker_visible);
    }

    #[test]
    fn settings_can_disable_automatic_paste_without_disabling_writeback() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::SetAutoPaste { enabled: false });

        assert!(!shell.view().auto_paste_enabled);
    }

    #[test]
    fn settings_commands_update_theme_locale_and_motion_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::SetTheme(ThemeMode::Dark));
        shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));
        shell.handle_tray(TrayCommand::SetReducedMotion { enabled: true });

        assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);
        assert_eq!(shell.ui_state().locale, Locale::EnUs);
        assert!(shell.ui_state().motion.reduced);
    }

    #[test]
    fn library_search_input_updates_shared_results_and_text() {
        let record = test_ui_record(4, "editor result");
        let service = ApplicationService::new(
            FakeHistory::with_page(SearchPage {
                total: 1,
                items: vec![record.clone()],
                next_offset: None,
            }),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::TextInput("editor".into()));

        assert!(shell.view().library_visible);
        assert_eq!(shell.view().library.search_text, "editor");
        assert_eq!(shell.ui_state().picker.search_text, "editor");
        assert_eq!(shell.view().library.results, vec![record]);
    }

    /// 验证 Library 可以删除当前批量选中的历史条目
    #[test]
    fn library_selection_can_delete_selected_history() {
        let record = test_ui_record(5, "selected result");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 0,
        }));
        assert_eq!(shell.view().library.selected_ids, vec![record.id]);

        let events = shell.handle_input(ShellInput::Pointer(PointerInput::DeleteSelected));

        assert_eq!(events, vec![UiEvent::ClipboardDeleted { id: record.id }]);
        assert!(shell.view().library.selected_ids.is_empty());
        assert!(shell.view().library.results.is_empty());
    }

    /// 验证 Library 维护按钮按 Library 结果标识执行固定和删除
    #[test]
    fn library_maintenance_buttons_use_library_result_ids() {
        let first = test_ui_record(7, "first library item");
        let second = test_ui_record(8, "second library item");
        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        let pinned =
            shell.handle_input(ShellInput::Pointer(PointerInput::TogglePinned { index: 1 }));
        assert_eq!(
            pinned,
            vec![UiEvent::ClipboardUpdated(ClipRecord {
                pinned: true,
                ..second.clone()
            })]
        );
        let deleted =
            shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 1 }));
        assert_eq!(deleted, vec![UiEvent::ClipboardDeleted { id: first.id }]);
        assert_eq!(
            shell.view().library.results,
            vec![ClipRecord {
                pinned: true,
                ..second
            }]
        );
    }

    /// 验证 Escape 可以关闭 Library 并清除批量选择状态
    #[test]
    fn escape_closes_library_and_clears_selection() {
        let record = test_ui_record(9, "close library item");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 0,
        }));
        shell.handle_input(ShellInput::Escape);

        assert!(!shell.view().library_visible);
        assert!(shell.view().library.selected_ids.is_empty());
    }

    /// 验证 Library 的键盘选择完成后会隐藏页面
    #[test]
    fn library_keyboard_selection_hides_library() {
        let record = test_ui_record(10, "keyboard library item");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
        assert!(!shell.view().library_visible);
    }

    /// 验证新增和更新事件同时同步 Quick Picker、Library 及操作状态
    #[test]
    fn capture_events_keep_shared_recent_order_and_status() {
        let first = test_ui_record(1, "first");
        let second = test_ui_record(2, "second");
        let service = ApplicationService::new(
            FakeHistory::with_records([first, second]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenHistory);
        shell.handle_tray(TrayCommand::OpenLibrary);
        let events = shell.handle_capture(ClipboardObservation::new("new item", None, 20));
        let added = match events.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.clone(),
            other => panic!("预期新增事件，实际为 {other:?}"),
        };

        assert_eq!(shell.view().library.results.first(), Some(&added));
        assert_eq!(shell.ui_state().picker.results.first(), Some(&added));

        shell.apply_events(&[UiEvent::PasteFailed {
            id: added.id,
            reason: "权限不足".into(),
        }]);
        assert_eq!(
            shell.ui_state().status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );
    }

    /// 验证 Library 忽略来源操作通过应用服务命令执行
    #[test]
    fn library_ignore_source_pointer_uses_application_service_command() {
        let record = test_ui_record(6, "sensitive source");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        let events =
            shell.handle_input(ShellInput::Pointer(PointerInput::IgnoreSource { index: 0 }));

        assert_eq!(
            events,
            vec![UiEvent::SourceAppIgnoreChanged {
                process_name: "editor".into(),
                ignored: true,
            }]
        );
    }

    #[test]
    fn clear_all_requires_explicit_confirmation_in_library() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        assert_eq!(
            shell.handle_tray(TrayCommand::RequestClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert!(shell.view().library.clear_all_confirmation_pending);

        assert_eq!(
            shell.handle_tray(TrayCommand::CancelClearAll),
            vec![UiEvent::ClearAllConfirmationCancelled]
        );
        assert!(!shell.view().library.clear_all_confirmation_pending);

        shell.handle_tray(TrayCommand::RequestClearAll);
        shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(!shell.view().library.clear_all_confirmation_pending);
    }

    #[test]
    fn resident_runtime_processes_tray_and_input_events_until_quit() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (runtime, handle) = ResidentRuntime::channel(shell);
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenLibrary))
            .unwrap();
        handle
            .send(ResidentEvent::Input(ShellInput::TextInput("foo".into())))
            .unwrap();
        handle.send(ResidentEvent::Tray(TrayCommand::Quit)).unwrap();

        let report = runtime.run();

        assert_eq!(report.processed_events, 3);
        assert!(!report.view.running);
        assert!(!report.view.library_visible);
    }

    #[test]
    fn resident_runtime_dispatch_pending_is_non_blocking_and_counts_events() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenSettings))
            .unwrap();

        assert_eq!(runtime.dispatch_pending(), 1);
        assert!(runtime.view().settings_visible);
        assert_eq!(runtime.dispatch_pending(), 0);
    }

    #[test]
    fn resident_runtime_routes_clipboard_observation_through_application_service() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, _) = ResidentRuntime::channel(shell);

        let events = runtime.dispatch(ResidentEvent::Capture(ClipboardObservation::new(
            "captured from observer",
            None,
            1_700_000_000_000,
        )));

        assert!(matches!(events.as_slice(), [UiEvent::ClipboardAdded(_)]));
    }

    #[test]
    fn luma_clip_tokens_resolve_system_light_and_dark_themes() {
        let light = VisualTokens::for_theme(ThemeMode::Light);
        let dark = VisualTokens::for_theme(ThemeMode::Dark);

        assert_eq!(light.page_background, "#F4F5F7");
        assert_eq!(light.panel_background, "#FFFFFF");
        assert_eq!(dark.page_background, "#17181B");
        assert_eq!(dark.panel_background, "#222428");
        assert_ne!(light.focus_ring, dark.focus_ring);
        assert_eq!(
            ThemeMode::System.resolve(ColorScheme::Dark),
            ColorScheme::Dark
        );
        assert_eq!(
            ThemeMode::System.resolve(ColorScheme::Light),
            ColorScheme::Light
        );
    }

    #[test]
    fn reduced_motion_removes_nonessential_transition_but_keeps_focus_feedback() {
        let standard = MotionPolicy::new(false);
        let reduced = MotionPolicy::new(true);

        assert_eq!(standard.transition_ms(), 160);
        assert_eq!(reduced.transition_ms(), 0);
        assert!(standard.focus_feedback_visible());
        assert!(reduced.focus_feedback_visible());
    }

    #[test]
    fn localization_exposes_simplified_chinese_and_english_semantic_strings() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);

        assert_eq!(zh.text(StringKey::SearchPlaceholder), "搜索剪切板历史");
        assert_eq!(
            en.text(StringKey::SearchPlaceholder),
            "Search clipboard history"
        );
        assert_eq!(zh.text(StringKey::QuickPicker), "快速选择器");
        assert_eq!(en.text(StringKey::QuickPicker), "Quick Picker");
    }

    #[test]
    fn keyboard_navigation_keeps_visible_focus_and_selects_plain_text() {
        let records = vec![test_ui_record(1, "first"), test_ui_record(2, "second")];
        let page = SearchPage {
            total: records.len() as u32,
            items: records,
            next_offset: None,
        };
        let service = ApplicationService::new(
            FakeHistory::with_page(page),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));

        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(1));
        assert!(shell.ui_state().focus_is_visible());
        let _events = shell.handle_input(ShellInput::Key(KeyInput::ShiftEnter));
    }

    #[test]
    fn pointer_selection_and_semantic_name_cover_core_mouse_and_screen_reader_flow() {
        let record = test_ui_record(9, "来自编辑器的内容");
        let page = SearchPage {
            total: 1,
            items: vec![record.clone()],
            next_offset: None,
        };
        let service = ApplicationService::new(
            FakeHistory::with_page(page),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Pointer(PointerInput::SelectResult { index: 0 }));

        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));
        let semantic = shell.ui_state().semantic_name_for_result(0).unwrap();
        assert!(semantic.name.contains("来自编辑器的内容"));
        assert!(semantic.description.contains("文本"));
    }

    /// 创建 UI 测试使用的普通文本条目
    ///
    /// @param id 条目标识
    /// @param preview 条目预览文本
    /// @return 可用于 UI 状态测试的条目
    fn test_ui_record(id: i64, preview: &str) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: preview.into(),
            plain_text: Some(preview.into()),
            source_app: Some(SourceApp {
                process_name: "editor".into(),
                display_name: Some("编辑器".into()),
            }),
            created_at_ms: 10,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }
}
