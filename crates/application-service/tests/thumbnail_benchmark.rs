//! 真实图片缩略图生成链路基准
//!
//! 该文件通过真实的 `AsyncThumbnailStore` 与图片解码、缩放和 PNG 编码链路，在 release
//! 构建下生成确定性大图并测量调度、后台生成、调用线程心跳及缓存命中耗时
//!
//! @author LumaClip Contributors
//! @since 2026-12-29

use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use lumaclip_application::{
    AsyncThumbnailStore, ClipboardObservation, ClipboardRepresentation, ClipboardRepresentations,
    ThumbnailArtifact, ThumbnailCache, ThumbnailPort, MAX_CLIPBOARD_OBJECT_BYTES,
};
use std::io::Cursor;
use std::process::Command;
use std::time::{Duration, Instant};

/// 基准源图片宽度
const IMAGE_WIDTH: u32 = 4096;

/// 基准源图片高度
const IMAGE_HEIGHT: u32 = 4096;

/// 默认基准样本数
const DEFAULT_SAMPLE_COUNT: usize = 5;

/// 允许的最大基准样本数
const MAX_SAMPLE_COUNT: usize = 100;

/// 调用线程模拟 UI 心跳的等待间隔
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(16);

/// 单样本等待缩略图进入缓存的最长时间
const GENERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// 每样本缓存命中测量次数
const CACHE_HIT_ITERATIONS: usize = 100;

/// 单样本生成耗时的宽松上限，单位为毫秒
const MAX_GENERATION_MS: f64 = 30_000.0;

/// 调用线程心跳间隔的宽松上限，单位为毫秒
const MAX_HEARTBEAT_MS: f64 = 5_000.0;

/// 基准观察结果的固定时间戳
const FIXED_OBSERVED_AT_MS: i64 = 1_000_000;

/// 单样本缩略图基准结果
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct SampleMetrics {
    /// 调用线程上 `schedule` 调用耗时，单位为毫秒
    schedule_call_ms: f64,
    /// 从调度开始到缓存中出现缩略图的耗时，单位为毫秒
    generation_ms: f64,
    /// 调用线程心跳循环中的最大间隔，单位为毫秒
    ui_heartbeat_max_ms: f64,
    /// 缓存缩略图宽度
    artifact_width: u32,
    /// 缓存缩略图高度
    artifact_height: u32,
    /// 缓存缩略图 PNG 字节数
    artifact_bytes: usize,
}

/// 读取并校验本次基准样本数
///
/// @return 合法范围内的样本数
/// @throws 环境变量不是有效 UTF-8、不是正整数或超出上限时 panic
fn sample_count_from_env() -> usize {
    let Some(raw_value) = std::env::var_os("LUMACLIP_BENCHMARK_SAMPLES") else {
        return DEFAULT_SAMPLE_COUNT;
    };
    let value = raw_value
        .to_str()
        .expect("LUMACLIP_BENCHMARK_SAMPLES 必须是有效的 UTF-8 正整数");
    let parsed = value
        .parse::<usize>()
        .unwrap_or_else(|_| panic!("LUMACLIP_BENCHMARK_SAMPLES 必须是正整数，实际值为 {value:?}"));
    assert!(
        (1..=MAX_SAMPLE_COUNT).contains(&parsed),
        "LUMACLIP_BENCHMARK_SAMPLES 必须在 1 到 {MAX_SAMPLE_COUNT} 之间，实际值为 {parsed}"
    );
    parsed
}

/// 读取当前基准使用的 Rust 编译器版本
///
/// 优先使用环境变量传入的版本，未提供时调用 `rustc --version`
///
/// @return Rust 版本文本，无法获取时返回 `unknown`
fn current_rustc_version() -> String {
    if let Ok(version) = std::env::var("LUMACLIP_BENCHMARK_RUSTC") {
        if !version.trim().is_empty() {
            return version;
        }
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// 构造仅包含确定性大图表示的观察结果
///
/// 源图片使用渐变和棋盘条纹避免全同色，PNG 编码属于夹具准备，不计入基准样本
///
/// @return 依次为图片观察结果、缩略图缓存键和源 PNG 字节数
/// @throws PNG 编码失败或图片表示超过单项大小上限时 panic
fn build_observation_fixture() -> (ClipboardObservation, String, usize) {
    // 使用渐变叠加棋盘条纹，在保持 PNG 可压缩性的同时避免全同色像素
    let image = RgbaImage::from_fn(IMAGE_WIDTH, IMAGE_HEIGHT, |x, y| {
        let red = ((x * 255) / (IMAGE_WIDTH - 1)) as u8;
        let green = ((y * 255) / (IMAGE_HEIGHT - 1)) as u8;
        let stripe = (x / 64) as u8;
        let band = (y / 64) as u8;
        let blue = stripe.wrapping_mul(17).wrapping_add(band.wrapping_mul(29));
        Rgba([red, green, blue, 255])
    });
    let mut png_bytes = Vec::new();
    DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .expect("编码基准源图片 PNG 失败");
    let png_byte_len = png_bytes.len();
    assert!(png_byte_len > 0, "基准源图片 PNG 字节不能为空");
    let observation = ClipboardObservation::with_representations(
        ClipboardRepresentations::new([ClipboardRepresentation::Image {
            mime_type: "image/png".to_owned(),
            data: png_bytes,
        }]),
        None,
        FIXED_OBSERVED_AT_MS,
    );
    assert!(
        observation.size_bytes() <= MAX_CLIPBOARD_OBJECT_BYTES,
        "基准源图片表示不能超过单项大小上限"
    );
    let key = ThumbnailCache::key(&observation).expect("图片观察必须生成缩略图缓存键");
    (observation, key, png_byte_len)
}

/// 将已流逝时间转换为毫秒
///
/// @param started 计时起点
/// @return 从计时起点到当前时刻的毫秒数
fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

/// 校验真实缩略图产物并返回尺寸
///
/// @param artifact 缓存中取出的缩略图产物
/// @return 依次为缩略图宽度和高度
/// @throws MIME、尺寸或 PNG 解码结果不符合要求时 panic
fn validate_thumbnail_artifact(artifact: &ThumbnailArtifact) -> (u32, u32) {
    assert_eq!(
        artifact.mime_type, "image/png",
        "缩略图 MIME 类型必须为 image/png"
    );
    assert!(
        artifact.width > 0 && artifact.width <= 256,
        "缩略图宽度必须在 1 到 256 之间，实际值为 {}",
        artifact.width
    );
    assert!(
        artifact.height > 0 && artifact.height <= 256,
        "缩略图高度必须在 1 到 256 之间，实际值为 {}",
        artifact.height
    );
    let decoded =
        image::load_from_memory(&artifact.data).expect("缩略图 PNG 数据必须能被 image 解码");
    let (decoded_width, decoded_height) = decoded.dimensions();
    assert_eq!(
        (decoded_width, decoded_height),
        (artifact.width, artifact.height),
        "缩略图解码尺寸必须与产物元数据一致"
    );
    (artifact.width, artifact.height)
}

/// 使用新的真实缩略图存储执行单个基准样本
///
/// @param observation 仅包含源图片表示的观察结果
/// @param key 源图片对应的缩略图缓存键
/// @param cache_hit_samples 用于收集缓存命中调用耗时的样本列表
/// @return 当前样本的调度、生成、心跳和产物指标
/// @throws 调度失败、等待超时、产物校验失败或性能超出宽松上限时 panic
fn run_thumbnail_sample(
    observation: &ClipboardObservation,
    key: &str,
    cache_hit_samples: &mut Vec<f64>,
) -> SampleMetrics {
    let mut store = AsyncThumbnailStore::new(1);
    let cache = store.cache();
    assert!(cache.is_empty(), "每个样本必须使用空缓存的新缩略图存储");

    let generation_started = Instant::now();
    store.schedule(observation).expect("真实缩略图调度不应失败");
    let schedule_call_ms = elapsed_ms(generation_started);

    let mut last_heartbeat = generation_started;
    let mut ui_heartbeat_max = Duration::ZERO;
    // 调用线程按约 16 ms 周期检查缓存，并记录相邻心跳间的最大间隔
    let artifact = loop {
        if let Some(artifact) = cache.get(key) {
            let heartbeat_now = Instant::now();
            ui_heartbeat_max =
                ui_heartbeat_max.max(heartbeat_now.saturating_duration_since(last_heartbeat));
            break artifact;
        }
        if generation_started.elapsed() >= GENERATION_TIMEOUT {
            panic!(
                "等待缩略图进入缓存超时，已等待 {} 秒",
                GENERATION_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(HEARTBEAT_INTERVAL);
        let heartbeat_now = Instant::now();
        ui_heartbeat_max =
            ui_heartbeat_max.max(heartbeat_now.saturating_duration_since(last_heartbeat));
        last_heartbeat = heartbeat_now;
    };
    let generation_ms = elapsed_ms(generation_started);
    let ui_heartbeat_max_ms = ui_heartbeat_max.as_secs_f64() * 1_000.0;

    assert!(
        generation_ms < MAX_GENERATION_MS,
        "单次缩略图生成耗时 {generation_ms:.6} ms 超过 {MAX_GENERATION_MS:.6} ms 上限"
    );
    assert!(
        ui_heartbeat_max_ms < MAX_HEARTBEAT_MS,
        "调用线程心跳最大间隔 {ui_heartbeat_max_ms:.6} ms 超过 {MAX_HEARTBEAT_MS:.6} ms 上限"
    );

    let (artifact_width, artifact_height) = validate_thumbnail_artifact(&artifact);
    let artifact_bytes = artifact.data.len();

    for iteration in 0..CACHE_HIT_ITERATIONS {
        let hit_started = Instant::now();
        let hit = cache.get(key);
        let hit_ms = elapsed_ms(hit_started);
        assert!(
            hit.is_some(),
            "缓存命中第 {} 次读取必须返回缩略图",
            iteration + 1
        );
        cache_hit_samples.push(hit_ms);
    }

    cache.clear();
    assert!(cache.is_empty(), "样本结束后缩略图缓存必须已清空");
    drop(store);

    SampleMetrics {
        schedule_call_ms,
        generation_ms,
        ui_heartbeat_max_ms,
        artifact_width,
        artifact_height,
        artifact_bytes,
    }
}

/// 计算最近秩分位数
///
/// @param sorted_samples 已按升序排列的样本
/// @param percentile 百分位，范围为 0 到 100
/// @return 对应分位数的样本值
/// @throws 样本为空或百分位超出范围时 panic
fn nearest_rank_ms(sorted_samples: &[f64], percentile: f64) -> f64 {
    assert!(!sorted_samples.is_empty(), "分位数样本不能为空");
    assert!(
        (0.0..=100.0).contains(&percentile),
        "百分位必须在 0 到 100 之间，实际值为 {percentile}"
    );
    let rank = ((percentile / 100.0) * sorted_samples.len() as f64).ceil() as usize;
    let index = rank
        .saturating_sub(1)
        .min(sorted_samples.len().saturating_sub(1));
    sorted_samples[index]
}

/// 运行真实图片缩略图生成基准并输出结构化指标
///
/// debug 构建只输出跳过状态，release 构建逐样本驱动真实图片解码、缩放、PNG 编码和缓存命中
///
/// @throws 环境变量非法、缩略图校验失败、性能超出宽松上限或清理失败时 panic
#[test]
fn thumbnail_generation_benchmark() {
    if cfg!(debug_assertions) {
        eprintln!("benchmark.thumbnail.build_profile=debug");
        eprintln!("benchmark.thumbnail.status=skipped");
        eprintln!("benchmark.thumbnail.skipped_reason=release_build_required");
        return;
    }

    let sample_count = sample_count_from_env();
    let rustc_version = current_rustc_version();
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let (observation, key, png_bytes) = build_observation_fixture();

    eprintln!("benchmark.thumbnail.build_profile=release");
    eprintln!("benchmark.thumbnail.rustc={rustc_version}");
    eprintln!("benchmark.thumbnail.platform={platform}");
    eprintln!("benchmark.thumbnail.samples={sample_count}");
    eprintln!("benchmark.thumbnail.image_width={IMAGE_WIDTH}");
    eprintln!("benchmark.thumbnail.image_height={IMAGE_HEIGHT}");
    eprintln!("benchmark.thumbnail.png_bytes={png_bytes}");

    let mut schedule_samples = Vec::with_capacity(sample_count);
    let mut generation_samples = Vec::with_capacity(sample_count);
    let mut heartbeat_samples = Vec::with_capacity(sample_count);
    let mut cache_hit_samples = Vec::with_capacity(sample_count * CACHE_HIT_ITERATIONS);
    let mut first_artifact = None;

    for sample_index in 1..=sample_count {
        let metrics = run_thumbnail_sample(&observation, &key, &mut cache_hit_samples);
        let artifact_shape = (
            metrics.artifact_width,
            metrics.artifact_height,
            metrics.artifact_bytes,
        );
        match first_artifact {
            Some(expected_shape) => assert_eq!(
                artifact_shape, expected_shape,
                "第 {sample_index} 个样本的缩略图产物元数据必须与其他样本一致"
            ),
            None => first_artifact = Some(artifact_shape),
        }
        schedule_samples.push(metrics.schedule_call_ms);
        generation_samples.push(metrics.generation_ms);
        heartbeat_samples.push(metrics.ui_heartbeat_max_ms);
    }

    schedule_samples.sort_by(f64::total_cmp);
    generation_samples.sort_by(f64::total_cmp);
    cache_hit_samples.sort_by(f64::total_cmp);

    let schedule_call_p50_ms = nearest_rank_ms(&schedule_samples, 50.0);
    let schedule_call_max_ms = *schedule_samples.last().expect("调度样本不能为空");
    let generation_p50_ms = nearest_rank_ms(&generation_samples, 50.0);
    let generation_p95_ms = nearest_rank_ms(&generation_samples, 95.0);
    let generation_max_ms = *generation_samples.last().expect("生成耗时样本不能为空");
    let generation_min_ms = generation_samples[0];
    let ui_heartbeat_max_ms = heartbeat_samples.iter().copied().fold(0.0_f64, f64::max);
    let cache_hit_p50_ms = nearest_rank_ms(&cache_hit_samples, 50.0);
    let cache_hit_max_ms = *cache_hit_samples.last().expect("缓存命中样本不能为空");
    let (artifact_width, artifact_height, artifact_bytes) =
        first_artifact.expect("至少应产生一个缩略图产物");

    eprintln!("benchmark.thumbnail.schedule_call_p50_ms={schedule_call_p50_ms:.6}");
    eprintln!("benchmark.thumbnail.schedule_call_max_ms={schedule_call_max_ms:.6}");
    eprintln!("benchmark.thumbnail.generation_p50_ms={generation_p50_ms:.6}");
    eprintln!("benchmark.thumbnail.generation_p95_ms={generation_p95_ms:.6}");
    eprintln!("benchmark.thumbnail.generation_max_ms={generation_max_ms:.6}");
    eprintln!("benchmark.thumbnail.generation_min_ms={generation_min_ms:.6}");
    eprintln!("benchmark.thumbnail.ui_heartbeat_max_ms={ui_heartbeat_max_ms:.6}");
    eprintln!("benchmark.thumbnail.cache_hit_p50_ms={cache_hit_p50_ms:.6}");
    eprintln!("benchmark.thumbnail.cache_hit_max_ms={cache_hit_max_ms:.6}");
    eprintln!("benchmark.thumbnail.artifact_width={artifact_width}");
    eprintln!("benchmark.thumbnail.artifact_height={artifact_height}");
    eprintln!("benchmark.thumbnail.artifact_bytes={artifact_bytes}");
    eprintln!("benchmark.thumbnail.cleanup=ok");
    eprintln!("benchmark.thumbnail.status=completed");
}
