#![forbid(unsafe_code)]

use clipboard_domain::{UiCommand, UiEvent};
use lumaclip_application::{ApplicationService, PlatformCapabilities};

/// 常驻壳接收的输入事件
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellInput {
    /// 全局快捷键输入
    GlobalHotkey,
    /// 快速选择器中的 Esc 输入
    Escape,
}

/// 托盘菜单发出的常驻操作
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// 打开快速选择器
    OpenHistory,
    /// 切换暂停采集状态
    PauseCapture,
    /// 打开设置界面
    OpenSettings,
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
    /// 当前是否暂停采集
    pub capture_paused: bool,
    /// 当前平台能力状态
    pub capabilities: PlatformCapabilities,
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
                capture_paused: false,
                capabilities,
            },
        }
    }

    /// 读取当前壳视图状态
    ///
    /// @return 面向 GPUI 视图层的状态快照
    pub fn view(&self) -> &ShellView {
        &self.view
    }

    /// 处理全局快捷键或选择器键盘输入
    ///
    /// @param input 壳输入事件
    /// @return 应用服务产生的 UI 事件
    pub fn handle_input(&mut self, input: ShellInput) -> Vec<UiEvent> {
        match input {
            ShellInput::GlobalHotkey => {
                let was_visible = self.view.quick_picker_visible;
                self.view.quick_picker_visible = true;
                self.view.settings_visible = false;
                if was_visible {
                    Vec::new()
                } else {
                    let events = self.service.open_picker();
                    self.apply_events(&events);
                    events
                }
            }
            ShellInput::Escape => {
                if !self.view.quick_picker_visible {
                    return Vec::new();
                }
                self.view.quick_picker_visible = false;
                let events = self.service.handle(UiCommand::ClosePicker);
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
                if was_visible {
                    Vec::new()
                } else {
                    let events = self.service.open_picker();
                    self.apply_events(&events);
                    events
                }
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
                Vec::new()
            }
            TrayCommand::Quit => {
                self.view.running = false;
                self.view.quick_picker_visible = false;
                self.view.settings_visible = false;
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
    use lumaclip_application::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory,
    };

    #[test]
    fn global_hotkey_opens_empty_quick_picker_with_capability_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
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
        );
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
        );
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
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenSettings);

        assert!(shell.view().settings_visible);
        assert!(!shell.view().quick_picker_visible);
    }
}
