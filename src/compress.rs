//! 图片压缩核心逻辑。
//!
//! 提供「高 / 中 / 低」三档压缩模式，把 PNG / JPG / JPEG 压到对应的体积区间：
//! - 高：约 2–5 MB，尽量保留分辨率与清晰度；
//! - 中：约 200 KB–2 MB；
//! - 低：约 <200 KB，体积优先。
//!
//! 策略：
//! - JPG：优先保留分辨率，二分搜索 JPEG 质量；如果质量太低仍超标，再按比例缩小尺寸。
//! - PNG：继续输出 PNG（保留透明通道），用调色板量化 + 必要缩放控制体积。

use std::borrow::Cow;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use color_quant::NeuQuant;
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder, SamplingFactor};

const KB: u64 = 1024;
const MB: u64 = 1024 * 1024;

/// 压缩模式，决定目标体积区间。
///
/// 算法会尽量贴近区间上限（`accept_high`），只有当结果明显小于下限
/// （`accept_low`）时才回退到更大的分辨率，因此输出通常落在区间内。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompressionMode {
    /// 高：约 2–5 MB。
    High,
    /// 中：约 200 KB–2 MB。
    Medium,
    /// 低：约 <200 KB。
    Low,
}

impl CompressionMode {
    /// 界面上的排列顺序：低在左，高在右。
    pub const ALL: [CompressionMode; 3] =
        [CompressionMode::Low, CompressionMode::Medium, CompressionMode::High];

    /// 界面上的短标签（高 / 中 / 低）。
    pub fn label(&self) -> &'static str {
        match self {
            CompressionMode::High => "高",
            CompressionMode::Medium => "中",
            CompressionMode::Low => "低",
        }
    }

    /// 界面上的目标体积区间描述。
    pub fn range_label(&self) -> &'static str {
        match self {
            CompressionMode::High => "2–5 MB",
            CompressionMode::Medium => "200 KB–2 MB",
            CompressionMode::Low => "<200 KB",
        }
    }

    /// 模式按钮上的一行标签，含体积区间。
    pub fn button_label(&self) -> &'static str {
        match self {
            CompressionMode::High => "高 · 2–5 MB",
            CompressionMode::Medium => "中 · 200 KB–2 MB",
            CompressionMode::Low => "低 · <200 KB",
        }
    }

    /// 体积区间的下限；低模式无下限，越小越好。
    fn accept_low(&self) -> u64 {
        match self {
            CompressionMode::High => 2 * MB,
            CompressionMode::Medium => 200 * KB,
            CompressionMode::Low => 0,
        }
    }

    /// 体积区间的上限（算法会尽量贴近它）。
    fn accept_high(&self) -> u64 {
        match self {
            CompressionMode::High => 5 * MB,
            CompressionMode::Medium => 2 * MB,
            CompressionMode::Low => 200 * KB,
        }
    }

    /// 绝对不允许超过的上限。
    fn hard_max(&self) -> u64 {
        self.accept_high()
    }
}

/// 把字节数格式化成人类可读文本，用于错误提示。
fn fmt_bytes(bytes: u64) -> String {
    if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

const QUALITY_PROBE: u8 = 72;
const QUALITY_MIN: u8 = 35;
const QUALITY_MAX: u8 = 95;

/// 正常情况下的最小短边；避免把图片压成看不清的缩略图。
const MIN_SHORT_EDGE: u32 = 200;
/// 兜底时的最小短边。
const FALLBACK_SHORT_EDGE: u32 = 96;

#[derive(Debug, Clone)]
pub struct CompressionResult {
    pub path: PathBuf,
    pub backup: Option<PathBuf>,
    pub original_bytes: u64,
    pub output_bytes: u64,
    pub original_width: u32,
    pub original_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    /// 例如 "JPEG 质量 78"、"PNG 128 色"。
    pub note: String,
    /// 原图本来就在目标范围内，未修改任何文件。
    pub skipped: bool,
}

impl CompressionResult {
    pub fn saved_percent(&self) -> f64 {
        if self.original_bytes == 0 {
            return 0.0;
        }
        (1.0 - self.output_bytes as f64 / self.original_bytes as f64) * 100.0
    }
}

/// 压缩一张图片。
///
/// 成功压缩时：
/// 1. 原文件重命名为 `<名字>_0.<扩展名>`（重名时继续追加 `_0`）；
/// 2. 压缩结果写到原文件名。
///
/// 如果原图已经落在所选模式的目标区间内，则直接返回 `skipped = true`，不改动任何文件。
pub fn compress_file(path: &Path, mode: CompressionMode) -> Result<CompressionResult, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| "文件没有扩展名，只支持 .png / .jpg / .jpeg".to_string())?;

    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
        return Err("只支持 PNG 和 JPG/JPEG 图片".to_string());
    }

    let original = fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let original_bytes = original.len() as u64;

    let (img, format) = decode_image(&original)?;
    let (original_width, original_height) = img.dimensions();

    match (format, ext.as_str()) {
        (ImageFormat::Jpeg, "jpg" | "jpeg") | (ImageFormat::Png, "png") => {}
        _ => {
            return Err("文件扩展名与实际图片格式不一致".to_string());
        }
    }

    if original_bytes <= mode.accept_high() {
        return Ok(CompressionResult {
            path: path.to_path_buf(),
            backup: None,
            original_bytes,
            output_bytes: original_bytes,
            original_width,
            original_height,
            output_width: original_width,
            output_height: original_height,
            note: format!(
                "原图已在目标范围（{}）内，无需压缩",
                mode.range_label()
            ),
            skipped: true,
        });
    }

    let (out, output_width, output_height, note) = match format {
        ImageFormat::Jpeg => compress_jpeg(&img, mode)?,
        ImageFormat::Png => compress_png(&img, mode)?,
        _ => unreachable!(),
    };

    if out.len() as u64 > mode.hard_max() {
        return Err(format!(
            "压缩结果仍有 {}，超过「{}」模式上限，已取消写入",
            fmt_bytes(out.len() as u64),
            mode.range_label()
        ));
    }

    let backup = backup_path(path);
    let tmp = temp_path(path);

    fs::write(&tmp, &out).map_err(|e| format!("写入临时文件失败：{e}"))?;

    if let Err(e) = fs::rename(path, &backup) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("备份原图失败（文件可能被占用）：{e}"));
    }

    if let Err(e) = fs::rename(&tmp, path) {
        // 尽量恢复原文件，避免用户丢失图片。
        let _ = fs::rename(&backup, path);
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入压缩结果失败：{e}"));
    }

    Ok(CompressionResult {
        path: path.to_path_buf(),
        backup: Some(backup),
        original_bytes,
        output_bytes: out.len() as u64,
        original_width,
        original_height,
        output_width,
        output_height,
        note,
        skipped: false,
    })
}

fn decode_image(bytes: &[u8]) -> Result<(DynamicImage, ImageFormat), String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("读取图片失败：{e}"))?;

    let format = reader
        .format()
        .ok_or_else(|| "无法识别图片格式".to_string())?;

    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
        return Err("只支持 PNG 和 JPG/JPEG 图片".to_string());
    }

    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("解析图片失败：{e}"))?;

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("解码图片失败：{e}"))?;
    img.apply_orientation(orientation);

    Ok((img, format))
}

// ---------------------------------------------------------------------------
// JPEG
// ---------------------------------------------------------------------------

fn compress_jpeg(
    base: &DynamicImage,
    mode: CompressionMode,
) -> Result<(Vec<u8>, u32, u32, String), String> {
    let accept_low = mode.accept_low();
    let accept_high = mode.accept_high();

    let (width, height) = base.dimensions();
    let min_scale = min_scale_for(width, height, MIN_SHORT_EDGE);

    // 找到“质量 72 能压进目标上限”的最大尺寸。
    let scale = find_scale(min_scale, |s| {
        encode_jpeg_at(base, s, QUALITY_PROBE)
            .map(|bytes| bytes.len() as u64 <= accept_high)
            .unwrap_or(false)
    });

    let mut img = resize_dynamic(base, scale);
    let (mut bytes, mut quality) = best_quality_at(accept_high, |q| encode_jpeg(&img, q))?
        .ok_or_else(|| "无法在目标体积内完成 JPEG 压缩".to_string())?;

    // 极少见的兜底：继续缩小，直到满足可接受上限。
    let mut current_scale = scale;
    while bytes.len() as u64 > accept_high && current_scale > 0.03 {
        current_scale *= 0.8;
        img = resize_dynamic(base, current_scale);
        if let Some((b, q)) = best_quality_at(accept_high, |q| encode_jpeg(&img, q))? {
            bytes = b;
            quality = q;
        }
    }

    // 如果压出来远小于目标，说明还有体积预算，可以换更大的分辨率。
    if (bytes.len() as u64) < accept_low && current_scale < 0.999 {
        let mut s = current_scale;
        for _ in 0..3 {
            s = (s * 1.15).min(1.0);
            if s <= current_scale + 0.005 {
                break;
            }
            let bigger = resize_dynamic(base, s);
            match best_quality_at(accept_high, |q| encode_jpeg(&bigger, q))? {
                Some((b, q)) if q >= 50 && b.len() as u64 > bytes.len() as u64 => {
                    bytes = b;
                    quality = q;
                    current_scale = s;
                    img = bigger;
                    if bytes.len() as u64 >= accept_low {
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    if bytes.len() as u64 > mode.hard_max() {
        return Err(format!(
            "压缩结果仍有 {}，超过「{}」模式上限",
            fmt_bytes(bytes.len() as u64),
            mode.range_label()
        ));
    }

    let (width, height) = img.dimensions();
    Ok((bytes, width, height, format!("JPEG 质量 {quality}")))
}

/// 尺寸探测用的轻量编码：使用更快的 Triangle 滤镜，避免反复做昂贵的 Lanczos3 缩放。
fn encode_jpeg_at(base: &DynamicImage, scale: f64, quality: u8) -> Result<Vec<u8>, String> {
    if scale >= 0.999 {
        return encode_jpeg(base, quality);
    }
    let img = resize_dynamic_with(base, scale, FilterType::Triangle);
    encode_jpeg(&img, quality)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Err("图片尺寸为空".to_string());
    }
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err("图片尺寸超出 JPEG 编码器限制".to_string());
    }

    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new(&mut out, quality);
    // 4:2:0 色度抽样 + 渐进式，在相同观感下体积更小。
    encoder.set_sampling_factor(SamplingFactor::R_4_2_0);
    encoder.set_progressive(true);

    let result = match img {
        DynamicImage::ImageLuma8(gray) => encoder.encode(
            gray.as_raw(),
            width as u16,
            height as u16,
            JpegColorType::Luma,
        ),
        DynamicImage::ImageLumaA8(_) => {
            let gray = img.to_luma8();
            encoder.encode(
                gray.as_raw(),
                width as u16,
                height as u16,
                JpegColorType::Luma,
            )
        }
        DynamicImage::ImageRgb8(rgb) => encoder.encode(
            rgb.as_raw(),
            width as u16,
            height as u16,
            JpegColorType::Rgb,
        ),
        _ => {
            let rgb = img.to_rgb8();
            encoder.encode(
                rgb.as_raw(),
                width as u16,
                height as u16,
                JpegColorType::Rgb,
            )
        }
    };

    result.map_err(|e| format!("JPEG 编码失败：{e}"))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// PNG
// ---------------------------------------------------------------------------

fn compress_png(
    base: &DynamicImage,
    mode: CompressionMode,
) -> Result<(Vec<u8>, u32, u32, String), String> {
    let accept_high = mode.accept_high();

    let (width, height) = base.dimensions();
    let base_rgba = base.to_rgba8();
    // 不透明图片可以跳掉预乘/反预乘，能省下不少时间。
    let has_alpha = base_rgba.pixels().any(|pixel| pixel[3] != 255);
    let min_scale = min_scale_for(width, height, MIN_SHORT_EDGE);

    // 尺寸探测用快速缩放 + 快速压缩，最终输出仍然使用高质量设置。
    let scale = find_scale(min_scale, |s| {
        encode_png_probe_at(&base_rgba, s, 256, has_alpha)
            .map(|(bytes, _)| bytes.len() as u64 <= accept_high)
            .unwrap_or(false)
    });

    let mut rgba = resize_rgba(
        &base_rgba,
        scale,
        1,
        FilterType::Lanczos3,
        has_alpha,
    );
    let (mut bytes, mut used_colors) = encode_png_palette(&rgba, 256)?;

    if bytes.len() as u64 > accept_high {
        // 先用快速压缩找出合适的颜色数，最后只做一次高质量编码。
        let target = accept_high.saturating_sub(accept_high / 50);
        let mut chosen = None;
        for colors in [192usize, 128, 96, 64, 48, 32, 24, 16, 12, 8, 6, 4, 2] {
            let (candidate, _) = encode_png_palette_probe(&rgba, colors)?;
            if candidate.len() as u64 <= target {
                chosen = Some(colors);
                break;
            }
        }
        if let Some(colors) = chosen {
            let (candidate, used) = encode_png_palette(&rgba, colors)?;
            if candidate.len() as u64 <= accept_high {
                bytes = candidate;
                used_colors = used;
            }
        }
    }

    // 极端兜底：按体积比例一次性估计新尺寸，避免反复全图缩放。
    let mut current_scale = scale;
    let mut attempts = 0;
    while bytes.len() as u64 > accept_high && current_scale > 0.03 && attempts < 4 {
        attempts += 1;
        let ratio = (accept_high as f64 / bytes.len().max(1) as f64).sqrt() * 0.92;
        current_scale = (current_scale * ratio.clamp(0.5, 0.95)).max(0.03);
        rgba = resize_rgba(
            &base_rgba,
            current_scale,
            FALLBACK_SHORT_EDGE,
            FilterType::Triangle,
            has_alpha,
        );
        let (candidate, used) = encode_png_palette(&rgba, 64)?;
        bytes = candidate;
        used_colors = used;
    }

    if bytes.len() as u64 > mode.hard_max() {
        return Err(format!(
            "压缩结果仍有 {}，超过「{}」模式上限",
            fmt_bytes(bytes.len() as u64),
            mode.range_label()
        ));
    }

    let (width, height) = rgba.dimensions();
    Ok((bytes, width, height, format!("PNG {used_colors} 色")))
}

/// 尺寸探测：快速缩放 + 快速压缩，结果只用来判断是否放得下。
fn encode_png_probe_at(
    base: &RgbaImage,
    scale: f64,
    colors: usize,
    has_alpha: bool,
) -> Result<(Vec<u8>, usize), String> {
    let rgba: Cow<'_, RgbaImage> = if scale >= 0.999 {
        Cow::Borrowed(base)
    } else {
        Cow::Owned(resize_rgba(
            base,
            scale,
            1,
            FilterType::Triangle,
            has_alpha,
        ))
    };
    encode_png_palette_probe(&rgba, colors)
}

/// 最终输出：使用高质量压缩和正常量化采样。
fn encode_png_palette(img: &RgbaImage, colors: usize) -> Result<(Vec<u8>, usize), String> {
    encode_png_palette_with(img, colors, png::Compression::High, false)
}

/// 探测用：快速压缩 + 更稀疏的量化采样，只关心大概体积。
fn encode_png_palette_probe(img: &RgbaImage, colors: usize) -> Result<(Vec<u8>, usize), String> {
    encode_png_palette_with(img, colors, png::Compression::Fast, true)
}

/// 把 RGBA 图片量化成 8-bit 调色板 PNG。
///
/// 返回 `(PNG 字节, 实际使用的颜色数)`。
fn encode_png_palette_with(
    img: &RgbaImage,
    colors: usize,
    compression: png::Compression,
    probe: bool,
) -> Result<(Vec<u8>, usize), String> {
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Err("图片尺寸为空".to_string());
    }

    let pixel_count = width as usize * height as usize;
    let colors = colors.clamp(2, 256).min(pixel_count.max(2));

    // 小图用更密的采样，大图适当采样以控制耗时；探测时进一步降低采样密度。
    let sample_factor = if probe {
        if pixel_count > 100_000 { 24 } else { 4 }
    } else if pixel_count > 400_000 {
        10
    } else {
        1
    };
    let quantizer = NeuQuant::new(sample_factor, colors, img.as_raw());

    // 直接按调色板量化每个像素，避免依赖 image 内部的 color_quant 版本。
    let mut indices = Vec::with_capacity(pixel_count);
    for pixel in img.pixels() {
        indices.push(quantizer.index_of(&pixel.0) as u8);
    }

    let max_index = indices.iter().copied().max().unwrap_or(0) as usize;
    let used_colors = (max_index + 1).min(colors).max(1);

    let map = quantizer.color_map_rgba();
    let mut palette = Vec::with_capacity(used_colors * 3);
    let mut transparency = Vec::with_capacity(used_colors);
    let mut has_alpha = false;

    for i in 0..used_colors {
        let offset = i * 4;
        palette.extend_from_slice(&map[offset..offset + 3]);
        let alpha = map[offset + 3];
        transparency.push(alpha);
        if alpha < 255 {
            has_alpha = true;
        }
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(palette);
        if has_alpha {
            encoder.set_trns(transparency);
        }
        encoder.set_compression(compression);

        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("PNG 编码失败：{e}"))?;
        writer
            .write_image_data(&indices)
            .map_err(|e| format!("PNG 编码失败：{e}"))?;
    }

    Ok((out, used_colors))
}

// ---------------------------------------------------------------------------
// 通用工具
// ---------------------------------------------------------------------------

/// 二分搜索最大的可用缩放比例。
fn find_scale<F>(min_scale: f64, mut fits: F) -> f64
where
    F: FnMut(f64) -> bool,
{
    let min_scale = min_scale.clamp(0.02, 1.0);
    if fits(1.0) {
        return 1.0;
    }
    if !fits(min_scale) {
        return min_scale;
    }

    let mut low = min_scale;
    let mut high = 1.0;
    // 5 次已足够接近最大尺寸，缩小的收益有限，减少探测次数换取速度。
    for _ in 0..5 {
        let mid = (low + high) / 2.0;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

/// 在固定尺寸下，二分搜索能压进 `accept_high` 的最高质量。
fn best_quality_at<F>(accept_high: u64, mut encode: F) -> Result<Option<(Vec<u8>, u8)>, String>
where
    F: FnMut(u8) -> Result<Vec<u8>, String>,
{
    let highest = encode(QUALITY_MAX)?;
    if highest.len() as u64 <= accept_high {
        return Ok(Some((highest, QUALITY_MAX)));
    }

    let lowest = encode(QUALITY_MIN)?;
    if lowest.len() as u64 > accept_high {
        return Ok(None);
    }

    let mut low = QUALITY_MIN;
    let mut high = QUALITY_MAX;
    let mut best = lowest;

    while low + 1 < high {
        let mid = (low + high) / 2;
        let candidate = encode(mid)?;
        if candidate.len() as u64 <= accept_high {
            low = mid;
            best = candidate;
        } else {
            high = mid;
        }
    }

    Ok(Some((best, low)))
}

fn min_scale_for(width: u32, height: u32, min_short_edge: u32) -> f64 {
    let short_edge = width.min(height).max(1);
    (min_short_edge as f64 / short_edge as f64).clamp(0.02, 1.0)
}

fn resize_dynamic(base: &DynamicImage, scale: f64) -> DynamicImage {
    resize_dynamic_with(base, scale, FilterType::Lanczos3)
}

fn resize_dynamic_with(base: &DynamicImage, scale: f64, filter: FilterType) -> DynamicImage {
    let (width, height) = base.dimensions();
    let max_dimension_scale = (65_000.0 / width.max(height).max(1) as f64).min(1.0);
    let scale = scale.clamp(0.01, max_dimension_scale);
    let new_width = ((width as f64 * scale).round() as u32).max(1);
    let new_height = ((height as f64 * scale).round() as u32).max(1);

    if new_width == width && new_height == height {
        base.clone()
    } else {
        base.resize_exact(new_width, new_height, filter)
    }
}

fn resize_rgba(
    base: &RgbaImage,
    scale: f64,
    min_short_edge: u32,
    filter: FilterType,
    has_alpha: bool,
) -> RgbaImage {
    let (width, height) = base.dimensions();
    let short_edge = width.min(height).max(1);
    let floor_scale = if scale < 0.25 {
        (min_short_edge as f64 / short_edge as f64).min(1.0)
    } else {
        0.0
    };
    let scale = scale.clamp(floor_scale.max(0.01), 1.0);
    let new_width = ((width as f64 * scale).round() as u32).max(1);
    let new_height = ((height as f64 * scale).round() as u32).max(1);

    if new_width == width && new_height == height {
        return base.clone();
    }

    // 不透明图片不需要预乘/反预乘，直接缩放。
    if !has_alpha {
        return imageops::resize(base, new_width, new_height, filter);
    }

    // 先预乘 alpha 再缩放，避免透明背景的 RGB 在插值时产生黑边。
    let mut premultiplied = RgbaImage::new(width, height);
    for (source, target) in base.pixels().zip(premultiplied.pixels_mut()) {
        let alpha = source[3] as u32;
        target[0] = ((source[0] as u32 * alpha + 127) / 255) as u8;
        target[1] = ((source[1] as u32 * alpha + 127) / 255) as u8;
        target[2] = ((source[2] as u32 * alpha + 127) / 255) as u8;
        target[3] = source[3];
    }

    let mut resized = imageops::resize(&premultiplied, new_width, new_height, filter);

    for pixel in resized.pixels_mut() {
        let alpha = pixel[3] as u32;
        if alpha == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
        } else {
            for channel in 0..3 {
                let value = (pixel[channel] as u32).min(alpha);
                pixel[channel] = ((value * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }

    resized
}

fn backup_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());
    let ext = path.extension().map(|e| e.to_string_lossy().to_string());

    // 重名时继续追加 `_0`，而不是递增序号。
    let mut name = stem.clone();
    for _ in 0..10_000 {
        let candidate = match &ext {
            Some(ext) => parent.join(format!("{name}_0.{ext}")),
            None => parent.join(format!("{name}_0")),
        };
        if !candidate.exists() {
            return candidate;
        }
        name.push_str("_0");
    }

    parent.join(format!("{stem}_0_{}", std::process::id()))
}

fn temp_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());

    for n in 0..10_000 {
        let candidate = parent.join(format!(".{stem}.tinyimage.{}.{n}.tmp", std::process::id()));
        if !candidate.exists() {
            return candidate;
        }
    }

    parent.join(format!(".{stem}.tinyimage.tmp"))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tinyimage_test_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn noisy_rgb(width: u32, height: u32) -> RgbImage {
        let mut img = RgbImage::new(width, height);
        let mut seed = 0x1234_5678u32;
        for pixel in img.pixels_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 16) as u8;
            let g = (seed >> 8) as u8;
            let b = seed as u8;
            *pixel = Rgb([r, g, b]);
        }
        img
    }

    fn write_truecolor_png(path: &Path, img: &RgbaImage) {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, img.width(), img.height());
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(img.as_raw()).unwrap();
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn jpeg_reaches_target_and_keeps_backup() {
        let dir = temp_dir("jpg");
        let path = dir.join("photo.jpg");
        let mode = CompressionMode::Low;

        let source = DynamicImage::ImageRgb8(noisy_rgb(1800, 1200));
        let bytes = encode_jpeg(&source, 95).unwrap();
        assert!(bytes.len() as u64 > mode.accept_high());
        fs::write(&path, &bytes).unwrap();

        let result = compress_file(&path, mode).unwrap();
        println!(
            "jpg: {} -> {} bytes, {}x{} -> {}x{}, {}",
            result.original_bytes,
            result.output_bytes,
            result.original_width,
            result.original_height,
            result.output_width,
            result.output_height,
            result.note
        );
        assert!(!result.skipped);
        assert!(
            result.output_bytes <= mode.accept_high(),
            "output={}",
            result.output_bytes
        );
        assert!(result.output_bytes < result.original_bytes);
        let backup = result.backup.as_ref().unwrap();
        assert!(backup.exists());
        assert_eq!(backup.file_name().unwrap(), "photo_0.jpg");
        assert!(path.exists());
        assert!(result.output_width < result.original_width);

        let written = fs::read(&path).unwrap();
        assert_eq!(image::guess_format(&written).unwrap(), ImageFormat::Jpeg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_stays_png_and_preserves_alpha() {
        let dir = temp_dir("png");
        let path = dir.join("logo.png");
        let mode = CompressionMode::Low;

        let mut img = RgbaImage::new(1600, 1100);
        let mut seed = 0x9E37_79B9u32;
        for (x, _y, pixel) in img.enumerate_pixels_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 16) as u8;
            let g = (seed >> 8) as u8;
            let b = seed as u8;
            let alpha = if x < 250 { 0 } else { 255 };
            *pixel = Rgba([r, g, b, alpha]);
        }
        write_truecolor_png(&path, &img);
        assert!(fs::metadata(&path).unwrap().len() > mode.accept_high());

        let result = compress_file(&path, mode).unwrap();
        println!(
            "png: {} -> {} bytes, {}x{} -> {}x{}, {}",
            result.original_bytes,
            result.output_bytes,
            result.original_width,
            result.original_height,
            result.output_width,
            result.output_height,
            result.note
        );
        assert!(!result.skipped);
        assert!(
            result.output_bytes <= mode.accept_high(),
            "output={}",
            result.output_bytes
        );

        let written = fs::read(&path).unwrap();
        assert_eq!(image::guess_format(&written).unwrap(), ImageFormat::Png);

        let decoded = image::load_from_memory(&written).unwrap().to_rgba8();
        assert!(decoded.get_pixel(10, 10)[3] < 128);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_file_is_not_modified() {
        let dir = temp_dir("skip");
        let path = dir.join("small.jpg");
        let mode = CompressionMode::Low;

        let source = DynamicImage::ImageRgb8(noisy_rgb(320, 200));
        let bytes = encode_jpeg(&source, 55).unwrap();
        assert!(bytes.len() as u64 <= mode.accept_high());
        fs::write(&path, &bytes).unwrap();

        let result = compress_file(&path, mode).unwrap();
        assert!(result.skipped);
        assert!(result.backup.is_none());
        assert_eq!(fs::read(&path).unwrap(), bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn high_mode_caps_at_upper_limit() {
        let dir = temp_dir("high");
        let path = dir.join("big.jpg");
        let mode = CompressionMode::High;

        let source = DynamicImage::ImageRgb8(noisy_rgb(5200, 3600));
        let bytes = encode_jpeg(&source, 95).unwrap();
        assert!(bytes.len() as u64 > mode.accept_high());
        fs::write(&path, &bytes).unwrap();

        let result = compress_file(&path, mode).unwrap();
        println!(
            "high: {} -> {} bytes, {}x{} -> {}x{}, {}",
            result.original_bytes,
            result.output_bytes,
            result.original_width,
            result.original_height,
            result.output_width,
            result.output_height,
            result.note
        );
        assert!(!result.skipped);
        assert!(
            result.output_bytes <= mode.accept_high(),
            "output={}",
            result.output_bytes
        );
        assert!(result.output_bytes < result.original_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_name_gets_suffix_when_taken() {
        let dir = temp_dir("backup");
        let path = dir.join("photo.jpg");
        fs::write(&path, b"x").unwrap();
        fs::write(dir.join("photo_0.jpg"), b"old").unwrap();

        let backup = backup_path(&path);
        assert_eq!(backup.file_name().unwrap(), "photo_0_0.jpg");

        let _ = fs::remove_dir_all(&dir);
    }
}
