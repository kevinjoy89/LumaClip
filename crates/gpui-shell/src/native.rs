use crate::GpuiResidentShell;
use gpui::{div, prelude::*, px, rgb, size, App, Context, Render, Window};
use gpui_platform::application;

/// GPUI 快速选择器窗口的根视图
///
/// 该根视图只保存窗口绘制所需的稳定状态，显示和隐藏通过公开方法形成宿主 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickPickerRoot {
    visible: bool,
    empty: bool,
}

impl QuickPickerRoot {
    /// 根据常驻壳状态创建快速选择器根视图
    ///
    /// @param shell 常驻壳状态
    /// @return 可交给 GPUI 窗口的根视图
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        Self {
            visible: shell.view().quick_picker_visible,
            empty: shell.view().quick_picker_empty,
        }
    }

    /// 创建指定初始状态的快速选择器根视图
    ///
    /// @param visible 是否显示快速选择器内容
    /// @param empty 是否显示空状态
    /// @return 快速选择器根视图
    pub fn new(visible: bool, empty: bool) -> Self {
        Self { visible, empty }
    }

    /// 返回快速选择器是否显示
    ///
    /// @return 显示时返回 `true`
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 设置快速选择器显示状态
    ///
    /// @param visible 是否显示快速选择器内容
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// 显示快速选择器内容
    pub fn show(&mut self) {
        self.set_visible(true);
    }

    /// 隐藏快速选择器内容
    pub fn hide(&mut self) {
        self.set_visible(false);
    }

    /// 返回当前是否为空状态
    ///
    /// @return 没有历史条目时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// 更新空状态
    ///
    /// @param empty 没有历史条目时传入 `true`
    pub fn set_empty(&mut self, empty: bool) {
        self.empty = empty;
    }
}

impl Render for QuickPickerRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().when(self.visible, |root| {
            root.flex()
                .flex_col()
                .gap_3()
                .p_4()
                .bg(rgb(0xF4F5F7))
                .text_color(rgb(0x1D2025))
                .child("LumaClip")
                .child(if self.empty {
                    "没有剪切板历史"
                } else {
                    "剪切板历史"
                })
        })
    }
}

/// 启动真实 GPUI 常驻窗口宿主
///
/// 该入口创建 GPUI `Application` 并挂载 Quick Picker 根窗口。窗口初始隐藏，
/// 根视图的 `show`、`hide` 方法为全局快捷键和托盘适配器保留显示切换 seam
///
/// @param shell 已组装的常驻壳
pub fn run_native(shell: GpuiResidentShell) {
    let root = QuickPickerRoot::from_shell(&shell);
    application().run(move |cx: &mut App| {
        cx.open_window(
            gpui::WindowOptions {
                show: false,
                window_bounds: Some(gpui::WindowBounds::centered(
                    None,
                    size(px(640.0), px(480.0)),
                    cx,
                )),
                ..Default::default()
            },
            move |_, cx| cx.new(|_| root),
        )
        .detach_and_log_err(cx);
    });
}
