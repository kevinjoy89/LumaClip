use crate::{Locale, Localizer, StringKey, TrayCommand};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};

const OPEN_HISTORY: &str = "lumaclip.open-history";
const OPEN_LIBRARY: &str = "lumaclip.open-library";
const PAUSE_CAPTURE: &str = "lumaclip.pause-capture";
const CHECK_FOR_UPDATES: &str = "lumaclip.check-for-updates";
const OPEN_SETTINGS: &str = "lumaclip.open-settings";
const QUIT: &str = "lumaclip.quit";

/// 暂停采集菜单项在 `NativeTray::items` 中的固定位置
const PAUSE_CAPTURE_INDEX: usize = 2;

/// 原生系统托盘及其菜单的生命周期持有者。
///
/// 托盘图标必须保持在宿主事件循环线程上存活。菜单事件通过 [`poll_commands`] 转换为
/// 常驻运行时可以直接消费的 [`TrayCommand`]。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct NativeTray {
    icon: TrayIcon,
    _menu: Menu,
    items: [MenuItem; 6],
    locale: Locale,
    capture_paused: bool,
}

/// 创建系统托盘时的稳定错误
///
/// 只保留固定错误码与说明，不携带底层托盘依赖的原始错误、路径或剪贴板内容
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeTrayError {
    code: &'static str,
    message: &'static str,
}

impl NativeTrayError {
    /// 创建托盘菜单失败时的稳定错误
    ///
    /// @return 不含底层菜单依赖详情的固定错误
    fn menu_failed() -> Self {
        Self {
            code: "tray_menu_failed",
            message: "tray menu creation failed (tray_menu_failed)",
        }
    }

    /// 创建托盘图标失败时的稳定错误
    ///
    /// @return 不含底层图标依赖详情的固定错误
    fn icon_failed() -> Self {
        Self {
            code: "tray_icon_failed",
            message: "tray icon creation failed (tray_icon_failed)",
        }
    }

    /// 创建系统托盘失败时的稳定错误
    ///
    /// @return 不含底层托盘依赖详情的固定错误
    fn build_failed() -> Self {
        Self {
            code: "tray_unavailable",
            message: "system tray unavailable (tray_unavailable)",
        }
    }

    /// 返回稳定错误码
    ///
    /// @return 固定错误码
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// 返回面向诊断或能力提示的错误说明
    ///
    /// @return 不包含原始依赖错误的固定说明
    pub fn message(&self) -> &str {
        self.message
    }
}

impl std::fmt::Display for NativeTrayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for NativeTrayError {}

impl NativeTray {
    /// 在当前宿主事件循环线程创建 LumaClip 托盘菜单。
    ///
    /// @param locale 托盘菜单初始语言
    /// @return 托盘生命周期持有者
    /// @throws NativeTrayError 当前平台无法创建托盘时返回
    pub fn new(locale: Locale) -> Result<Self, NativeTrayError> {
        // 逐项解构菜单文本，避免依赖数组下标与菜单顺序的隐式约定
        let [open_history, open_library, pause_capture, check_for_updates, open_settings, quit] =
            tray_labels(locale);
        let items = [
            MenuItem::with_id(OPEN_HISTORY, open_history, true, None),
            MenuItem::with_id(OPEN_LIBRARY, open_library, true, None),
            MenuItem::with_id(PAUSE_CAPTURE, pause_capture, true, None),
            MenuItem::with_id(CHECK_FOR_UPDATES, check_for_updates, true, None),
            MenuItem::with_id(OPEN_SETTINGS, open_settings, true, None),
            MenuItem::with_id(QUIT, quit, true, None),
        ];
        let mut menu_entries: Vec<&dyn tray_icon::menu::IsMenuItem> =
            Vec::with_capacity(items.len());
        for item in &items {
            menu_entries.push(item);
        }
        let menu =
            Menu::with_items(&menu_entries).map_err(|_error| NativeTrayError::menu_failed())?;
        let icon = Icon::from_rgba([0x5B, 0x8F, 0xFF, 0xFF].repeat(16 * 16), 16, 16)
            .map_err(|_error| NativeTrayError::icon_failed())?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_icon(icon)
            .with_tooltip(tray_tooltip(locale))
            .build()
            .map_err(|_error| NativeTrayError::build_failed())?;
        Ok(Self {
            icon,
            _menu: menu,
            items,
            locale,
            capture_paused: false,
        })
    }

    /// 跟随界面语言更新托盘菜单文本
    ///
    /// @param locale 新的界面语言
    pub fn set_locale(&mut self, locale: Locale) {
        if self.locale == locale {
            return;
        }
        let labels = tray_labels(locale);
        for (item, label) in self.items.iter().zip(labels) {
            item.set_text(label);
        }
        // 语言切换会重置全部菜单文本，暂停状态同步覆盖“恢复采集”标签
        let localizer = Localizer::new(locale);
        let pause_key = if self.capture_paused {
            StringKey::ResumeCapture
        } else {
            StringKey::PauseCapture
        };
        self.items[PAUSE_CAPTURE_INDEX].set_text(localizer.text(pause_key));
        // 产品名称随语言切换，托盘 tooltip 更新失败时保留原文本，不影响菜单可用性
        let _ = self.icon.set_tooltip(Some(tray_tooltip(locale)));
        self.locale = locale;
    }

    /// 根据采集暂停状态更新“暂停采集/恢复采集”菜单文本
    ///
    /// @param paused 当前是否暂停采集
    pub fn set_capture_paused(&mut self, paused: bool) {
        if self.capture_paused == paused {
            return;
        }
        let localizer = Localizer::new(self.locale);
        let key = if paused {
            StringKey::ResumeCapture
        } else {
            StringKey::PauseCapture
        };
        self.items[PAUSE_CAPTURE_INDEX].set_text(localizer.text(key));
        self.capture_paused = paused;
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
            CHECK_FOR_UPDATES => Some(TrayCommand::CheckForUpdates),
            OPEN_SETTINGS => Some(TrayCommand::OpenSettings),
            QUIT => Some(TrayCommand::Quit),
            _ => None,
        }
    }
}

/// 返回某个语言下六项托盘菜单的静态文本
///
/// @param locale 目标语言
/// @return 按菜单项顺序排列的文本
fn tray_labels(locale: Locale) -> [&'static str; 6] {
    let localizer = Localizer::new(locale);
    [
        localizer.text(StringKey::OpenHistory),
        localizer.text(StringKey::OpenLibrary),
        localizer.text(StringKey::PauseCapture),
        localizer.text(StringKey::CheckForUpdates),
        localizer.text(StringKey::Settings),
        localizer.text(StringKey::Quit),
    ]
}

/// 返回某个语言下托盘 tooltip 使用的产品名称
///
/// @param locale 目标语言
/// @return 中文界面的“流光剪”或英文界面的“Luma Clip”
fn tray_tooltip(locale: Locale) -> &'static str {
    Localizer::new(locale).text(StringKey::AppName)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 托盘菜单文本应随界面语言切换并保持顺序稳定
    #[test]
    fn tray_labels_follow_locale() {
        assert_eq!(
            tray_labels(Locale::ZhCn),
            [
                "打开历史",
                "打开 Library",
                "暂停采集",
                "检查更新",
                "设置",
                "退出"
            ]
        );
        assert_eq!(
            tray_labels(Locale::EnUs),
            [
                "Open history",
                "Open Library",
                "Pause capture",
                "Check for updates",
                "Settings",
                "Quit"
            ]
        );
    }

    /// 托盘 tooltip 的产品名称应遵循中文“流光剪”、英文“Luma Clip”的呈现规则
    #[test]
    fn tray_tooltip_follows_locale() {
        assert_eq!(tray_tooltip(Locale::ZhCn), "流光剪");
        assert_eq!(tray_tooltip(Locale::EnUs), "Luma Clip");
    }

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
            NativeTray::command_for_id(CHECK_FOR_UPDATES),
            Some(TrayCommand::CheckForUpdates)
        );
        assert_eq!(
            NativeTray::command_for_id(OPEN_SETTINGS),
            Some(TrayCommand::OpenSettings)
        );
        assert_eq!(NativeTray::command_for_id(QUIT), Some(TrayCommand::Quit));
        assert_eq!(NativeTray::command_for_id("unknown"), None);
    }

    /// 托盘创建错误只暴露稳定错误码与固定说明
    #[test]
    fn tray_errors_keep_only_stable_codes_and_fixed_messages() {
        let errors = [
            NativeTrayError::menu_failed(),
            NativeTrayError::icon_failed(),
            NativeTrayError::build_failed(),
        ];
        for error in errors {
            assert!(error.code().starts_with("tray_"));
            assert_eq!(error.to_string(), error.message());
            assert!(!error.to_string().contains('/'));
            assert!(!error.to_string().contains("clipboard-secret-body"));
        }
    }
}
