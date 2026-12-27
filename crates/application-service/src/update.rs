//! 在线更新核心契约、安全策略与状态机
//!
//! 遵循 ADR-0004 与 ADR-0006：
//! - 默认仅在用户主动触发时检查更新，启动自动检查默认关闭
//! - 仅向 GitHub Releases 发送匿名只读 HTTPS 请求，零遥测
//! - 强制校验 HTTPS 与 GitHub 官方域名白名单、严格语义版本递增与同 Release `.sha256`
//! - 发现新版本后仅进入 `Available` 状态，必须经用户显式调用 `download_and_apply` 才会下载
//! - 通过 `UpdatePort` 将策略状态机与网络下载/文件系统替换完全解耦

use std::fmt;
use std::path::{Path, PathBuf};

/// GitHub Releases 目标仓库（`owner/repo`）
pub const UPDATE_REPO: &str = "kevinjoy89/LumaClip";

/// 匿名只读 GitHub Releases 最新版本 API 端点
pub const UPDATE_LATEST_RELEASE_ENDPOINT: &str =
    "https://api.github.com/repos/kevinjoy89/LumaClip/releases/latest";

/// 允许访问的 GitHub 官方域名精确白名单
///
/// 下载器实现（包括每一次 HTTP 重定向）必须复用 [`validate_update_url`] 校验目标地址
pub const UPDATE_ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 在线更新稳定错误码
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UpdateErrorCode {
    /// 更新适配器未启用
    Disabled,
    /// 网络请求失败或超时
    NetworkFailed,
    /// 更新响应格式无效
    InvalidResponse,
    /// 目标地址未使用 HTTPS
    InsecureUrl,
    /// 目标主机不在 GitHub 官方白名单内
    HostDisallowed,
    /// Release 版本号无效
    InvalidVersion,
    /// 候选版本未严格高于当前版本（同版本或降级）
    VersionNotNewer,
    /// 未找到适用于当前平台的更新归档
    AssetMissing,
    /// 未找到匹配的 `.sha256` 校验文件
    ChecksumMissing,
    /// SHA-256 校验和不匹配或校验文件格式非法
    ChecksumMismatch,
    /// 下载失败或内容不完整
    DownloadFailed,
    /// 当前运行方式不支持原地替换（例如 macOS 非 `.app` 启动）
    UnsupportedInstall,
    /// 目标安装目录权限不足或只读
    PermissionDenied,
    /// 解压或原子替换失败（已中止并保留旧版本）
    ApplyFailed,
    /// 当前正在执行更新操作
    Busy,
    /// 未知更新错误
    Unknown,
}

impl UpdateErrorCode {
    /// 全部更新错误码变体，供穷举本地化与契约测试使用
    pub const ALL: &'static [Self] = &[
        Self::Disabled,
        Self::NetworkFailed,
        Self::InvalidResponse,
        Self::InsecureUrl,
        Self::HostDisallowed,
        Self::InvalidVersion,
        Self::VersionNotNewer,
        Self::AssetMissing,
        Self::ChecksumMissing,
        Self::ChecksumMismatch,
        Self::DownloadFailed,
        Self::UnsupportedInstall,
        Self::PermissionDenied,
        Self::ApplyFailed,
        Self::Busy,
        Self::Unknown,
    ];

    /// 返回稳定小写蛇形错误码
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "update_disabled",
            Self::NetworkFailed => "update_network_failed",
            Self::InvalidResponse => "update_invalid_response",
            Self::InsecureUrl => "update_insecure_url",
            Self::HostDisallowed => "update_host_disallowed",
            Self::InvalidVersion => "update_invalid_version",
            Self::VersionNotNewer => "update_version_not_newer",
            Self::AssetMissing => "update_asset_missing",
            Self::ChecksumMissing => "update_checksum_missing",
            Self::ChecksumMismatch => "update_checksum_mismatch",
            Self::DownloadFailed => "update_download_failed",
            Self::UnsupportedInstall => "update_unsupported_install",
            Self::PermissionDenied => "update_permission_denied",
            Self::ApplyFailed => "update_apply_failed",
            Self::Busy => "update_busy",
            Self::Unknown => "update_unknown_error",
        }
    }

    /// 将稳定错误码字符串映射为强类型枚举，未知输入映射为 `UpdateErrorCode::Unknown`
    pub fn from_code(code: &str) -> Self {
        match code.trim() {
            "update_disabled" => Self::Disabled,
            "update_network_failed" => Self::NetworkFailed,
            "update_invalid_response" => Self::InvalidResponse,
            "update_insecure_url" => Self::InsecureUrl,
            "update_host_disallowed" => Self::HostDisallowed,
            "update_invalid_version" => Self::InvalidVersion,
            "update_version_not_newer" => Self::VersionNotNewer,
            "update_asset_missing" => Self::AssetMissing,
            "update_checksum_missing" => Self::ChecksumMissing,
            "update_checksum_mismatch" => Self::ChecksumMismatch,
            "update_download_failed" => Self::DownloadFailed,
            "update_unsupported_install" => Self::UnsupportedInstall,
            "update_permission_denied" => Self::PermissionDenied,
            "update_apply_failed" => Self::ApplyFailed,
            "update_busy" => Self::Busy,
            "update_unknown_error" => Self::Unknown,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for UpdateErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 在线更新端口返回的脱敏错误
///
/// 不携带本地文件路径、响应正文或底层网络错误细节
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateError {
    /// 强类型错误码
    pub code: UpdateErrorCode,
    /// 可选的 GitHub Release 页面链接（经白名单校验后供用户手动下载）
    pub release_url: Option<String>,
}

impl UpdateError {
    /// 创建不附带 Release 链接的更新错误
    pub fn new(code: UpdateErrorCode) -> Self {
        Self {
            code,
            release_url: None,
        }
    }

    /// 创建附带 GitHub Release 页面链接的更新错误
    pub fn with_release_url(code: UpdateErrorCode, release_url: impl Into<String>) -> Self {
        let candidate = release_url.into();
        let validated = validate_release_page_url(&candidate)
            .ok()
            .map(|()| candidate);
        Self {
            code,
            release_url: validated,
        }
    }
}

/// 严格的三段式语义版本号（`MAJOR.MINOR.PATCH`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemanticVersion {
    /// 主版本号
    pub major: u64,
    /// 次版本号
    pub minor: u64,
    /// 修订版本号
    pub patch: u64,
}

impl fmt::Display for SemanticVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// 解析严格语义版本号，允许单个可选前缀 `v`
///
/// 拒绝空串、预发布/构建后缀、负号、非 ASCII 数字或多余分段
pub fn parse_semantic_version(input: &str) -> Result<SemanticVersion, UpdateErrorCode> {
    let trimmed = input.trim();
    let without_prefix = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts = without_prefix.split('.');
    let major = parse_semver_part(parts.next())?;
    let minor = parse_semver_part(parts.next())?;
    let patch = parse_semver_part(parts.next())?;
    if parts.next().is_some() {
        return Err(UpdateErrorCode::InvalidVersion);
    }
    Ok(SemanticVersion {
        major,
        minor,
        patch,
    })
}

fn parse_semver_part(part: Option<&str>) -> Result<u64, UpdateErrorCode> {
    let value = part.ok_or(UpdateErrorCode::InvalidVersion)?;
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err(UpdateErrorCode::InvalidVersion);
    }
    value
        .parse::<u64>()
        .map_err(|_| UpdateErrorCode::InvalidVersion)
}

/// 判断候选版本是否严格高于当前版本
pub fn is_newer_version(current: &str, candidate: &str) -> Result<bool, UpdateErrorCode> {
    let current_version = parse_semantic_version(current)?;
    let candidate_version = parse_semantic_version(candidate)?;
    Ok(candidate_version > current_version)
}

/// 校验更新请求或下载链接是否满足 HTTPS 与 GitHub 官方域名精确白名单
///
/// 下载器实现必须对初始地址与每一次重定向目标调用本函数
pub fn validate_update_url(url: &str) -> Result<(), UpdateErrorCode> {
    if url.is_empty()
        || url.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || url.contains('\\')
    {
        return Err(UpdateErrorCode::InsecureUrl);
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(UpdateErrorCode::InsecureUrl);
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(UpdateErrorCode::InsecureUrl);
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(UpdateErrorCode::HostDisallowed);
    }
    let host = match authority.split_once(':') {
        Some((host, port)) => {
            if port != "443" {
                return Err(UpdateErrorCode::HostDisallowed);
            }
            host
        }
        None => authority,
    };
    let normalized_host = host.to_ascii_lowercase();
    if UPDATE_ALLOWED_HOSTS
        .iter()
        .any(|allowed| *allowed == normalized_host)
    {
        Ok(())
    } else {
        Err(UpdateErrorCode::HostDisallowed)
    }
}

/// 解析已经通过 HTTPS/主机白名单检查的 URL 的归一化主机名与路径
fn split_validated_url_host_and_path(url: &str) -> Result<(String, &str), UpdateErrorCode> {
    validate_update_url(url)?;
    let (_, rest) = url.split_once("://").ok_or(UpdateErrorCode::InsecureUrl)?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host)
        .to_ascii_lowercase();
    let path = &rest[authority_end..];
    Ok((host, path))
}

/// 校验 GitHub Release 页面 URL（须位于 `https://github.com/kevinjoy89/LumaClip` 路径边界下）
pub fn validate_release_page_url(url: &str) -> Result<(), UpdateErrorCode> {
    let (host, path) = split_validated_url_host_and_path(url)?;
    if host != "github.com" {
        return Err(UpdateErrorCode::HostDisallowed);
    }
    let repo_prefix = format!("/{UPDATE_REPO}");
    let Some(suffix) = path.strip_prefix(&repo_prefix) else {
        return Err(UpdateErrorCode::HostDisallowed);
    };
    if suffix.is_empty() || suffix.starts_with(['/', '?', '#']) {
        Ok(())
    } else {
        Err(UpdateErrorCode::HostDisallowed)
    }
}

/// 校验 Release 资产或校验文件 URL
///
/// 须匹配 `https://github.com/kevinjoy89/LumaClip/releases/` 或官方发布资产 CDN 域名
pub fn validate_release_asset_url(url: &str) -> Result<(), UpdateErrorCode> {
    let (host, path) = split_validated_url_host_and_path(url)?;
    if matches!(
        host.as_str(),
        "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    ) {
        return Ok(());
    }
    if host == "github.com" && path.starts_with(&format!("/{UPDATE_REPO}/releases/")) {
        return Ok(());
    }
    Err(UpdateErrorCode::HostDisallowed)
}

/// 计算指定平台与架构对应的非 DMG 在线更新归档文件名
///
/// - macOS: `lumaclip-<version>-darwin-<arch>-app.tar.gz` (`arm64` / `x86_64`)
/// - Linux: `lumaclip-<version>-linux-<arch>.tar.gz` (`x86_64` / `aarch64`)
/// - Windows: `lumaclip-<version>-windows-<arch>.zip` (`X64` / `Arm64`)
pub fn expected_update_asset_name(version: &str, os: &str, arch: &str) -> Option<String> {
    let parsed = parse_semantic_version(version).ok()?;
    let normalized_os = os.trim().to_ascii_lowercase();
    let normalized_arch = arch.trim().to_ascii_lowercase();
    match normalized_os.as_str() {
        "macos" | "darwin" => {
            let darwin_arch = match normalized_arch.as_str() {
                "aarch64" | "arm64" => "arm64",
                "x86_64" | "amd64" => "x86_64",
                _ => return None,
            };
            Some(format!("lumaclip-{parsed}-darwin-{darwin_arch}-app.tar.gz"))
        }
        "linux" => {
            let linux_arch = match normalized_arch.as_str() {
                "x86_64" | "amd64" => "x86_64",
                "aarch64" | "arm64" => "aarch64",
                _ => return None,
            };
            Some(format!("lumaclip-{parsed}-linux-{linux_arch}.tar.gz"))
        }
        "windows" => {
            let win_arch = match normalized_arch.as_str() {
                "x86_64" | "amd64" | "x64" => "X64",
                "aarch64" | "arm64" => "Arm64",
                _ => return None,
            };
            Some(format!("lumaclip-{parsed}-windows-{win_arch}.zip"))
        }
        _ => None,
    }
}

/// 计算更新归档对应的 `.sha256` 校验文件名
pub fn expected_checksum_asset_name(asset_name: &str) -> String {
    format!("{asset_name}.sha256")
}

/// 解析 `.sha256` 校验文件内容并返回规范化的小写 64 位十六进制摘要
///
/// 支持 `<hex>  <filename>`、`<hex> *<filename>` 与纯 `<hex>` 格式；
/// 当校验文件包含文件名时，必须与 `expected_asset_name` 匹配
pub fn parse_sha256_file(
    contents: &str,
    expected_asset_name: &str,
) -> Result<String, UpdateErrorCode> {
    let mut lines = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let first_line = lines.next().ok_or(UpdateErrorCode::ChecksumMismatch)?;
    if lines.next().is_some() {
        return Err(UpdateErrorCode::ChecksumMismatch);
    }
    let mut parts = first_line.split_whitespace();
    let raw_hex = parts.next().ok_or(UpdateErrorCode::ChecksumMismatch)?;
    if raw_hex.len() != 64 || !raw_hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(UpdateErrorCode::ChecksumMismatch);
    }
    if let Some(raw_filename) = parts.next() {
        if parts.next().is_some() {
            return Err(UpdateErrorCode::ChecksumMismatch);
        }
        let cleaned_name = raw_filename.strip_prefix('*').unwrap_or(raw_filename);
        if cleaned_name != expected_asset_name {
            return Err(UpdateErrorCode::ChecksumMismatch);
        }
    }
    Ok(raw_hex.to_ascii_lowercase())
}

/// 比较预期与实际的 SHA-256 十六进制摘要（恒定时间字节折叠比较）
pub fn verify_sha256_match(expected_hex: &str, actual_hex: &str) -> Result<(), UpdateErrorCode> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = actual_hex.trim().to_ascii_lowercase();
    if expected.len() != 64
        || actual.len() != 64
        || !expected.bytes().all(|b| b.is_ascii_hexdigit())
        || !actual.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(UpdateErrorCode::ChecksumMismatch);
    }
    let diff = expected
        .bytes()
        .zip(actual.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if diff == 0 {
        Ok(())
    } else {
        Err(UpdateErrorCode::ChecksumMismatch)
    }
}

/// GitHub Release 单个资产信息
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateAssetInfo {
    /// 资产文件名
    pub name: String,
    /// HTTPS 下载地址
    pub download_url: String,
    /// 可选资产字节大小
    pub size_bytes: Option<u64>,
}

/// 已通过策略初筛的可用更新版本信息
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateReleaseInfo {
    /// 规范化语义版本号（不含前导 `v`）
    pub version: String,
    /// 经白名单校验的 GitHub Release 页面 URL
    pub release_url: String,
    /// 当前平台对应的更新归档资产
    pub asset: UpdateAssetInfo,
    /// 与更新归档配对的 `.sha256` 校验资产
    pub checksum_asset: UpdateAssetInfo,
}

/// `UpdatePort::fetch_latest_release` 返回的原始 Release 摘要
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseCheckResponse {
    /// Release tag 名称（例如 `v0.2.0`）
    pub tag_name: String,
    /// Release 页面 URL
    pub html_url: String,
    /// 该 Release 下全部资产列表
    pub assets: Vec<UpdateAssetInfo>,
}

/// 匿名只读更新检查请求（不包含任何设备标识或遥测字段）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCheckRequest {
    /// GitHub Releases latest API 端点
    pub endpoint: String,
    /// 目标仓库（`owner/repo`）
    pub repo: String,
    /// 目标操作系统标识
    pub os: String,
    /// 目标 CPU 架构标识
    pub arch: String,
}

/// 已下载待校验的更新载荷与校验文本
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedUpdate {
    /// 临时归档文件路径（不得写入用户可见日志）
    pub archive_path: PathBuf,
    /// 下载得到的 `.sha256` 文件文本
    pub checksum_text: String,
}

/// 在线更新显式状态机
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    /// 尚未检查更新
    #[default]
    Idle,
    /// 正在检查更新
    Checking,
    /// 已是最新版本
    UpToDate,
    /// 发现新版本，等待用户显式确认下载
    Available(UpdateReleaseInfo),
    /// 正在下载更新归档
    Downloading {
        /// 目标版本号
        version: String,
        /// 已下载字节数
        downloaded_bytes: u64,
        /// 预期总字节数（未知时为 `None`）
        total_bytes: Option<u64>,
    },
    /// 正在校验 SHA-256
    Verifying {
        /// 目标版本号
        version: String,
    },
    /// 正在执行原子替换并准备重启
    Applying {
        /// 目标版本号
        version: String,
    },
    /// 更新检查或应用失败
    Failed {
        /// 强类型错误码
        code: UpdateErrorCode,
        /// 可选的 GitHub Release 页面 URL（用于手动下载回退）
        release_url: Option<String>,
    },
}

/// 更新网络下载与平台原地替换边界
///
/// 实现层（如 GitHub Releases 适配器）负责：
/// 1. 匿名只读 HTTPS 请求，不附加遥测或设备标识
/// 2. 对每次重定向目标调用 [`validate_update_url`]
/// 3. 下载完成后返回临时文件与 `.sha256` 文本
/// 4. 在失败或取消时清理临时文件并保持旧版本完好
pub trait UpdatePort: Send {
    /// 当前运行环境是否支持原地替换更新
    ///
    /// 例如 macOS 上非 `.app` bundle 启动（开发构建）应返回 `false`
    fn supports_in_place_update(&self) -> bool {
        true
    }

    /// 匿名只读获取最新 GitHub Release 元数据
    fn fetch_latest_release(
        &mut self,
        request: &UpdateCheckRequest,
    ) -> Result<ReleaseCheckResponse, UpdateError>;

    /// 下载目标 Release 归档及 `.sha256` 校验文件，并通过回调上报字节进度
    fn download_release(
        &mut self,
        release: &UpdateReleaseInfo,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<DownloadedUpdate, UpdateError>;

    /// 计算已下载归档的 SHA-256 十六进制摘要（小写）
    fn compute_sha256(&mut self, archive_path: &Path) -> Result<String, UpdateError>;

    /// 清理已下载的临时文件
    fn cleanup_download(&mut self, downloaded: &DownloadedUpdate);

    /// 在校验通过后执行解压、原子替换并触发自动重启
    fn apply_and_relaunch(
        &mut self,
        release: &UpdateReleaseInfo,
        downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateError>;
}

/// 默认禁用的空更新端口（原生入口中替换为真实 GitHub Releases 适配器）
#[derive(Clone, Copy, Debug, Default)]
pub struct DisabledUpdatePort;

impl UpdatePort for DisabledUpdatePort {
    fn supports_in_place_update(&self) -> bool {
        false
    }

    fn fetch_latest_release(
        &mut self,
        _request: &UpdateCheckRequest,
    ) -> Result<ReleaseCheckResponse, UpdateError> {
        Err(UpdateError::new(UpdateErrorCode::Disabled))
    }

    fn download_release(
        &mut self,
        _release: &UpdateReleaseInfo,
        _on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<DownloadedUpdate, UpdateError> {
        Err(UpdateError::new(UpdateErrorCode::Disabled))
    }

    fn compute_sha256(&mut self, _archive_path: &Path) -> Result<String, UpdateError> {
        Err(UpdateError::new(UpdateErrorCode::Disabled))
    }

    fn cleanup_download(&mut self, _downloaded: &DownloadedUpdate) {}

    fn apply_and_relaunch(
        &mut self,
        _release: &UpdateReleaseInfo,
        _downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateError> {
        Err(UpdateError::new(UpdateErrorCode::Disabled))
    }
}

/// 在线更新核心服务
///
/// 集中管理版本比较、域名白名单、强制 `.sha256` 校验与显式用户确认流程
pub struct UpdateService {
    current_version: String,
    os: String,
    arch: String,
    port: Box<dyn UpdatePort>,
    state: UpdateState,
}

impl UpdateService {
    /// 创建绑定指定平台与端口的更新服务
    pub fn new(
        current_version: impl Into<String>,
        os: impl Into<String>,
        arch: impl Into<String>,
        port: impl UpdatePort + 'static,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            os: os.into(),
            arch: arch.into(),
            port: Box::new(port),
            state: UpdateState::Idle,
        }
    }

    /// 使用当前编译目标的平台与架构创建更新服务
    pub fn current_platform(
        current_version: impl Into<String>,
        port: impl UpdatePort + 'static,
    ) -> Self {
        Self::new(
            current_version,
            std::env::consts::OS,
            std::env::consts::ARCH,
            port,
        )
    }

    /// 创建默认禁用的更新服务
    pub fn disabled(current_version: impl Into<String>) -> Self {
        Self::current_platform(current_version, DisabledUpdatePort)
    }

    /// 返回当前运行版本号
    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    /// 返回当前更新状态
    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    /// 返回当前环境是否支持原地替换更新
    pub fn supports_in_place_update(&self) -> bool {
        self.port.supports_in_place_update()
    }

    /// 当状态为 `Available` 时返回可用版本详情
    pub fn available_release(&self) -> Option<&UpdateReleaseInfo> {
        match &self.state {
            UpdateState::Available(release) => Some(release),
            _ => None,
        }
    }

    /// 仅当 `auto_check_updates` 为 `true` 时在启动阶段触发更新检查
    pub fn run_startup_check_if_enabled(
        &mut self,
        auto_check_updates: bool,
    ) -> Option<&UpdateState> {
        if !auto_check_updates {
            return None;
        }
        Some(self.check_for_updates())
    }

    /// 手动检查更新，绝不会自动触发下载
    pub fn check_for_updates(&mut self) -> &UpdateState {
        self.check_for_updates_with(|_| {})
    }

    /// 检查更新并在每次状态迁移时通知观察回调
    pub fn check_for_updates_with(
        &mut self,
        mut on_state: impl FnMut(&UpdateState),
    ) -> &UpdateState {
        if self.is_busy() {
            return &self.state;
        }
        self.transition(UpdateState::Checking, &mut on_state);

        if let Err(code) = validate_update_url(UPDATE_LATEST_RELEASE_ENDPOINT) {
            return self.fail(code, None, &mut on_state);
        }

        let request = UpdateCheckRequest {
            endpoint: UPDATE_LATEST_RELEASE_ENDPOINT.to_owned(),
            repo: UPDATE_REPO.to_owned(),
            os: self.os.clone(),
            arch: self.arch.clone(),
        };
        let response = match self.port.fetch_latest_release(&request) {
            Ok(response) => response,
            Err(error) => {
                return self.fail(error.code, error.release_url, &mut on_state);
            }
        };

        let release_url = match validate_release_page_url(&response.html_url) {
            Ok(()) => response.html_url.clone(),
            Err(code) => {
                return self.fail(code, None, &mut on_state);
            }
        };

        let current = match parse_semantic_version(&self.current_version) {
            Ok(version) => version,
            Err(code) => {
                return self.fail(code, Some(release_url), &mut on_state);
            }
        };
        let candidate = match parse_semantic_version(&response.tag_name) {
            Ok(version) => version,
            Err(code) => {
                return self.fail(code, Some(release_url), &mut on_state);
            }
        };
        if candidate == current {
            self.transition(UpdateState::UpToDate, &mut on_state);
            return &self.state;
        }
        if candidate < current {
            return self.fail(
                UpdateErrorCode::VersionNotNewer,
                Some(release_url),
                &mut on_state,
            );
        }

        let normalized_version = candidate.to_string();
        let Some(expected_asset) =
            expected_update_asset_name(&normalized_version, &self.os, &self.arch)
        else {
            return self.fail(
                UpdateErrorCode::AssetMissing,
                Some(release_url),
                &mut on_state,
            );
        };

        let Some(asset) = response
            .assets
            .iter()
            .find(|item| item.name == expected_asset)
            .cloned()
        else {
            return self.fail(
                UpdateErrorCode::AssetMissing,
                Some(release_url),
                &mut on_state,
            );
        };

        let expected_checksum = expected_checksum_asset_name(&asset.name);
        let Some(checksum_asset) = response
            .assets
            .iter()
            .find(|item| item.name == expected_checksum)
            .cloned()
        else {
            return self.fail(
                UpdateErrorCode::ChecksumMissing,
                Some(release_url),
                &mut on_state,
            );
        };

        if let Err(code) = validate_release_asset_url(&asset.download_url)
            .and_then(|()| validate_release_asset_url(&checksum_asset.download_url))
        {
            return self.fail(code, Some(release_url), &mut on_state);
        }

        self.transition(
            UpdateState::Available(UpdateReleaseInfo {
                version: normalized_version,
                release_url,
                asset,
                checksum_asset,
            }),
            &mut on_state,
        );
        &self.state
    }

    /// 在用户显式确认后下载、校验并应用更新
    pub fn download_and_apply(&mut self) -> &UpdateState {
        self.download_and_apply_with(|_| {})
    }

    /// 下载、校验并应用更新，并在每次状态与进度更新时通知观察回调
    pub fn download_and_apply_with(
        &mut self,
        mut on_state: impl FnMut(&UpdateState),
    ) -> &UpdateState {
        let UpdateState::Available(release) = self.state.clone() else {
            return &self.state;
        };

        match is_newer_version(&self.current_version, &release.version) {
            Ok(true) => {}
            Ok(false) => {
                return self.fail(
                    UpdateErrorCode::VersionNotNewer,
                    Some(release.release_url),
                    &mut on_state,
                );
            }
            Err(code) => {
                return self.fail(code, Some(release.release_url), &mut on_state);
            }
        }

        if let Err(code) = validate_release_page_url(&release.release_url)
            .and_then(|()| validate_release_asset_url(&release.asset.download_url))
            .and_then(|()| validate_release_asset_url(&release.checksum_asset.download_url))
        {
            let valid_release_url = validate_release_page_url(&release.release_url)
                .ok()
                .map(|()| release.release_url);
            return self.fail(code, valid_release_url, &mut on_state);
        }

        if !self.port.supports_in_place_update() {
            return self.fail(
                UpdateErrorCode::UnsupportedInstall,
                Some(release.release_url),
                &mut on_state,
            );
        }

        let version = release.version.clone();
        self.transition(
            UpdateState::Downloading {
                version: version.clone(),
                downloaded_bytes: 0,
                total_bytes: release.asset.size_bytes,
            },
            &mut on_state,
        );

        let downloaded = {
            let state_slot = &mut self.state;
            let version_ref = version.as_str();
            let mut on_progress = |downloaded_bytes: u64, total_bytes: Option<u64>| {
                *state_slot = UpdateState::Downloading {
                    version: version_ref.to_owned(),
                    downloaded_bytes,
                    total_bytes,
                };
                on_state(state_slot);
            };
            self.port.download_release(&release, &mut on_progress)
        };
        let downloaded = match downloaded {
            Ok(downloaded) => downloaded,
            Err(error) => {
                return self.fail(
                    error.code,
                    error.release_url.or(Some(release.release_url)),
                    &mut on_state,
                );
            }
        };

        self.transition(
            UpdateState::Verifying {
                version: version.clone(),
            },
            &mut on_state,
        );

        let expected_sha256 =
            match parse_sha256_file(&downloaded.checksum_text, &release.asset.name) {
                Ok(hex) => hex,
                Err(code) => {
                    self.port.cleanup_download(&downloaded);
                    return self.fail(code, Some(release.release_url), &mut on_state);
                }
            };

        let actual_sha256 = match self.port.compute_sha256(&downloaded.archive_path) {
            Ok(hex) => hex,
            Err(error) => {
                self.port.cleanup_download(&downloaded);
                return self.fail(
                    error.code,
                    error.release_url.or(Some(release.release_url)),
                    &mut on_state,
                );
            }
        };

        if let Err(code) = verify_sha256_match(&expected_sha256, &actual_sha256) {
            self.port.cleanup_download(&downloaded);
            return self.fail(code, Some(release.release_url), &mut on_state);
        }

        self.transition(
            UpdateState::Applying {
                version: version.clone(),
            },
            &mut on_state,
        );

        if let Err(error) = self.port.apply_and_relaunch(&release, &downloaded) {
            self.port.cleanup_download(&downloaded);
            return self.fail(
                error.code,
                error.release_url.or(Some(release.release_url)),
                &mut on_state,
            );
        }
        &self.state
    }

    fn is_busy(&self) -> bool {
        matches!(
            self.state,
            UpdateState::Checking
                | UpdateState::Downloading { .. }
                | UpdateState::Verifying { .. }
                | UpdateState::Applying { .. }
        )
    }

    fn fail(
        &mut self,
        code: UpdateErrorCode,
        release_url: Option<String>,
        on_state: &mut impl FnMut(&UpdateState),
    ) -> &UpdateState {
        self.transition(UpdateState::Failed { code, release_url }, on_state);
        &self.state
    }

    fn transition(&mut self, next: UpdateState, on_state: &mut impl FnMut(&UpdateState)) {
        self.state = next;
        on_state(&self.state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    const VALID_SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const WRONG_SHA256: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    #[derive(Clone, Default)]
    struct FakeState {
        check_requests: Vec<UpdateCheckRequest>,
        download_calls: usize,
        apply_calls: usize,
        cleanup_calls: usize,
    }

    struct FakeUpdatePort {
        in_place_supported: bool,
        fetch_result: Option<Result<ReleaseCheckResponse, UpdateError>>,
        progress_ticks: Vec<(u64, Option<u64>)>,
        download_result: Option<Result<DownloadedUpdate, UpdateError>>,
        actual_sha256: Result<String, UpdateError>,
        apply_result: Result<(), UpdateError>,
        shared: Arc<Mutex<FakeState>>,
    }

    impl FakeUpdatePort {
        fn with_release(tag: &str, asset_name: &str) -> (Self, Arc<Mutex<FakeState>>) {
            let checksum_name = expected_checksum_asset_name(asset_name);
            let shared = Arc::new(Mutex::new(FakeState::default()));
            let port = Self {
                in_place_supported: true,
                fetch_result: Some(Ok(ReleaseCheckResponse {
                    tag_name: tag.to_owned(),
                    html_url: format!("https://github.com/{UPDATE_REPO}/releases/tag/{tag}"),
                    assets: vec![
                        UpdateAssetInfo {
                            name: asset_name.to_owned(),
                            download_url: format!(
                                "https://github.com/{UPDATE_REPO}/releases/download/{tag}/{asset_name}"
                            ),
                            size_bytes: Some(1_024),
                        },
                        UpdateAssetInfo {
                            name: checksum_name.clone(),
                            download_url: format!(
                                "https://objects.githubusercontent.com/lumaclip/{checksum_name}"
                            ),
                            size_bytes: Some(96),
                        },
                    ],
                })),
                progress_ticks: vec![(256, Some(1_024)), (1_024, Some(1_024))],
                download_result: Some(Ok(DownloadedUpdate {
                    archive_path: PathBuf::from("/tmp/fake-update.tar.gz"),
                    checksum_text: format!("{VALID_SHA256}  {asset_name}\n"),
                })),
                actual_sha256: Ok(VALID_SHA256.to_owned()),
                apply_result: Ok(()),
                shared: Arc::clone(&shared),
            };
            (port, shared)
        }
    }

    impl UpdatePort for FakeUpdatePort {
        fn supports_in_place_update(&self) -> bool {
            self.in_place_supported
        }

        fn fetch_latest_release(
            &mut self,
            request: &UpdateCheckRequest,
        ) -> Result<ReleaseCheckResponse, UpdateError> {
            self.shared
                .lock()
                .expect("fake state lock")
                .check_requests
                .push(request.clone());
            self.fetch_result
                .take()
                .unwrap_or_else(|| Err(UpdateError::new(UpdateErrorCode::NetworkFailed)))
        }

        fn download_release(
            &mut self,
            _release: &UpdateReleaseInfo,
            on_progress: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<DownloadedUpdate, UpdateError> {
            self.shared.lock().expect("fake state lock").download_calls += 1;
            for &(downloaded, total) in &self.progress_ticks {
                on_progress(downloaded, total);
            }
            self.download_result
                .take()
                .unwrap_or_else(|| Err(UpdateError::new(UpdateErrorCode::DownloadFailed)))
        }

        fn compute_sha256(&mut self, _archive_path: &Path) -> Result<String, UpdateError> {
            self.actual_sha256.clone()
        }

        fn cleanup_download(&mut self, _downloaded: &DownloadedUpdate) {
            self.shared.lock().expect("fake state lock").cleanup_calls += 1;
        }

        fn apply_and_relaunch(
            &mut self,
            _release: &UpdateReleaseInfo,
            _downloaded: &DownloadedUpdate,
        ) -> Result<(), UpdateError> {
            self.shared.lock().expect("fake state lock").apply_calls += 1;
            self.apply_result.clone()
        }
    }

    #[test]
    fn error_code_round_trips_and_is_unique() {
        let mut seen = HashSet::new();
        for &code in UpdateErrorCode::ALL {
            assert!(seen.insert(code.as_str()));
            assert_eq!(UpdateErrorCode::from_code(code.as_str()), code);
            assert_eq!(code.to_string(), code.as_str());
        }
        assert_eq!(
            UpdateErrorCode::from_code("arbitrary-untrusted"),
            UpdateErrorCode::Unknown
        );
    }

    #[test]
    fn validates_https_and_exact_github_host_allowlist() {
        for allowed in [
            "https://api.github.com/repos/kevinjoy89/LumaClip/releases/latest",
            "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0",
            "https://objects.githubusercontent.com/asset/123",
            "https://release-assets.githubusercontent.com/asset/456",
            "https://api.github.com:443/repos/kevinjoy89/LumaClip/releases/latest",
        ] {
            assert_eq!(
                validate_update_url(allowed),
                Ok(()),
                "expected allowed: {allowed}"
            );
        }
        assert_eq!(
            validate_release_page_url("https://github.com/kevinjoy89/LumaClip"),
            Ok(())
        );
        assert_eq!(
            validate_release_page_url("https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0"),
            Ok(())
        );
        for bad_page in [
            "https://github.com/kevinjoy89/LumaClipEvil/releases/tag/v0.2.0",
            "https://github.com/other/repo/releases/tag/v0.2.0",
            "https://api.github.com/repos/kevinjoy89/LumaClip/releases/latest",
            "https://objects.githubusercontent.com/asset/123",
        ] {
            assert_eq!(
                validate_release_page_url(bad_page),
                Err(UpdateErrorCode::HostDisallowed),
                "expected disallowed release page: {bad_page}"
            );
        }
        for ok_asset in [
            "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
            "https://objects.githubusercontent.com/asset/123",
            "https://release-assets.githubusercontent.com/asset/456",
        ] {
            assert_eq!(
                validate_release_asset_url(ok_asset),
                Ok(()),
                "expected allowed asset: {ok_asset}"
            );
        }
        for bad_asset in [
            "https://github.com/kevinjoy89/LumaClip/archive/main.zip",
            "https://github.com/other/repo/releases/download/v0.2.0/app.tar.gz",
            "https://api.github.com/repos/kevinjoy89/LumaClip/releases/latest",
        ] {
            assert_eq!(
                validate_release_asset_url(bad_asset),
                Err(UpdateErrorCode::HostDisallowed),
                "expected disallowed asset: {bad_asset}"
            );
        }
        for insecure in [
            "",
            "http://api.github.com/repos/kevinjoy89/LumaClip/releases/latest",
            "file:///etc/passwd",
            "ftp://github.com/file",
            "https://api.github.com/path with spaces",
            "https://api.github.com\\evil",
        ] {
            assert_eq!(
                validate_update_url(insecure),
                Err(UpdateErrorCode::InsecureUrl),
                "expected insecure: {insecure}"
            );
        }
        for disallowed in [
            "https://evil.example/update.tar.gz",
            "https://github.com.evil.example/update.tar.gz",
            "https://evil-github.com/update.tar.gz",
            "https://api.github.com@evil.example/update.tar.gz",
            "https://api.github.com:8443/repos/kevinjoy89/LumaClip/releases/latest",
            "https://raw.githubusercontent.com/kevinjoy89/LumaClip/main/LICENSE",
        ] {
            assert_eq!(
                validate_update_url(disallowed),
                Err(UpdateErrorCode::HostDisallowed),
                "expected disallowed: {disallowed}"
            );
        }
    }

    #[test]
    fn parses_and_compares_strict_semantic_versions() {
        assert_eq!(
            parse_semantic_version("v0.2.0"),
            Ok(SemanticVersion {
                major: 0,
                minor: 2,
                patch: 0
            })
        );
        assert_eq!(
            parse_semantic_version("1.10.3"),
            Ok(SemanticVersion {
                major: 1,
                minor: 10,
                patch: 3
            })
        );
        for invalid in [
            "",
            "v",
            "0.2",
            "0.2.0.1",
            "0.2.0-beta.1",
            "0.2.a",
            "-1.0.0",
            "01.02.03",
            "1.00.0",
            "0.01.0",
            "0.1.00",
        ] {
            assert_eq!(
                parse_semantic_version(invalid),
                Err(UpdateErrorCode::InvalidVersion),
                "expected invalid: {invalid}"
            );
        }
        assert_eq!(is_newer_version("0.1.0", "v0.2.0"), Ok(true));
        assert_eq!(is_newer_version("0.2.0", "v0.2.0"), Ok(false));
        assert_eq!(is_newer_version("0.2.0", "0.1.9"), Ok(false));
    }

    #[test]
    fn computes_platform_specific_update_asset_names() {
        assert_eq!(
            expected_update_asset_name("v0.2.0", "macos", "aarch64").as_deref(),
            Some("lumaclip-0.2.0-darwin-arm64-app.tar.gz")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "macos", "x86_64").as_deref(),
            Some("lumaclip-0.2.0-darwin-x86_64-app.tar.gz")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "linux", "x86_64").as_deref(),
            Some("lumaclip-0.2.0-linux-x86_64.tar.gz")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "linux", "aarch64").as_deref(),
            Some("lumaclip-0.2.0-linux-aarch64.tar.gz")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "windows", "x86_64").as_deref(),
            Some("lumaclip-0.2.0-windows-X64.zip")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "windows", "aarch64").as_deref(),
            Some("lumaclip-0.2.0-windows-Arm64.zip")
        );
        assert_eq!(
            expected_update_asset_name("0.2.0", "freebsd", "x86_64"),
            None
        );
    }

    #[test]
    fn parses_and_verifies_sha256_files() {
        let asset = "lumaclip-0.2.0-darwin-arm64-app.tar.gz";
        assert_eq!(
            parse_sha256_file(&format!("{VALID_SHA256}  {asset}\n"), asset),
            Ok(VALID_SHA256.to_owned())
        );
        assert_eq!(
            parse_sha256_file(
                &format!("{} *{asset}\n", VALID_SHA256.to_uppercase()),
                asset
            ),
            Ok(VALID_SHA256.to_owned())
        );
        assert_eq!(
            parse_sha256_file(&format!("{VALID_SHA256}\n"), asset),
            Ok(VALID_SHA256.to_owned())
        );
        assert_eq!(
            parse_sha256_file(&format!("{VALID_SHA256}  other.tar.gz\n"), asset),
            Err(UpdateErrorCode::ChecksumMismatch)
        );
        assert_eq!(
            parse_sha256_file("not-a-valid-sha256\n", asset),
            Err(UpdateErrorCode::ChecksumMismatch)
        );
        assert_eq!(verify_sha256_match(VALID_SHA256, VALID_SHA256), Ok(()));
        assert_eq!(
            verify_sha256_match(VALID_SHA256, WRONG_SHA256),
            Err(UpdateErrorCode::ChecksumMismatch)
        );
    }

    #[test]
    fn check_does_not_auto_download_and_download_drives_full_state_machine() {
        let asset = "lumaclip-0.2.0-darwin-arm64-app.tar.gz";
        let (port, shared) = FakeUpdatePort::with_release("v0.2.0", asset);
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);

        let mut check_transitions = Vec::new();
        service.check_for_updates_with(|state| check_transitions.push(state.clone()));

        assert!(matches!(check_transitions[0], UpdateState::Checking));
        assert!(matches!(service.state(), UpdateState::Available(info) if info.version == "0.2.0"));
        {
            let recorded = shared.lock().expect("fake state lock");
            assert_eq!(recorded.download_calls, 0);
            assert_eq!(recorded.check_requests.len(), 1);
            assert_eq!(
                recorded.check_requests[0].endpoint,
                UPDATE_LATEST_RELEASE_ENDPOINT
            );
            assert_eq!(recorded.check_requests[0].repo, UPDATE_REPO);
        }

        let mut apply_transitions = Vec::new();
        service.download_and_apply_with(|state| apply_transitions.push(state.clone()));
        assert!(matches!(
            apply_transitions[0],
            UpdateState::Downloading {
                downloaded_bytes: 0,
                total_bytes: Some(1_024),
                ..
            }
        ));
        assert!(apply_transitions.iter().any(|state| matches!(
            state,
            UpdateState::Downloading {
                downloaded_bytes: 256,
                total_bytes: Some(1_024),
                ..
            }
        )));
        assert!(apply_transitions
            .iter()
            .any(|state| matches!(state, UpdateState::Verifying { .. })));
        assert!(matches!(
            service.state(),
            UpdateState::Applying { version } if version == "0.2.0"
        ));
        let recorded = shared.lock().expect("fake state lock");
        assert_eq!(recorded.download_calls, 1);
        assert_eq!(recorded.apply_calls, 1);
        assert_eq!(recorded.cleanup_calls, 0);
    }

    #[test]
    fn startup_check_respects_opt_in_flag() {
        let asset = "lumaclip-0.2.0-linux-x86_64.tar.gz";
        let (port, shared) = FakeUpdatePort::with_release("v0.2.0", asset);
        let mut service = UpdateService::new("0.1.0", "linux", "x86_64", port);

        assert!(service.run_startup_check_if_enabled(false).is_none());
        assert_eq!(service.state(), &UpdateState::Idle);
        assert!(shared
            .lock()
            .expect("fake state lock")
            .check_requests
            .is_empty());

        assert!(service.run_startup_check_if_enabled(true).is_some());
        assert!(matches!(service.state(), UpdateState::Available(_)));
        assert_eq!(
            shared.lock().expect("fake state lock").check_requests.len(),
            1
        );
    }

    #[test]
    fn same_version_is_up_to_date_and_downgrade_is_rejected() {
        let asset = "lumaclip-0.2.0-linux-x86_64.tar.gz";
        let (same_port, _) = FakeUpdatePort::with_release("v0.2.0", asset);
        let mut same_service = UpdateService::new("0.2.0", "linux", "x86_64", same_port);
        assert_eq!(same_service.check_for_updates(), &UpdateState::UpToDate);

        let (old_port, _) = FakeUpdatePort::with_release("v0.1.9", asset);
        let mut old_service = UpdateService::new("0.2.0", "linux", "x86_64", old_port);
        assert!(matches!(
            old_service.check_for_updates(),
            UpdateState::Failed {
                code: UpdateErrorCode::VersionNotNewer,
                release_url: Some(_),
            }
        ));
    }

    #[test]
    fn rejects_missing_checksum_and_disallowed_asset_url() {
        let asset = "lumaclip-0.2.0-darwin-arm64-app.tar.gz";
        let (mut missing_checksum, _) = FakeUpdatePort::with_release("v0.2.0", asset);
        if let Some(Ok(ref mut resp)) = missing_checksum.fetch_result {
            resp.assets.retain(|item| !item.name.ends_with(".sha256"));
        }
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", missing_checksum);
        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Failed {
                code: UpdateErrorCode::ChecksumMissing,
                ..
            }
        ));

        let (mut bad_host, _) = FakeUpdatePort::with_release("v0.2.0", asset);
        if let Some(Ok(ref mut resp)) = bad_host.fetch_result {
            resp.assets[0].download_url = "https://evil.example/payload.tar.gz".to_owned();
        }
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", bad_host);
        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Failed {
                code: UpdateErrorCode::HostDisallowed,
                ..
            }
        ));

        let (mut bad_page, _) = FakeUpdatePort::with_release("v0.2.0", asset);
        if let Some(Ok(ref mut resp)) = bad_page.fetch_result {
            resp.html_url =
                "https://github.com/kevinjoy89/LumaClipEvil/releases/tag/v0.2.0".to_owned();
        }
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", bad_page);
        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Failed {
                code: UpdateErrorCode::HostDisallowed,
                release_url: None,
            }
        ));

        let (mut bad_asset_path, _) = FakeUpdatePort::with_release("v0.2.0", asset);
        if let Some(Ok(ref mut resp)) = bad_asset_path.fetch_result {
            resp.assets[0].download_url =
                "https://github.com/other/repo/releases/download/v0.2.0/payload.tar.gz".to_owned();
        }
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", bad_asset_path);
        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Failed {
                code: UpdateErrorCode::HostDisallowed,
                ..
            }
        ));
    }

    #[test]
    fn checksum_mismatch_cleans_up_and_never_applies() {
        let asset = "lumaclip-0.2.0-darwin-arm64-app.tar.gz";
        let (mut port, shared) = FakeUpdatePort::with_release("v0.2.0", asset);
        port.actual_sha256 = Ok(WRONG_SHA256.to_owned());
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);

        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Available(_)
        ));
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Failed {
                code: UpdateErrorCode::ChecksumMismatch,
                ..
            }
        ));
        let recorded = shared.lock().expect("fake state lock");
        assert_eq!(recorded.download_calls, 1);
        assert_eq!(recorded.cleanup_calls, 1);
        assert_eq!(recorded.apply_calls, 0);
    }

    #[test]
    fn unsupported_non_app_bundle_refuses_download_with_release_url() {
        let asset = "lumaclip-0.2.0-darwin-arm64-app.tar.gz";
        let (mut port, shared) = FakeUpdatePort::with_release("v0.2.0", asset);
        port.in_place_supported = false;
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);

        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Available(_)
        ));
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Failed {
                code: UpdateErrorCode::UnsupportedInstall,
                release_url: Some(url),
            } if url == "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0"
        ));
        let recorded = shared.lock().expect("fake state lock");
        assert_eq!(recorded.download_calls, 0);
        assert_eq!(recorded.apply_calls, 0);
    }

    #[test]
    fn apply_failure_cleans_up_and_reports_rollback_error() {
        let asset = "lumaclip-0.2.0-windows-X64.zip";
        let (mut port, shared) = FakeUpdatePort::with_release("v0.2.0", asset);
        port.apply_result = Err(UpdateError::new(UpdateErrorCode::PermissionDenied));
        let mut service = UpdateService::new("0.1.0", "windows", "x86_64", port);

        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Available(_)
        ));
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Failed {
                code: UpdateErrorCode::PermissionDenied,
                release_url: Some(_),
            }
        ));
        let recorded = shared.lock().expect("fake state lock");
        assert_eq!(recorded.apply_calls, 1);
        assert_eq!(recorded.cleanup_calls, 1);
    }

    #[test]
    fn disabled_port_reports_disabled_and_unsupported_in_place() {
        let mut service = UpdateService::disabled("0.1.0");
        assert!(!service.supports_in_place_update());
        assert_eq!(
            service.check_for_updates(),
            &UpdateState::Failed {
                code: UpdateErrorCode::Disabled,
                release_url: None,
            }
        );
    }
}
