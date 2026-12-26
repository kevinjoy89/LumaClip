//! 壳层状态转换的确定性性能冒烟测试
//!
//! 该文件输出冷启动、热键到首帧状态与滚动状态更新的耗时指标，供基准脚本采集
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

use clipboard_domain::{fixtures::generate_records, SearchPage};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::ApplicationService;
use lumaclip_gpui_shell::{FocusTarget, GpuiResidentShell, KeyInput, ShellInput};
use std::time::{Duration, Instant};

/// 构建用于测量壳层状态转换的一万条确定性结果夹具
///
/// @return 快速选择器首屏结果页
fn fixture_page() -> SearchPage {
    let records = generate_records(10_000);
    let first_page = records.iter().take(100).cloned().collect();
    SearchPage {
        total: records.len() as u32,
        items: first_page,
        next_offset: Some(100),
    }
}

/// 创建使用确定性 fake 端口的常驻壳
///
/// @param page 搜索页结果
/// @return 可直接驱动输入的常驻壳
fn resident_shell(page: SearchPage) -> GpuiResidentShell {
    let service = ApplicationService::new(
        FakeHistory::with_page(page),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );
    GpuiResidentShell::new(service).with_hotkey(FakeGlobalHotkey::default())
}

/// 测量服务壳冷启动、热键首帧状态和列表滚动状态更新
///
/// 这些指标覆盖不依赖图形会话的确定性状态边界，真实窗口绘制、GPU 帧时间以及
/// 平台进程资源仍由发布前在目标系统上运行的原生基准补充记录
#[test]
fn service_shell_performance_smoke() {
    let page = fixture_page();

    let started = Instant::now();
    let mut shell = resident_shell(page);
    let cold_start = started.elapsed();
    assert!(shell.view().running);
    assert!(!shell.view().quick_picker_visible);

    let started = Instant::now();
    shell.handle_input(ShellInput::GlobalHotkey);
    let hotkey_to_first_frame_state = started.elapsed();
    assert!(shell.view().quick_picker_visible);
    assert_eq!(shell.ui_state().picker.focus(), FocusTarget::Search);

    let started = Instant::now();
    for _ in 0..100 {
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
    }
    let scroll_state_updates = started.elapsed();
    assert_eq!(shell.ui_state().picker.focus(), FocusTarget::Result(99));

    assert!(cold_start < Duration::from_secs(2));
    assert!(hotkey_to_first_frame_state < Duration::from_secs(2));
    assert!(scroll_state_updates < Duration::from_secs(2));

    eprintln!(
        "benchmark.cold_start_ms={:.6}",
        cold_start.as_secs_f64() * 1_000.0
    );
    eprintln!(
        "benchmark.hotkey_to_first_frame_state_ms={:.6}",
        hotkey_to_first_frame_state.as_secs_f64() * 1_000.0
    );
    eprintln!(
        "benchmark.scroll_state_updates_ms={:.6}",
        scroll_state_updates.as_secs_f64() * 1_000.0
    );
}
