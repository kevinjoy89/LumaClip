use crate::TrayCommand;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};

const OPEN_HISTORY: &str = "lumaclip.open-history";
const OPEN_LIBRARY: &str = "lumaclip.open-library";
const PAUSE_CAPTURE: &str = "lumaclip.pause-capture";
const OPEN_SETTINGS: &str = "lumaclip.open-settings";
const QUIT: &str = "lumaclip.quit";

/// 原生系统托盘及其菜单的生命周期持有者。
///
/// 托盘图标必须保持在宿主事件循环线程上存活。菜单事件通过 [`poll_commands`] 转换为
/// 常驻运行时可以直接消费的 [`TrayCommand`]。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct NativeTray {
    _icon: TrayIcon,
    _menu: Menu,
    _items: [MenuItem; 5],
}

/// 创建系统托盘时的稳定错误。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Debug)]
pub struct NativeTrayError {
    message: String,
}

impl NativeTrayError {
    /// 返回面向诊断或能力提示的错误说明。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for NativeTrayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for NativeTrayError {}

impl NativeTray {
    /// 在当前宿主事件循环线程创建 LumaClip 托盘菜单。
    ///
    /// @return 托盘生命周期持有者
    /// @throws NativeTrayError 当前平台无法创建托盘时返回
    pub fn new() -> Result<Self, NativeTrayError> {
        let items = [
            MenuItem::with_id(OPEN_HISTORY, "打开历史", true, None),
            MenuItem::with_id(OPEN_LIBRARY, "打开 Library", true, None),
            MenuItem::with_id(PAUSE_CAPTURE, "暂停采集", true, None),
            MenuItem::with_id(OPEN_SETTINGS, "设置", true, None),
            MenuItem::with_id(QUIT, "退出", true, None),
        ];
        let menu = Menu::with_items(
            [
                &items[0] as &dyn tray_icon::menu::IsMenuItem,
                &items[1],
                &items[2],
                &items[3],
                &items[4],
            ]
            .as_slice(),
        )
        .map_err(|error| NativeTrayError {
            message: format!("创建托盘菜单失败: {error}"),
        })?;
        let icon =
            Icon::from_rgba([0x5B, 0x8F, 0xFF, 0xFF].repeat(16 * 16), 16, 16).map_err(|error| {
                NativeTrayError {
                    message: format!("创建托盘图标失败: {error}"),
                }
            })?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_icon(icon)
            .with_tooltip("LumaClip")
            .build()
            .map_err(|error| NativeTrayError {
                message: format!("创建系统托盘失败: {error}"),
            })?;
        Ok(Self {
            _icon: icon,
            _menu: menu,
            _items: items,
        })
    }

    /// 非阻塞读取当前已到达的托盘菜单事件。
    ///
    /// @return 转换成功的常驻托盘命令
    pub fn poll_commands() -> Vec<TrayCommand> {
        MenuEvent::receiver()
            .try_iter()
            .filter_map(|event| Self::command_for_id(event.id.as_ref()))
            .collect()
    }

    /// 将一个菜单标识转换为常驻运行时命令。
    ///
    /// @param id 菜单项标识
    /// @return 已知菜单项对应的命令
    pub fn command_for_id(id: &str) -> Option<TrayCommand> {
        match id {
            OPEN_HISTORY => Some(TrayCommand::OpenHistory),
            OPEN_LIBRARY => Some(TrayCommand::OpenLibrary),
            PAUSE_CAPTURE => Some(TrayCommand::PauseCapture),
            OPEN_SETTINGS => Some(TrayCommand::OpenSettings),
            QUIT => Some(TrayCommand::Quit),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_resident_menu_commands() {
        assert_eq!(
            NativeTray::command_for_id(OPEN_HISTORY),
            Some(TrayCommand::OpenHistory)
        );
        assert_eq!(
            NativeTray::command_for_id(OPEN_LIBRARY),
            Some(TrayCommand::OpenLibrary)
        );
        assert_eq!(
            NativeTray::command_for_id(PAUSE_CAPTURE),
            Some(TrayCommand::PauseCapture)
        );
        assert_eq!(
            NativeTray::command_for_id(OPEN_SETTINGS),
            Some(TrayCommand::OpenSettings)
        );
        assert_eq!(NativeTray::command_for_id(QUIT), Some(TrayCommand::Quit));
        assert_eq!(NativeTray::command_for_id("unknown"), None);
    }
}
