/// 运行 macOS pasteboard helper 占位进程
///
/// @return 进程退出码
fn main() -> std::process::ExitCode {
    #[cfg(target_os = "macos")]
    {
        if let Err(error) = lumaclip_application::macos_helper::run_helper_stdio() {
            eprintln!("{}", error.code().as_str());
            return std::process::ExitCode::FAILURE;
        }
    }
    std::process::ExitCode::SUCCESS
}
