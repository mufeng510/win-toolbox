//! 图片批量压缩的核心逻辑。
//!
//! 设计目标：把图片压到指定大小以内的同时尽量保住颜色与观感。
//!
//! - 只走「解码 → 编码」一条像素路径：不做灰度化、调色板量化或色彩空间转换；
//! - 保留源文件的 ICC 色彩配置与 EXIF（含方向），避免颜色被重新解释、图片被旋转；
//! - 缩放只在必要时进行，使用 Lanczos3 高质量重采样；
//! - PNG 保持原位深（8/16 位）与 alpha，不降成 8 位；
//! - 输出先写临时文件，验证尺寸与体积后再重命名，绝不覆盖已有文件。

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat};

/// 默认目标大小：3 MB（按 1 MB = 1024 × 1024 字节，与资源管理器一致）。
pub const DEFAULT_TARGET_MB: f64 = 3.0;
/// 默认 JPEG 质量下限：再低就宁可缩小分辨率。
pub const DEFAULT_MIN_QUALITY: u8 = 40;
/// 默认 JPEG 质量上限：源图足够小时直接使用高质量。
pub const DEFAULT_MAX_QUALITY: u8 = 95;
/// 最多尝试多少次「降低质量 / 缩小尺寸」，防止极端目标下死循环。
pub const MAX_SCALE_ATTEMPTS: usize = 24;
/// 1 MB = 1024 × 1024 字节。
pub const MIB: u64 = 1024 * 1024;
/// 解码像素数上限（约 2.68 亿像素）：防止异常大图直接耗尽内存。
pub const MAX_PIXELS: u64 = 268_435_456;

/// 可处理的源文件扩展名（小写，比较时忽略大小写）。
pub const SUPPORTED_EXTENSIONS: [&str; 15] = [
    "jpg", "jpeg", "png", "bmp", "webp", "gif", "tif", "tiff", "ico", "qoi", "tga", "pnm", "hdr",
    "dds", "ff",
];

/// 一次批量压缩的参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressOptions {
    pub max_size_bytes: u64,
    pub recursive: bool,
    pub delete_source: bool,
    pub min_quality: u8,
    pub max_quality: u8,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            max_size_bytes: (DEFAULT_TARGET_MB * MIB as f64) as u64,
            recursive: false,
            delete_source: false,
            min_quality: DEFAULT_MIN_QUALITY,
            max_quality: DEFAULT_MAX_QUALITY,
        }
    }
}

impl CompressOptions {
    /// 目标大小（MB，保留两位小数，仅用于报告）。
    pub fn target_mb(&self) -> f64 {
        self.max_size_bytes as f64 / MIB as f64
    }
}

/// 从 JSON 配置解析参数，缺失或类型错误时回落到默认值。
///
/// 兼容的键名：`max_size_mb` / `target_size_mb` / `max_size_bytes`。
pub fn build_options(options: &serde_json::Value) -> CompressOptions {
    let default = CompressOptions::default();

    let max_size_mb = options
        .get("max_size_mb")
        .or_else(|| options.get("target_size_mb"))
        .and_then(serde_json::Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);
    let max_size_bytes = options
        .get("max_size_bytes")
        .and_then(serde_json::Value::as_u64)
        .filter(|value| *value > 0)
        .or_else(|| max_size_mb.map(|mb| (mb * MIB as f64).round() as u64))
        .unwrap_or(default.max_size_bytes);

    let recursive = options
        .get("recursive")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default.recursive);
    let delete_source = options
        .get("delete_source")
        .or_else(|| options.get("delete_original"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default.delete_source);

    let max_quality = options
        .get("max_quality")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value.clamp(1, 100) as u8)
        .unwrap_or(default.max_quality);
    let min_quality = options
        .get("min_quality")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value.clamp(1, 100) as u8)
        .unwrap_or(default.min_quality)
        .min(max_quality);

    CompressOptions {
        max_size_bytes,
        recursive,
        delete_source,
        min_quality,
        max_quality,
    }
}

/// 扩展名是否在支持列表内。
pub fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

/// 目录 / 文件收集结果。
#[derive(Debug, Default)]
pub struct CollectedInputs {
    /// 去重、排序后的图片文件。
    pub files: Vec<PathBuf>,
    /// 跳过原因等说明，最终写进报告 details。
    pub notes: Vec<String>,
}

fn dedupe_key(path: &Path) -> String {
    let text = fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    // Windows 文件系统不区分大小写；其它平台保留原样，避免把 a.png / A.png 误合并。
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn push_unique(
    files: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    path: PathBuf,
) {
    if seen.insert(dedupe_key(&path)) {
        files.push(path);
    }
}

fn collect_dir(
    dir: &Path,
    recursive: bool,
    files: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    notes: &mut Vec<String>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        // 不跟随符号链接：避免目录环，也避免处理到用户没有预期的文件。
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            if recursive {
                if let Err(error) = collect_dir(&path, recursive, files, seen, notes) {
                    notes.push(format!("跳过子目录 {}：{error}", path.display()));
                }
            }
        } else if kind.is_file() && is_supported_image(&path) {
            push_unique(files, seen, path);
        }
    }
    Ok(())
}

/// 把文件 / 目录混合输入展开成图片文件列表（去重、排序）。
pub fn collect_inputs(paths: &[PathBuf], recursive: bool) -> CollectedInputs {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    let mut seen = HashSet::new();

    for path in paths {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                notes.push(format!("跳过 {}：无法访问（{error}）", path.display()));
                continue;
            }
        };
        if metadata.is_dir() {
            if let Err(error) = collect_dir(path, recursive, &mut files, &mut seen, &mut notes) {
                notes.push(format!("跳过目录 {}：{error}", path.display()));
            }
        } else if metadata.is_file() {
            if is_supported_image(path) {
                push_unique(&mut files, &mut seen, path.clone());
            } else {
                notes.push(format!(
                    "跳过 {}：不是支持的图片扩展名",
                    path.display()
                ));
            }
        } else {
            notes.push(format!("跳过 {}：既不是文件也不是目录", path.display()));
        }
    }

    // 确定性顺序，便于报告与复现。
    files.sort_by(|a, b| {
        a.to_string_lossy()
            .to_lowercase()
            .cmp(&b.to_string_lossy().to_lowercase())
    });

    CollectedInputs { files, notes }
}

/// 解码后的源图与需要保留的元数据。
#[derive(Debug)]
pub struct DecodedSource {
    pub image: DynamicImage,
    pub icc_profile: Vec<u8>,
    pub exif: Vec<u8>,
    pub format: ImageFormat,
}

/// 解码图片，同时取回 ICC 色彩配置与 EXIF。
///
/// 这两项是「避免颜色失真」的关键：ICC 决定像素应按什么色彩空间解释，
/// EXIF 里的 Orientation 决定显示方向；丢掉它们会让图片看起来变色或旋转。
pub fn decode_source(bytes: &[u8]) -> std::result::Result<DecodedSource, String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("探测图片格式失败：{error}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "无法识别图片格式".to_string())?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("创建解码器失败：{error}"))?;

    // 解码前先按头部尺寸做上限检查，避免异常大图直接把内存吃光。
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_PIXELS {
        return Err(format!(
            "图片过大（{width}×{height}，约 {} 万像素），超过上限 {} 万像素",
            pixels / 10_000,
            MAX_PIXELS / 10_000
        ));
    }

    let icc_profile = decoder.icc_profile().ok().flatten().unwrap_or_default();
    let exif = decoder.exif_metadata().ok().flatten().unwrap_or_default();
    let image = DynamicImage::from_decoder(decoder).map_err(|error| format!("解码失败：{error}"))?;
    if image.width() == 0 || image.height() == 0 {
        return Err("解码结果为空".to_string());
    }
    Ok(DecodedSource {
        image,
        icc_profile,
        exif,
        format,
    })
}

/// 输出容器格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Jpeg,
    Png,
}

impl OutputKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// 格式策略：JPEG 源输出 JPEG，PNG 源输出 PNG；
/// 其它格式按有无 alpha 选择 PNG（无损）或 JPEG（照片更省体积）。
pub fn output_kind(source_format: ImageFormat, image: &DynamicImage) -> OutputKind {
    match source_format {
        ImageFormat::Jpeg => OutputKind::Jpeg,
        ImageFormat::Png => OutputKind::Png,
        _ => {
            if image.color().has_alpha() {
                OutputKind::Png
            } else {
                OutputKind::Jpeg
            }
        }
    }
}

fn is_known_icc_space(space: &[u8]) -> bool {
    let known: [&[u8]; 9] = [
        b"RGB ", b"GRAY", b"CMYK", b"Lab ", b"XYZ ", b"YCbr", b"Luv ", b"HSV ", b"HLS ",
    ];
    known.contains(&space)
}

/// 只保留与输出像素色彩空间一致的 ICC 配置。
///
/// ICC 头部的 16..20 字节是「数据色彩空间」签名。若源图是 CMYK 配置而输出是 RGB
/// 像素，原样复制会让查看器按 CMYK 解释 RGB 数据，反而造成偏色；此时丢弃并说明。
pub fn filter_icc(icc: &[u8], image: &DynamicImage) -> (Vec<u8>, Option<String>) {
    if icc.is_empty() {
        return (Vec::new(), None);
    }
    let Some(space) = icc.get(16..20) else {
        return (icc.to_vec(), None);
    };
    let expected: &[u8] = match image.color() {
        image::ColorType::L8
        | image::ColorType::La8
        | image::ColorType::L16
        | image::ColorType::La16 => b"GRAY",
        _ => b"RGB ",
    };
    if space == expected {
        return (icc.to_vec(), None);
    }
    if is_known_icc_space(space) {
        return (
            Vec::new(),
            Some(format!(
                "ICC 色彩空间为 {}，与输出像素（{:?}）不一致，已丢弃该配置以避免偏色",
                String::from_utf8_lossy(space),
                image.color()
            )),
        );
    }
    // 未知签名（如设备链接配置）：无法判断，保守保留。
    (icc.to_vec(), None)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && needle.len() <= haystack.len()
        && haystack.windows(needle.len()).any(|window| window == needle)
}

fn png_has_actl(bytes: &[u8]) -> bool {
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let length =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let Some(end) = pos.checked_add(12).and_then(|value| value.checked_add(length)) else {
            return false;
        };
        if end > bytes.len() {
            return false;
        }
        let chunk_type = &bytes[pos + 4..pos + 8];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" {
            return false;
        }
        pos = end;
    }
    false
}

/// 源文件是否可能是动图 / 多帧 / 多图容器：我们只解码第一帧。
/// 命中的文件即使勾选「删除原图」也会保留原文件，避免丢失其它帧。
pub fn may_be_multiframe(format: ImageFormat, bytes: &[u8]) -> bool {
    match format {
        ImageFormat::Gif | ImageFormat::Tiff | ImageFormat::Ico | ImageFormat::Dds => true,
        ImageFormat::WebP => contains_subslice(bytes, b"ANIM"),
        ImageFormat::Png => png_has_actl(bytes),
        ImageFormat::Jpeg
        | ImageFormat::Bmp
        | ImageFormat::Qoi
        | ImageFormat::Tga
        | ImageFormat::Pnm
        | ImageFormat::Hdr
        | ImageFormat::Farbfeld => false,
        _ => true,
    }
}

fn encode_jpeg(
    image: &DynamicImage,
    quality: u8,
    icc_profile: &[u8],
    exif: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
        if !icc_profile.is_empty() {
            encoder
                .set_icc_profile(icc_profile.to_vec())
                .map_err(|error| format!("写入 ICC 色彩配置失败：{error}"))?;
        }
        if !exif.is_empty() {
            encoder
                .set_exif_metadata(exif.to_vec())
                .map_err(|error| format!("写入 EXIF 失败：{error}"))?;
        }
        encoder
            .write_image(rgb.as_raw(), rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
            .map_err(|error| format!("JPEG 编码失败：{error}"))?;
    }
    Ok(out)
}

/// PNG 编码前的颜色类型与像素数据：原位深，不把 16 位压成 8 位。
fn png_color_and_data(image: &DynamicImage) -> (ExtendedColorType, Cow<'_, [u8]>) {
    use image::ColorType::*;
    match image.color() {
        L8 => (ExtendedColorType::L8, Cow::Borrowed(image.as_bytes())),
        La8 => (ExtendedColorType::La8, Cow::Borrowed(image.as_bytes())),
        Rgb8 => (ExtendedColorType::Rgb8, Cow::Borrowed(image.as_bytes())),
        Rgba8 => (ExtendedColorType::Rgba8, Cow::Borrowed(image.as_bytes())),
        L16 => (ExtendedColorType::L16, Cow::Borrowed(image.as_bytes())),
        La16 => (ExtendedColorType::La16, Cow::Borrowed(image.as_bytes())),
        Rgb16 => (ExtendedColorType::Rgb16, Cow::Borrowed(image.as_bytes())),
        Rgba16 => (ExtendedColorType::Rgba16, Cow::Borrowed(image.as_bytes())),
        // PNG 不支持浮点像素；这是格式限制，转成 8 位 RGBA 而不是做色彩空间变换。
        Rgb32F | Rgba32F => (
            ExtendedColorType::Rgba8,
            Cow::Owned(image.to_rgba8().into_raw()),
        ),
        // ColorType 是 non_exhaustive：未来新增变体时退回无损的 8 位 RGBA。
        _ => (
            ExtendedColorType::Rgba8,
            Cow::Owned(image.to_rgba8().into_raw()),
        ),
    }
}

fn encode_png(
    image: &DynamicImage,
    icc_profile: &[u8],
    exif: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    let (color, data) = png_color_and_data(image);
    let mut out = Vec::new();
    {
        let mut encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive);
        if !icc_profile.is_empty() {
            encoder
                .set_icc_profile(icc_profile.to_vec())
                .map_err(|error| format!("写入 ICC 色彩配置失败：{error}"))?;
        }
        if !exif.is_empty() {
            encoder
                .set_exif_metadata(exif.to_vec())
                .map_err(|error| format!("写入 EXIF 失败：{error}"))?;
        }
        encoder
            .write_image(data.as_ref(), image.width(), image.height(), color)
            .map_err(|error| format!("PNG 编码失败：{error}"))?;
    }
    Ok(out)
}

/// 编码结果：完整字节（含元数据）、最终尺寸与使用参数。
#[derive(Debug)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// JPEG 使用的最优质量；PNG 为 None。
    pub quality: Option<u8>,
    /// 是否为了达到目标体积缩小过分辨率。
    pub resized: bool,
}

fn scaled_dims(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let new_width = ((width as f64) * scale).round().max(1.0) as u32;
    let new_height = ((height as f64) * scale).round().max(1.0) as u32;
    let mut new_width = new_width.min(width);
    let mut new_height = new_height.min(height);
    if new_width == width && new_height == height {
        // 保证一定变小，否则外层循环永远无法结束。
        new_width = width.saturating_sub(1).max(1);
        new_height = height.saturating_sub(1).max(1);
    }
    (new_width, new_height)
}

fn resize(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    image.resize_exact(width, height, ResizeFilter::Lanczos3)
}

fn encode_jpeg_to_target(
    image: &DynamicImage,
    target: u64,
    icc_profile: &[u8],
    exif: &[u8],
    min_quality: u8,
    max_quality: u8,
) -> std::result::Result<Encoded, String> {
    let mut current = image.clone();
    let mut resized = false;

    for _ in 0..MAX_SCALE_ATTEMPTS {
        let smallest = encode_jpeg(&current, min_quality, icc_profile, exif)?;
        if smallest.len() as u64 <= target {
            // 最低质量已达标：二分查找能达标的最高质量，尽量少损失画质。
            let mut best = smallest;
            let mut best_quality = min_quality;
            let mut low = min_quality;
            let mut high = max_quality;
            while low < high {
                let mid = low + (high - low + 1) / 2;
                let candidate = encode_jpeg(&current, mid, icc_profile, exif)?;
                if candidate.len() as u64 <= target {
                    best = candidate;
                    best_quality = mid;
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            return Ok(Encoded {
                bytes: best,
                width: current.width(),
                height: current.height(),
                quality: Some(best_quality),
                resized,
            });
        }

        let ratio = target as f64 / smallest.len() as f64;
        let scale = (ratio.sqrt() * 0.95).clamp(0.05, 0.9);
        let (width, height) = scaled_dims(current.width(), current.height(), scale);
        if width == current.width() && height == current.height() {
            return Err(format!(
                "目标体积 {} 过小，已无法继续缩小（最低质量仍为 {}）",
                human_size(target),
                human_size(smallest.len() as u64)
            ));
        }
        current = resize(&current, width, height);
        resized = true;
    }

    Err(format!(
        "尝试 {MAX_SCALE_ATTEMPTS} 次仍未达到目标体积 {}",
        human_size(target)
    ))
}

fn encode_png_to_target(
    image: &DynamicImage,
    target: u64,
    icc_profile: &[u8],
    exif: &[u8],
) -> std::result::Result<Encoded, String> {
    let mut current = image.clone();
    let mut resized = false;

    for _ in 0..MAX_SCALE_ATTEMPTS {
        let bytes = encode_png(&current, icc_profile, exif)?;
        if bytes.len() as u64 <= target {
            return Ok(Encoded {
                bytes,
                width: current.width(),
                height: current.height(),
                quality: None,
                resized,
            });
        }

        // PNG 是无损格式：最大压缩仍超标时只能等比缩小分辨率，
        // 不转成有损格式、不做调色板量化，避免颜色失真。
        let ratio = target as f64 / bytes.len() as f64;
        let scale = (ratio.sqrt() * 0.97).clamp(0.05, 0.95);
        let (width, height) = scaled_dims(current.width(), current.height(), scale);
        if width == current.width() && height == current.height() {
            return Err(format!(
                "目标体积 {} 过小，无法再缩小（当前 {}）",
                human_size(target),
                human_size(bytes.len() as u64)
            ));
        }
        current = resize(&current, width, height);
        resized = true;
    }

    Err(format!(
        "尝试 {MAX_SCALE_ATTEMPTS} 次仍未达到目标体积 {}",
        human_size(target)
    ))
}

/// 按目标体积编码：JPEG 先降质量再缩尺寸，PNG 无损压缩不够才缩尺寸。
pub fn encode_to_target(
    image: &DynamicImage,
    kind: OutputKind,
    target: u64,
    icc_profile: &[u8],
    exif: &[u8],
    min_quality: u8,
    max_quality: u8,
) -> std::result::Result<Encoded, String> {
    match kind {
        OutputKind::Jpeg => encode_jpeg_to_target(
            image,
            target,
            icc_profile,
            exif,
            min_quality,
            max_quality,
        ),
        OutputKind::Png => encode_png_to_target(image, target, icc_profile, exif),
    }
}

/// 落盘前校验：体积达标、能完整解码、尺寸与预期一致。
pub fn verify_encoded(
    bytes: &[u8],
    width: u32,
    height: u32,
    target: u64,
) -> std::result::Result<(), String> {
    if bytes.len() as u64 > target {
        return Err(format!(
            "输出 {} 超过目标 {}",
            human_size(bytes.len() as u64),
            human_size(target)
        ));
    }
    let decoded =
        image::load_from_memory(bytes).map_err(|error| format!("输出无法解码：{error}"))?;
    if decoded.width() != width || decoded.height() != height {
        return Err(format!(
            "输出尺寸校验失败：{}×{}，期望 {}×{}",
            decoded.width(),
            decoded.height(),
            width,
            height
        ));
    }
    Ok(())
}

/// 生成同目录下的唯一输出路径；已存在时依次追加 " (1)"、" (2)"……绝不覆盖。
pub fn unique_output_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    let mut index = 1usize;
    loop {
        let candidate = dir.join(format!("{stem} ({index}).{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        index += 1;
    }
}

/// 进程内递增序号，配合时间戳避免临时文件名冲突。
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成同目录下的隐藏临时文件名（扩展名固定为 .tmp，不参与格式推断）。
pub fn temp_output_path(dir: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".imgcompress-{}-{nanos}-{seq:x}.tmp",
        std::process::id()
    ))
}

/// 完整写入同目录临时文件（独占创建），返回临时文件路径。
fn write_temp(dir: &Path, bytes: &[u8]) -> std::result::Result<PathBuf, String> {
    for _ in 0..8 {
        let temp = temp_output_path(dir);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("创建临时文件 {} 失败：{error}", temp.display()))
            }
        };

        if let Err(error) = file.write_all(bytes) {
            let _ = fs::remove_file(&temp);
            return Err(format!("写入临时文件 {} 失败：{error}", temp.display()));
        }
        if let Err(error) = file.flush() {
            let _ = fs::remove_file(&temp);
            return Err(format!("刷新临时文件 {} 失败：{error}", temp.display()));
        }
        if let Err(error) = file.sync_all() {
            let _ = fs::remove_file(&temp);
            return Err(format!("同步临时文件 {} 失败：{error}", temp.display()));
        }
        return Ok(temp);
    }
    Err("无法生成唯一的临时文件名".to_string())
}

/// 把临时文件发布成最终文件，返回最终路径。
///
/// 优先使用硬链接：目标已存在时会原子失败，从而真正做到「绝不覆盖」；
/// 文件系统不支持硬链接时才退回 rename（存在极小的覆盖窗口）。
fn publish_temp(
    dir: &Path,
    temp: &Path,
    stem: &str,
    ext: &str,
) -> std::result::Result<PathBuf, String> {
    for _ in 0..32 {
        let candidate = unique_output_path(dir, stem, ext);
        match fs::hard_link(temp, &candidate) {
            Ok(()) => {
                let _ = fs::remove_file(temp);
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if let Err(error) = fs::rename(temp, &candidate) {
                    let _ = fs::remove_file(temp);
                    return Err(format!(
                        "重命名 {} → {} 失败：{error}",
                        temp.display(),
                        candidate.display()
                    ));
                }
                return Ok(candidate);
            }
        }
    }
    let _ = fs::remove_file(temp);
    Err("无法生成不冲突的输出文件名".to_string())
}

/// 单个文件的处理结果。
#[derive(Debug)]
pub struct CompressOutcome {
    pub source: PathBuf,
    pub output: Option<PathBuf>,
    pub original_bytes: u64,
    pub output_bytes: u64,
    pub width: u32,
    pub height: u32,
    /// JPEG 使用的质量；PNG 为 None。
    pub quality: Option<u8>,
    pub resized: bool,
    /// 已达标等跳过原因（不算失败）。
    pub skipped: Option<String>,
    /// 失败原因；有值时不会删除原图。
    pub error: Option<String>,
    /// 不影响成功、但用户应知道的提示（如 ICC 被丢弃、动图只压了第一帧）。
    pub warnings: Vec<String>,
    pub deleted_source: bool,
}

impl CompressOutcome {
    fn new(source: &Path) -> Self {
        Self {
            source: source.to_path_buf(),
            output: None,
            original_bytes: 0,
            output_bytes: 0,
            width: 0,
            height: 0,
            quality: None,
            resized: false,
            skipped: None,
            error: None,
            warnings: Vec::new(),
            deleted_source: false,
        }
    }
}

fn append_error(slot: &mut Option<String>, message: String) {
    match slot {
        Some(existing) => {
            existing.push('；');
            existing.push_str(&message);
        }
        None => *slot = Some(message),
    }
}

/// 处理单个图片文件：解码 → 压到目标体积 → 校验 → 临时文件 → 重命名 →（可选）删原图。
///
/// 单文件失败不会中断整批任务，失败原因写进返回值的 `error`。
pub fn compress_file(source: &Path, options: &CompressOptions) -> CompressOutcome {
    let mut outcome = CompressOutcome::new(source);

    let original_bytes = match fs::metadata(source) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            outcome.error = Some(format!("读取文件信息失败：{error}"));
            return outcome;
        }
    };
    outcome.original_bytes = original_bytes;

    if original_bytes <= options.max_size_bytes {
        outcome.skipped = Some(format!(
            "已达标（{} ≤ 目标 {}），未改动",
            human_size(original_bytes),
            human_size(options.max_size_bytes)
        ));
        return outcome;
    }

    let bytes = match fs::read(source) {
        Ok(bytes) => bytes,
        Err(error) => {
            outcome.error = Some(format!("读取文件失败：{error}"));
            return outcome;
        }
    };

    let decoded = match decode_source(&bytes) {
        Ok(decoded) => decoded,
        Err(error) => {
            outcome.error = Some(error);
            return outcome;
        }
    };
    outcome.width = decoded.image.width();
    outcome.height = decoded.image.height();

    // 多帧/动图只解码第一帧：提示用户，并且绝不删除原文件。
    let multiframe = may_be_multiframe(decoded.format, &bytes);
    if multiframe {
        outcome.warnings.push(
            "源文件可能是动图/多帧图片，只压缩了第一帧；为免丢失其它帧，原图不会被删除"
                .to_string(),
        );
    }

    // ICC 必须与输出像素的色彩空间一致，否则宁可丢弃也不能让查看器按错误的配置解释。
    let (icc_profile, icc_warning) = filter_icc(&decoded.icc_profile, &decoded.image);
    if let Some(warning) = icc_warning {
        outcome.warnings.push(warning);
    }

    let kind = output_kind(decoded.format, &decoded.image);
    let encoded = match encode_to_target(
        &decoded.image,
        kind,
        options.max_size_bytes,
        &icc_profile,
        &decoded.exif,
        options.min_quality,
        options.max_quality,
    ) {
        Ok(encoded) => encoded,
        Err(error) => {
            outcome.error = Some(error);
            return outcome;
        }
    };

    if let Err(error) = verify_encoded(
        &encoded.bytes,
        encoded.width,
        encoded.height,
        options.max_size_bytes,
    ) {
        outcome.error = Some(error);
        return outcome;
    }

    let dir = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = match source.file_stem() {
        Some(stem) => format!("{}_压缩", stem.to_string_lossy()),
        None => {
            outcome.error = Some(format!("{} 没有可用的文件名", source.display()));
            return outcome;
        }
    };
    let temp = match write_temp(dir, &encoded.bytes) {
        Ok(temp) => temp,
        Err(error) => {
            outcome.error = Some(error);
            return outcome;
        }
    };
    let final_path = match publish_temp(dir, &temp, &stem, kind.extension()) {
        Ok(path) => path,
        Err(error) => {
            outcome.error = Some(error);
            return outcome;
        }
    };

    outcome.output = Some(final_path);
    outcome.output_bytes = encoded.bytes.len() as u64;
    outcome.width = encoded.width;
    outcome.height = encoded.height;
    outcome.quality = encoded.quality;
    outcome.resized = encoded.resized;

    // 多帧/动图即使勾选了删除也保留原图（上面的 warning 已说明）。
    if options.delete_source && !multiframe {
        match fs::remove_file(source) {
            Ok(()) => outcome.deleted_source = true,
            Err(error) => append_error(
                &mut outcome.error,
                format!("压缩成功但删除原图失败：{error}"),
            ),
        }
    }

    outcome
}

/// 批量处理；顺序执行，单个失败不影响其它文件。
pub fn compress_all(files: Vec<PathBuf>, options: &CompressOptions) -> Vec<CompressOutcome> {
    files
        .into_iter()
        .map(|file| compress_file(&file, options))
        .collect()
}

/// 人类可读的体积文本。
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.2} MB", bytes as f64 / (KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{Rgb, RgbImage, RgbaImage};

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "imgcompress-test-{}-{nanos}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 确定性伪随机噪声图：最难压缩，便于强制触发降质量 / 缩尺寸。
    fn noisy_image(width: u32, height: u32, alpha: bool) -> DynamicImage {
        let mut seed: u32 = 0x1234_5678;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        };
        if alpha {
            DynamicImage::ImageRgba8(RgbaImage::from_fn(width, height, |_x, _y| {
                image::Rgba([next(), next(), next(), 255])
            }))
        } else {
            DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |_x, _y| {
                Rgb([next(), next(), next()])
            }))
        }
    }

    #[test]
    fn build_options_defaults_aliases_and_clamps() {
        let defaults = build_options(&serde_json::json!({}));
        assert_eq!(defaults.max_size_bytes, 3 * MIB);
        assert!(!defaults.recursive);
        assert!(!defaults.delete_source);
        assert_eq!(defaults.min_quality, DEFAULT_MIN_QUALITY);
        assert_eq!(defaults.max_quality, DEFAULT_MAX_QUALITY);

        let custom = build_options(&serde_json::json!({
            "max_size_mb": 5.5,
            "recursive": true,
            "delete_original": true,
            "min_quality": 90,
            "max_quality": 20,
        }));
        assert_eq!(custom.max_size_bytes, (5.5 * MIB as f64) as u64);
        assert!(custom.recursive);
        assert!(custom.delete_source);
        // min 不得大于 max。
        assert!(custom.min_quality <= custom.max_quality);
        assert_eq!(custom.max_quality, 20);

        // 超出范围的质量值必须 clamp 到 1..=100，而不是先截断成 u8。
        let clamped = build_options(&serde_json::json!({ "min_quality": 300, "max_quality": 500 }));
        assert_eq!(clamped.max_quality, 100);
        assert_eq!(clamped.min_quality, 100);

        let bytes = build_options(&serde_json::json!({ "max_size_bytes": 12345 }));
        assert_eq!(bytes.max_size_bytes, 12345);

        let alias = build_options(&serde_json::json!({ "target_size_mb": 2 }));
        assert_eq!(alias.max_size_bytes, 2 * MIB);

        // 非法目标回落到默认值。
        let invalid = build_options(&serde_json::json!({ "max_size_mb": -1 }));
        assert_eq!(invalid.max_size_bytes, 3 * MIB);
    }

    #[test]
    fn collect_inputs_handles_files_dirs_recursion_and_dedupe() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("a.png"), b"x").unwrap();
        fs::write(dir.join("b.JPG"), b"x").unwrap();
        fs::write(dir.join("note.txt"), b"x").unwrap();
        fs::write(dir.join("sub/c.webp"), b"x").unwrap();
        fs::write(dir.join("sub/deep/d.bmp"), b"x").unwrap();

        let top = collect_inputs(&[dir.path().to_path_buf()], false);
        let names: Vec<String> = top
            .files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.png", "b.JPG"]);

        let all = collect_inputs(&[dir.path().to_path_buf()], true);
        assert_eq!(all.files.len(), 4);
        // 目录里的非图片文件静默忽略，不算错误。
        assert!(all.notes.is_empty());

        // 直接传文件 + 目录：同一文件只处理一次。
        let mixed = collect_inputs(
            &[dir.join("a.png"), dir.path().to_path_buf()],
            false,
        );
        assert_eq!(mixed.files.len(), 2);

        // 不支持的扩展名给出说明。
        let unsupported = collect_inputs(&[dir.join("note.txt")], false);
        assert!(unsupported.files.is_empty());
        assert!(unsupported
            .notes
            .iter()
            .any(|note| note.contains("不是支持的图片扩展名")));
    }

    #[test]
    fn unique_output_path_never_overwrites() {
        let dir = TempDir::new();
        fs::write(dir.join("pic_压缩.png"), b"old").unwrap();
        fs::write(dir.join("pic_压缩 (1).png"), b"old").unwrap();
        assert_eq!(
            unique_output_path(dir.path(), "pic_压缩", "png"),
            dir.join("pic_压缩 (2).png")
        );
        assert_eq!(fs::read(dir.join("pic_压缩.png")).unwrap(), b"old".to_vec());
    }

    #[test]
    fn jpeg_quality_search_hits_target() {
        let image = noisy_image(512, 512, false);
        let target = 40 * 1024;
        let encoded =
            encode_to_target(&image, OutputKind::Jpeg, target, &[], &[], 40, 95).unwrap();
        assert!(encoded.bytes.len() as u64 <= target);
        assert!(encoded.quality.unwrap() >= 40);
        verify_encoded(&encoded.bytes, encoded.width, encoded.height, target).unwrap();
    }

    #[test]
    fn png_downscales_to_target_and_keeps_alpha() {
        let image = noisy_image(256, 256, true);
        let target = 20 * 1024;
        let encoded = encode_to_target(&image, OutputKind::Png, target, &[], &[], 40, 95).unwrap();
        assert!(encoded.bytes.len() as u64 <= target);
        assert!(encoded.resized);
        let decoded = image::load_from_memory(&encoded.bytes).unwrap();
        assert_eq!(decoded.color(), image::ColorType::Rgba8);
        verify_encoded(&encoded.bytes, encoded.width, encoded.height, target).unwrap();
    }

    #[test]
    fn png_encode_is_lossless_for_rgb8_and_rgba8() {
        for alpha in [false, true] {
            let image = noisy_image(32, 32, alpha);
            let bytes = encode_png(&image, &[], &[]).unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!(decoded.color(), image.color());
            assert_eq!(decoded.as_bytes(), image.as_bytes());
        }
    }

    #[test]
    fn png_encode_keeps_16_bit_depth() {
        let image = DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(8, 8, |x, y| {
            image::Rgb([(x * 1000) as u16, (y * 1000) as u16, 65535])
        }));
        let bytes = encode_png(&image, &[], &[]).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.color(), image::ColorType::Rgb16);
        assert_eq!(decoded.as_bytes(), image.as_bytes());
    }

    #[test]
    fn jpeg_keeps_color_channel_order() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 64, Rgb([200, 40, 30])));
        let encoded =
            encode_to_target(&image, OutputKind::Jpeg, 8 * 1024, &[], &[], 40, 95).unwrap();
        let decoded = image::load_from_memory(&encoded.bytes).unwrap().to_rgb8();
        let pixel = decoded.get_pixel(32, 32);
        assert!(
            pixel[0] > pixel[1] && pixel[1] > pixel[2],
            "颜色通道可能被交换：{pixel:?}"
        );
    }

    #[test]
    fn icc_and_exif_survive_png_recompression() {
        let icc = b"fake-icc-profile-bytes".to_vec();
        let exif = b"II*\0\x08\0\0\0".to_vec();
        let image = noisy_image(64, 64, false).to_rgb8();
        let mut original = Vec::new();
        {
            let mut encoder =
                PngEncoder::new_with_quality(&mut original, CompressionType::Fast, FilterType::Adaptive);
            encoder.set_icc_profile(icc.clone()).unwrap();
            encoder.set_exif_metadata(exif.clone()).unwrap();
            encoder
                .write_image(image.as_raw(), 64, 64, ExtendedColorType::Rgb8)
                .unwrap();
        }

        let decoded = decode_source(&original).unwrap();
        assert_eq!(decoded.icc_profile, icc);
        assert_eq!(decoded.exif, exif);

        let target = original.len() as u64 - 1;
        let encoded = encode_to_target(
            &decoded.image,
            OutputKind::Png,
            target,
            &decoded.icc_profile,
            &decoded.exif,
            40,
            95,
        )
        .unwrap();
        assert!(encoded.bytes.len() as u64 <= target);

        let round = decode_source(&encoded.bytes).unwrap();
        assert_eq!(round.icc_profile, icc);
        assert_eq!(round.exif, exif);
    }

    #[test]
    fn icc_and_exif_survive_jpeg_recompression() {
        let icc = b"fake-icc-profile-bytes".to_vec();
        let exif = b"II*\0\x08\0\0\0".to_vec();
        let image = noisy_image(64, 64, false).to_rgb8();
        let mut original = Vec::new();
        {
            let mut encoder = JpegEncoder::new_with_quality(&mut original, 92);
            encoder.set_icc_profile(icc.clone()).unwrap();
            encoder.set_exif_metadata(exif.clone()).unwrap();
            encoder
                .write_image(image.as_raw(), 64, 64, ExtendedColorType::Rgb8)
                .unwrap();
        }

        let decoded = decode_source(&original).unwrap();
        assert_eq!(decoded.icc_profile, icc);
        assert_eq!(decoded.exif, exif);

        let target = original.len() as u64 * 7 / 10;
        let encoded = encode_to_target(
            &decoded.image,
            OutputKind::Jpeg,
            target,
            &decoded.icc_profile,
            &decoded.exif,
            40,
            95,
        )
        .unwrap();
        assert!(encoded.bytes.len() as u64 <= target);

        let round = decode_source(&encoded.bytes).unwrap();
        assert_eq!(round.icc_profile, icc);
        assert_eq!(round.exif, exif);
    }

    #[test]
    fn compress_file_writes_unique_output_and_keeps_source() {
        let dir = TempDir::new();
        let source = dir.join("big.png");
        noisy_image(256, 256, true).save(&source).unwrap();
        let source_len = fs::metadata(&source).unwrap().len();

        let options = CompressOptions {
            max_size_bytes: 20 * 1024,
            ..CompressOptions::default()
        };
        let outcome = compress_file(&source, &options);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let output = outcome.output.expect("应有输出文件");
        assert!(output.exists());
        assert!(fs::metadata(&output).unwrap().len() <= options.max_size_bytes);
        assert!(output.file_name().unwrap().to_string_lossy().contains("_压缩"));
        assert!(source.exists());
        assert!(outcome.output_bytes <= source_len);
        let decoded = image::load_from_memory(&fs::read(&output).unwrap()).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (outcome.width, outcome.height));
    }

    #[test]
    fn compress_file_deletes_source_only_after_success() {
        let dir = TempDir::new();
        let source = dir.join("big.png");
        noisy_image(128, 128, false).save(&source).unwrap();

        let options = CompressOptions {
            max_size_bytes: 10 * 1024,
            delete_source: true,
            ..CompressOptions::default()
        };
        let outcome = compress_file(&source, &options);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.deleted_source);
        assert!(!source.exists());
        assert!(outcome.output.as_ref().unwrap().exists());
    }

    #[test]
    fn compress_file_skips_when_already_small() {
        let dir = TempDir::new();
        let source = dir.join("small.png");
        DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, Rgb([1, 2, 3])))
            .save(&source)
            .unwrap();

        let outcome = compress_file(&source, &CompressOptions::default());
        assert!(outcome.error.is_none());
        assert!(outcome.skipped.is_some());
        assert!(outcome.output.is_none());
        // 不应产生任何新文件。
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn compress_file_reports_error_and_keeps_source_for_corrupt_file() {
        let dir = TempDir::new();
        let source = dir.join("corrupt.png");
        fs::write(&source, b"this is definitely not an image").unwrap();

        let options = CompressOptions {
            max_size_bytes: 4,
            ..CompressOptions::default()
        };
        let outcome = compress_file(&source, &options);
        assert!(outcome.error.is_some());
        assert!(outcome.output.is_none());
        assert!(source.exists());
        // 不应遗留临时文件。
        let leftovers: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path != &source)
            .collect();
        assert!(leftovers.is_empty(), "遗留文件：{leftovers:?}");
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(3 * MIB), "3.00 MB");
    }

    fn fake_icc(space: &[u8; 4]) -> Vec<u8> {
        let mut icc = vec![0u8; 128];
        icc[16..20].copy_from_slice(space);
        icc
    }

    #[test]
    fn filter_icc_keeps_matching_and_drops_mismatched_space() {
        let rgb = DynamicImage::ImageRgb8(RgbImage::new(4, 4));
        let (kept, note) = filter_icc(&fake_icc(b"RGB "), &rgb);
        assert_eq!(kept.len(), 128);
        assert!(note.is_none());

        let (dropped, note) = filter_icc(&fake_icc(b"CMYK"), &rgb);
        assert!(dropped.is_empty());
        assert!(note.unwrap().contains("CMYK"));

        let gray = DynamicImage::ImageLuma8(image::GrayImage::new(4, 4));
        let (kept, note) = filter_icc(&fake_icc(b"GRAY"), &gray);
        assert!(!kept.is_empty());
        assert!(note.is_none());

        // 未知签名无法判断，保守保留。
        let (kept, note) = filter_icc(&fake_icc(b"\0\0\0\0"), &rgb);
        assert!(!kept.is_empty());
        assert!(note.is_none());
    }

    #[test]
    fn multiframe_detection_covers_common_containers() {
        assert!(may_be_multiframe(ImageFormat::Gif, b""));
        assert!(may_be_multiframe(ImageFormat::Tiff, b""));
        assert!(may_be_multiframe(ImageFormat::Ico, b""));
        assert!(!may_be_multiframe(ImageFormat::Jpeg, b""));
        assert!(!may_be_multiframe(ImageFormat::Bmp, b""));
        assert!(!may_be_multiframe(ImageFormat::WebP, b"RIFF....WEBPVP8 "));
        assert!(may_be_multiframe(ImageFormat::WebP, b"RIFF....WEBPVP8XANIM"));

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"acTL");
        png.extend_from_slice(&[0, 0, 0, 0]);
        assert!(may_be_multiframe(ImageFormat::Png, &png));
        assert!(!may_be_multiframe(ImageFormat::Png, b"plain"));
    }

    #[test]
    fn icc_and_exif_survive_downscale() {
        let icc = fake_icc(b"RGB ");
        let exif = b"II*\0\x08\0\0\0".to_vec();
        let image = noisy_image(256, 256, false);
        let target = 12 * 1024;
        let encoded =
            encode_to_target(&image, OutputKind::Png, target, &icc, &exif, 40, 95).unwrap();
        assert!(encoded.resized, "目标足够小，应触发缩小");
        assert!(encoded.bytes.len() as u64 <= target);

        let round = decode_source(&encoded.bytes).unwrap();
        assert_eq!(round.icc_profile, icc);
        assert_eq!(round.exif, exif);
    }

    #[test]
    fn animated_gif_is_not_deleted_even_when_requested() {
        use image::codecs::gif::GifEncoder;
        use image::Frame;

        let dir = TempDir::new();
        let source = dir.join("anim.gif");
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            for _ in 0..2 {
                encoder
                    .encode_frame(Frame::new(noisy_image(64, 64, true).to_rgba8()))
                    .unwrap();
            }
        }
        fs::write(&source, &bytes).unwrap();

        let options = CompressOptions {
            max_size_bytes: 12 * 1024,
            delete_source: true,
            ..CompressOptions::default()
        };
        assert!(
            bytes.len() as u64 > options.max_size_bytes,
            "测试 GIF 应大于目标：{} 字节",
            bytes.len()
        );

        let outcome = compress_file(&source, &options);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.output.is_some());
        assert!(!outcome.deleted_source);
        assert!(source.exists(), "动图原文件必须保留");
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("动图") || warning.contains("多帧")));
    }

    #[test]
    fn publish_never_overwrites_an_existing_file() {
        let dir = TempDir::new();
        let existing = dir.join("pic_压缩.png");
        fs::write(&existing, b"keep-me").unwrap();

        let temp = write_temp(dir.path(), b"new-bytes").unwrap();
        let published = publish_temp(dir.path(), &temp, "pic_压缩", "png").unwrap();

        assert_eq!(fs::read(&existing).unwrap(), b"keep-me".to_vec());
        assert_eq!(fs::read(&published).unwrap(), b"new-bytes".to_vec());
        assert_ne!(published, existing);
        assert!(!temp.exists());
    }
}
