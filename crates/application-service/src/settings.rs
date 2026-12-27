//! 版本化应用设置的本地持久化
//!
//! 设置文件位于应用数据目录，采用带版本号的键值文本格式；
//! 写入使用同目录临时文件原子替换并收紧权限，替换失败时保留既有设置；
//! 损坏、未知版本或读取失败时安全降级
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

use crate::PortError;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 设置文件格式版本
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// 应用数据目录中的设置文件名
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_FILE_NAME: &str = "settings";

/// 设置文件允许的最大字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_MAX_FILE_BYTES: usize = 64 * 1024;

/// 单个快捷键配置允许的最大字符数
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_MAX_HOTKEY_CHARS: usize = 128;

/// 设置文件损坏或不完整时的稳定诊断代码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_CORRUPT_ERROR_CODE: &str = "settings_corrupt";

/// 设置文件版本未知时的稳定诊断代码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_VERSION_UNSUPPORTED_ERROR_CODE: &str = "settings_version_unsupported";

/// 设置文件读取失败时的稳定诊断代码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_READ_FAILED_ERROR_CODE: &str = "settings_read_failed";

/// 设置文件写入失败时的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_WRITE_FAILED_ERROR_CODE: &str = "settings_write_failed";

/// 设置文件损坏或不完整时返回的脱敏说明
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_CORRUPT_MESSAGE: &str = "设置文件损坏或不完整，自动粘贴已关闭并采用安全默认值";

/// 设置文件版本未知时返回的脱敏说明
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_VERSION_UNSUPPORTED_MESSAGE: &str =
    "设置文件版本不受支持，自动粘贴已关闭并采用安全默认值";

/// 设置文件读取失败时返回的脱敏说明
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_READ_FAILED_MESSAGE: &str = "设置文件无法读取，自动粘贴已关闭并采用安全默认值";

/// 设置文件写入失败时返回的脱敏说明
///
/// @author LumaClip Contributors
/// @since 2026-12-24
pub const SETTINGS_WRITE_FAILED_MESSAGE: &str = "设置文件无法保存，本次运行继续使用内存中的设置";

/// 为同进程内并行写入提供唯一临时文件后缀
static SETTINGS_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 用户选择的主题模式
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    /// 跟随系统配色
    System,
    /// 固定使用浅色配色
    Light,
    /// 固定使用深色配色
    Dark,
}

impl ThemeMode {
    /// 返回设置文件中保存的稳定标记
    ///
    /// @return 主题模式标记
    fn as_token(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// 解析设置文件中的主题标记
    ///
    /// @param token 设置文件中的标记文本
    /// @return 已知主题标记对应模式，未知标记返回 `None`
    fn parse(token: &str) -> Option<Self> {
        match token {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// 用户选择的界面语言
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locale {
    /// 简体中文
    ZhCn,
    /// 英语
    EnUs,
}

impl Locale {
    /// 返回设置文件中保存的稳定标记
    ///
    /// @return 界面语言标记
    fn as_token(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    /// 解析设置文件中的语言标记
    ///
    /// @param token 设置文件中的标记文本
    /// @return 已知语言标记对应语言，未知标记返回 `None`
    fn parse(token: &str) -> Option<Self> {
        match token {
            "zh-CN" => Some(Self::ZhCn),
            "en-US" => Some(Self::EnUs),
            _ => None,
        }
    }
}

/// 需要跨重启保留的用户设置
///
/// 缺失设置文件时使用规格默认值；设置文件损坏或无法读取时使用关闭自动粘贴的安全默认值
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSettings {
    /// 写回剪切板后是否尝试自动粘贴
    pub auto_paste_enabled: bool,
    /// 界面主题模式
    pub theme: ThemeMode,
    /// 界面语言
    pub locale: Locale,
    /// 是否启用减少动效
    pub reduced_motion: bool,
    /// 用户配置的全局快捷键；尚未配置时为空
    pub hotkey: Option<String>,
    /// 启动时是否自动检查在线更新（默认关闭，遵循本地优先与零遥测原则）
    pub auto_check_updates: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_paste_enabled: true,
            theme: ThemeMode::System,
            locale: Locale::ZhCn,
            reduced_motion: false,
            hotkey: None,
            auto_check_updates: false,
        }
    }
}

impl AppSettings {
    /// 返回设置损坏、版本未知或读取失败时使用的安全默认值
    ///
    /// 无法确认用户偏好时关闭自动粘贴，其他字段回退到规格默认值
    ///
    /// @return 关闭自动粘贴的安全默认设置
    pub fn degraded_fallback() -> Self {
        Self {
            auto_paste_enabled: false,
            ..Self::default()
        }
    }

    /// 将设置编码为版本化文本
    ///
    /// @return 编码成功时返回完整设置文件文本
    /// @throws PortError 快捷键字段包含非法字符或超长时返回脱敏写入错误
    fn encode(&self) -> Result<String, PortError> {
        let hotkey = normalized_hotkey(self.hotkey.as_deref()).ok_or_else(settings_write_failed)?;
        Ok(format!(
            "version={}\nauto_paste_enabled={}\ntheme={}\nlocale={}\nreduced_motion={}\nhotkey={}\nauto_check_updates={}\n",
            SETTINGS_SCHEMA_VERSION,
            self.auto_paste_enabled,
            self.theme.as_token(),
            self.locale.as_token(),
            self.reduced_motion,
            hotkey.unwrap_or_default(),
            self.auto_check_updates,
        ))
    }

    /// 从版本化文本解析设置
    ///
    /// @param contents 已通过 UTF-8 检查的设置文件文本
    /// @return 完整且合法的设置
    /// @throws SettingsDecodeError 内容损坏、字段缺失或版本不受支持时返回
    fn decode(contents: &str) -> Result<Self, SettingsDecodeError> {
        let mut lines = contents.lines();
        let first_line = lines.next().ok_or(SettingsDecodeError::Corrupt)?;
        let version_token = first_line
            .strip_prefix("version=")
            .ok_or(SettingsDecodeError::Corrupt)?;
        let version = version_token
            .parse::<u32>()
            .map_err(|_| SettingsDecodeError::Corrupt)?;
        if version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsDecodeError::VersionUnsupported);
        }
        // 编码结果始终以换行结尾，缺少结尾换行说明文件可能被部分写入
        if !contents.ends_with('\n') {
            return Err(SettingsDecodeError::Corrupt);
        }
        let required_keys = [
            "auto_paste_enabled",
            "theme",
            "locale",
            "reduced_motion",
            "hotkey",
        ];
        let mut seen = [false; 5];
        let mut seen_auto_check_updates = false;
        let mut settings = Self::default();
        for line in lines {
            let (key, value) = line.split_once('=').ok_or(SettingsDecodeError::Corrupt)?;
            if key == "auto_check_updates" {
                if seen_auto_check_updates {
                    return Err(SettingsDecodeError::Corrupt);
                }
                seen_auto_check_updates = true;
                settings.auto_check_updates = parse_bool(value)?;
                continue;
            }
            let index = required_keys
                .iter()
                .position(|candidate| *candidate == key)
                .ok_or(SettingsDecodeError::Corrupt)?;
            if seen[index] {
                return Err(SettingsDecodeError::Corrupt);
            }
            seen[index] = true;
            match key {
                "auto_paste_enabled" => settings.auto_paste_enabled = parse_bool(value)?,
                "theme" => {
                    settings.theme = ThemeMode::parse(value).ok_or(SettingsDecodeError::Corrupt)?;
                }
                "locale" => {
                    settings.locale = Locale::parse(value).ok_or(SettingsDecodeError::Corrupt)?;
                }
                "reduced_motion" => settings.reduced_motion = parse_bool(value)?,
                "hotkey" => settings.hotkey = parse_hotkey_value(value)?,
                _ => return Err(SettingsDecodeError::Corrupt),
            }
        }
        if seen.iter().any(|present| !present) {
            return Err(SettingsDecodeError::Corrupt);
        }
        Ok(settings)
    }
}

/// 设置文本解析失败的内部原因
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsDecodeError {
    /// 文本损坏、字段缺失、重复或非法
    Corrupt,
    /// 文件版本高于或不同于当前支持版本
    VersionUnsupported,
}

/// 启动加载设置时的脱敏降级诊断
///
/// 只包含稳定代码和固定说明，不包含文件路径或设置文件原始内容
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsDegradation {
    /// 稳定的诊断代码
    pub code: String,
    /// 不包含路径与文件内容的说明
    pub message: String,
}

impl SettingsDegradation {
    /// 创建设置内容损坏诊断
    ///
    /// @return 损坏降级诊断
    fn corrupt() -> Self {
        Self {
            code: SETTINGS_CORRUPT_ERROR_CODE.into(),
            message: SETTINGS_CORRUPT_MESSAGE.into(),
        }
    }

    /// 创建设置版本不受支持诊断
    ///
    /// @return 版本降级诊断
    fn version_unsupported() -> Self {
        Self {
            code: SETTINGS_VERSION_UNSUPPORTED_ERROR_CODE.into(),
            message: SETTINGS_VERSION_UNSUPPORTED_MESSAGE.into(),
        }
    }

    /// 创建设置读取失败诊断
    ///
    /// @return 读取降级诊断
    fn read_failed() -> Self {
        Self {
            code: SETTINGS_READ_FAILED_ERROR_CODE.into(),
            message: SETTINGS_READ_FAILED_MESSAGE.into(),
        }
    }
}

/// 加载设置文件的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsLoad {
    /// 加载得到的设置；发生降级时已替换为安全默认值
    pub settings: AppSettings,
    /// 读取或解析降级诊断；正常加载时为 `None`
    pub degradation: Option<SettingsDegradation>,
}

impl SettingsLoad {
    /// 创建带降级诊断的加载结果
    ///
    /// @param degradation 降级诊断
    /// @return 使用安全默认值的加载结果
    fn degraded(degradation: SettingsDegradation) -> Self {
        Self {
            settings: AppSettings::degraded_fallback(),
            degradation: Some(degradation),
        }
    }

    /// 判断本次加载是否发生安全降级
    ///
    /// @return 存在降级诊断时返回 `true`
    pub fn is_degraded(&self) -> bool {
        self.degradation.is_some()
    }
}

/// 应用设置文件的本地读写端口
///
/// 显式路径或数据目录构造不会触碰默认用户数据目录，便于测试隔离
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, PartialEq, Eq)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// 使用指定设置文件路径创建设置存储
    ///
    /// @param path 设置文件完整路径
    /// @return 设置存储
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 在显式应用数据目录中创建设置存储
    ///
    /// @param data_dir 应用数据目录
    /// @return 指向数据目录下设置文件的存储
    pub fn open_in_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join(SETTINGS_FILE_NAME),
        }
    }

    /// 在与历史文件相同的目录中创建设置存储
    ///
    /// @param history_path 历史文件路径
    /// @return 指向历史文件同目录设置文件的存储
    pub fn alongside_history(history_path: impl AsRef<Path>) -> Self {
        Self {
            path: history_path.as_ref().with_file_name(SETTINGS_FILE_NAME),
        }
    }

    /// 返回设置文件路径
    ///
    /// @return 设置文件路径
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 加载设置文件
    ///
    /// 文件缺失时返回默认设置且不产生降级；文件损坏、版本未知或读取失败时
    /// 返回关闭自动粘贴的安全默认设置和脱敏降级诊断
    ///
    /// @return 加载结果与可选降级诊断
    pub fn load(&self) -> SettingsLoad {
        let bytes = match read_settings_bytes(&self.path) {
            SettingsRead::Missing => return SettingsLoad::default(),
            SettingsRead::Contents(bytes) => bytes,
            SettingsRead::Corrupt => {
                return SettingsLoad::degraded(SettingsDegradation::corrupt());
            }
            SettingsRead::Failed => {
                return SettingsLoad::degraded(SettingsDegradation::read_failed());
            }
        };
        let Ok(contents) = String::from_utf8(bytes) else {
            return SettingsLoad::degraded(SettingsDegradation::corrupt());
        };
        match AppSettings::decode(&contents) {
            Ok(settings) => SettingsLoad {
                settings,
                degradation: None,
            },
            Err(SettingsDecodeError::Corrupt) => {
                SettingsLoad::degraded(SettingsDegradation::corrupt())
            }
            Err(SettingsDecodeError::VersionUnsupported) => {
                SettingsLoad::degraded(SettingsDegradation::version_unsupported())
            }
        }
    }

    /// 原子保存设置文件
    ///
    /// 先写入同目录独占临时文件并同步到磁盘，再原子替换目标文件；
    /// 失败时保留既有有效设置、清理临时文件并返回不含路径的稳定错误
    ///
    /// @param settings 待保存的设置
    /// @return 保存成功时返回 `Ok(())`
    /// @throws PortError 编码或文件系统写入失败时返回脱敏错误
    pub fn save(&self, settings: &AppSettings) -> Result<(), PortError> {
        let encoded = settings.encode()?;
        ensure_settings_parent(&self.path)?;
        let temporary = temporary_settings_path(&self.path);
        write_settings_atomically(&temporary, &self.path, encoded.as_bytes())
    }
}

/// 设置文件读取的原始结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
enum SettingsRead {
    /// 文件不存在
    Missing,
    /// 成功读取且未超过大小上限的原始字节
    Contents(Vec<u8>),
    /// 文件超过大小上限
    Corrupt,
    /// 文件存在但无法读取
    Failed,
}

/// 读取设置文件原始字节并限制最大体积
///
/// @param path 设置文件路径
/// @return 文件读取结果
fn read_settings_bytes(path: &Path) -> SettingsRead {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return SettingsRead::Missing,
        Err(_) => return SettingsRead::Failed,
    };
    let mut limited = file.take((SETTINGS_MAX_FILE_BYTES as u64) + 1);
    let mut bytes = Vec::new();
    if limited.read_to_end(&mut bytes).is_err() {
        return SettingsRead::Failed;
    }
    if bytes.len() > SETTINGS_MAX_FILE_BYTES {
        return SettingsRead::Corrupt;
    }
    SettingsRead::Contents(bytes)
}

/// 解析设置文件中的布尔值
///
/// @param value 设置文件中的原始值
/// @return 合法布尔值
/// @throws SettingsDecodeError 值不是 `true` 或 `false` 时返回损坏
fn parse_bool(value: &str) -> Result<bool, SettingsDecodeError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(SettingsDecodeError::Corrupt),
    }
}

/// 解析设置文件中的快捷键字段
///
/// @param value 设置文件中的原始值
/// @return 空值返回 `None`，合法快捷键返回规范化文本
/// @throws SettingsDecodeError 包含控制字符或超过长度上限时返回损坏
fn parse_hotkey_value(value: &str) -> Result<Option<String>, SettingsDecodeError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > SETTINGS_MAX_HOTKEY_CHARS || trimmed.chars().any(char::is_control)
    {
        return Err(SettingsDecodeError::Corrupt);
    }
    Ok(Some(trimmed.to_owned()))
}

/// 规范化用于编码的快捷键字段
///
/// @param value 设置对象中的快捷键
/// @return 空字符串表示未配置；非法快捷键返回 `None`
fn normalized_hotkey(value: Option<&str>) -> Option<Option<String>> {
    let trimmed = value.unwrap_or_default().trim();
    if trimmed.is_empty() {
        return Some(None);
    }
    if trimmed.chars().count() > SETTINGS_MAX_HOTKEY_CHARS || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(Some(trimmed.to_owned()))
}

/// 创建脱敏的设置写入错误
///
/// @return 只包含稳定代码和固定说明的端口错误
fn settings_write_failed() -> PortError {
    PortError::new(
        SETTINGS_WRITE_FAILED_ERROR_CODE,
        SETTINGS_WRITE_FAILED_MESSAGE,
    )
}

/// 创建设置文件的父目录
///
/// @param path 设置文件路径
/// @return 父目录存在或创建成功时返回 `Ok(())`
/// @throws PortError 父目录无法创建时返回脱敏写入错误
fn ensure_settings_parent(path: &Path) -> Result<(), PortError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|_| settings_write_failed())?;
    }
    Ok(())
}

/// 生成同目录唯一临时文件路径
///
/// @param path 目标设置文件路径
/// @return 临时文件路径
fn temporary_settings_path(path: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = SETTINGS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("tmp.{}.{}.{}", std::process::id(), stamp, sequence))
}

/// 通过独占临时文件与原子替换写入设置
///
/// @param temporary 临时文件路径
/// @param target 目标设置文件路径
/// @param contents 待写入的编码内容
/// @return 写入并替换成功时返回 `Ok(())`
/// @throws PortError 创建、写入、同步或替换失败时返回脱敏错误
fn write_settings_atomically(
    temporary: &Path,
    target: &Path,
    contents: &[u8],
) -> Result<(), PortError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(temporary)
        .map_err(|_| settings_write_failed())?;
    let write_result = file.write_all(contents).and_then(|_| file.sync_all());
    if let Err(error) = write_result {
        drop(file);
        return Err(settings_write_failed_from(
            cleanup_failed_settings_temporary(temporary, error, |path| fs::remove_file(path)),
        ));
    }
    drop(file);
    apply_settings_file_replacement(temporary, target, replace_settings_file, |path| {
        fs::remove_file(path)
    })
    .map_err(|_| settings_write_failed())?;
    #[cfg(unix)]
    if let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

/// 执行设置文件替换并在失败时清理临时文件
///
/// 替换操作成功时目标路径已切换到完整的新文件；替换操作失败时不得改动目标，
/// 随后清理临时文件并返回失败
///
/// @param temporary 已写入并同步完成的临时文件
/// @param target 既有设置文件
/// @param replace 原子替换操作
/// @param cleanup 替换失败后的临时文件清理操作
/// @return 替换成功时返回 `Ok(())`
/// @throws std::io::Error 原子替换失败时返回
fn apply_settings_file_replacement(
    temporary: &Path,
    target: &Path,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    cleanup: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match replace(temporary, target) {
        Ok(()) => Ok(()),
        Err(error) => Err(cleanup_failed_settings_temporary(temporary, error, cleanup)),
    }
}

/// 在设置写入失败后清理临时文件
///
/// 清理成功时保留原始失败；清理也失败时返回清理错误，避免静默忽略清理失败
///
/// @param temporary 待清理的临时文件
/// @param failure 原始写入或替换失败
/// @param cleanup 临时文件清理操作
/// @return 清理成功时返回原始失败，否则返回清理失败
fn cleanup_failed_settings_temporary(
    temporary: &Path,
    failure: std::io::Error,
    cleanup: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Error {
    match cleanup(temporary) {
        Ok(()) => failure,
        Err(cleanup_error) => cleanup_error,
    }
}

/// 将文件系统失败转换为脱敏的设置写入错误
///
/// @param _failure 仅用于消费内部文件系统错误，不暴露路径或原始内容
/// @return 只包含稳定代码和固定说明的端口错误
fn settings_write_failed_from(_failure: std::io::Error) -> PortError {
    settings_write_failed()
}

/// 用临时文件原子替换目标设置文件
///
/// Unix 使用原子重命名覆盖目标；固定工具链的 Rust 标准库在 Windows 上
/// 使用带替换标志的 `MoveFileExW` 覆盖既有目标，不会先删除旧设置
///
/// @param temporary 已写入并同步完成的临时文件
/// @param target 目标设置文件
/// @return 替换成功时返回 `Ok(())`
/// @throws std::io::Error 原子替换失败时返回，既有目标保持不变
fn replace_settings_file(temporary: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(temporary, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 创建测试独占的临时目录
    ///
    /// @param label 测试场景标签
    /// @return 临时目录路径
    fn temporary_test_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let sequence = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "lumaclip-settings-unit-{label}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("创建设置单元测试目录失败");
        directory
    }

    /// 替换失败时必须保留既有目标并清理已写入的临时文件
    #[test]
    fn failed_replacement_preserves_target_and_cleans_temporary_file() {
        let directory = temporary_test_dir("replacement-failure");
        let target = directory.join(SETTINGS_FILE_NAME);
        let temporary = directory.join("settings.tmp.failure");
        fs::write(&target, b"existing settings").unwrap();
        fs::write(&temporary, b"replacement settings").unwrap();

        let error = apply_settings_file_replacement(
            &temporary,
            &target,
            |_, _| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "注入的替换失败",
                ))
            },
            |path| fs::remove_file(path),
        )
        .expect_err("注入的替换失败必须返回错误");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&target).unwrap(), b"existing settings");
        assert!(!temporary.exists(), "失败后临时文件必须被清理");
        fs::remove_dir_all(directory).expect("清理设置单元测试目录失败");
    }

    /// 替换失败后的临时文件清理失败不得被吞掉
    #[test]
    fn cleanup_failure_after_replacement_failure_is_reported() {
        let directory = temporary_test_dir("cleanup-failure");
        let target = directory.join(SETTINGS_FILE_NAME);
        let temporary = directory.join("settings.tmp.cleanup-failure");
        fs::write(&target, b"existing settings").unwrap();
        fs::write(&temporary, b"replacement settings").unwrap();

        let error = apply_settings_file_replacement(
            &temporary,
            &target,
            |_, _| Err(io::Error::new(io::ErrorKind::InvalidData, "注入的替换失败")),
            |_| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "注入的清理失败",
                ))
            },
        )
        .expect_err("替换和清理都失败时必须返回错误");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&target).unwrap(), b"existing settings");
        assert!(temporary.exists(), "清理失败时临时文件状态应保持可见");
        fs::remove_dir_all(directory).expect("清理设置单元测试目录失败");
    }

    /// Windows 原子替换失败时不得先删除既有设置
    #[cfg(windows)]
    #[test]
    fn windows_replacement_failure_preserves_existing_settings() {
        let directory = temporary_test_dir("windows-replacement-failure");
        let target = directory.join(SETTINGS_FILE_NAME);
        let missing_temporary = directory.join("settings.tmp.missing");
        fs::write(&target, b"existing settings").unwrap();

        assert!(replace_settings_file(&missing_temporary, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"existing settings");

        let temporary = directory.join("settings.tmp.replacement");
        fs::write(&temporary, b"replacement settings").unwrap();
        replace_settings_file(&temporary, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replacement settings");
        assert!(!temporary.exists());
        fs::remove_dir_all(directory).expect("清理设置单元测试目录失败");
    }
}
