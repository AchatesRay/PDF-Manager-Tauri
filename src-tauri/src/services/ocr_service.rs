use crate::services::model_manager::{ModelManager, ModelType};
use crate::services::page_selector::VisualSignal;
use crate::services::text_postprocess::{detect_text_language, optimize_by_language};
use image::{DynamicImage, GenericImageView, imageops};
use oar_ocr::prelude::*;
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, error, info, warn};

#[derive(Error, Debug)]
pub enum OcrError {
    #[error("模型文件缺失: {0}")]
    ModelsMissing(String),
    #[error("OCR 初始化失败: {0}")]
    InitFailed(String),
    #[error("OCR 识别失败: {0}")]
    OcrFailed(String),
    #[error("模型目录不存在")]
    ModelDirNotFound,
}

/// OCR 服务状态
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OcrStatus {
    pub available: bool,
    pub models_ready: bool,
    pub missing_files: Vec<String>,
    pub models_dir: String,
    /// 当前启用的模型（None = 已禁用所有模型，OCR 不可用）
    pub active_model: Option<String>,
}

/// 默认最大图像尺寸 - 优化：2000 -> 3000，提升小字体识别率
const DEFAULT_MAX_IMAGE_DIMENSION: u32 = 3000;

/// 分块处理的最大尺寸（每个分块）- 优化：800 -> 1200，减少文字截断
const TILE_MAX_DIMENSION: u32 = 1200;

/// 最小分块尺寸（用于内存不足时降级处理）- 优化：400 -> 600
const MIN_TILE_DIMENSION: u32 = 600;

/// 内存不足时的最大重试次数
const MAX_MEMORY_RETRIES: u32 = 3;

/// 最低置信度阈值（0.0-1.0）- 优化：0.5 -> 0.35
/// PP-OCRv5 Mobile 模型置信度偏低，降低阈值以保留更多有效识别结果
const MIN_CONFIDENCE: f32 = 0.35;

/// 分块重叠比例 - 优化：避免文字被分块边界截断
const OVERLAP_RATIO: f32 = 0.25;

/// 可疑页兜底：非空白字符数低于该值视为「文本产量接近 0」。
pub const SUSPECT_TEXT_CHARS: usize = 24;

/// 可疑页兜底：320px 宽缩略图的深色像素占比达到该值视为「页面有墨迹内容」。
/// 实测标定（与应用视觉体检同口径，亮度 < 95 记墨迹）：
/// 纯空白页 0.0000、仅红章页 0.0000；证书/侧转/彩色封面/密集页 0.0004~0.0065。
/// 真实旧库 97 个空文本页中仅 8 页达到 0.00025（含证书 id=172 p662、侧转 id=193 p30，
/// 其余 6 页为 id=129 的异常暗块），不会把空白页批量拖进多轮重识别。
pub const SUSPECT_MIN_INK_RATIO: f32 = 0.00025;

/// 可疑页高分辨率重试的最低目标尺寸（当前渲染尺寸的 2 倍，封顶 3000）。
const HIGH_RES_RETRY_MIN: u32 = 2400;
const HIGH_RES_RETRY_MAX: u32 = 3000;

/// OCR 有效文本评分：非空白字符数（用于在方向/分辨率候选中择优）。
pub fn ocr_text_score(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// 把页面缩到 320px 宽后统计墨迹/红章像素占比。
///
/// 与 `PdfService::measure_page_visual` 保持一致的口径：
/// 红色优先计数；其余按亮度 < 95 记墨迹。纯白/浅色纸面与只有红章的页 ink=0，
/// 因此不会把空白页或仅印章页误判成「有内容却漏识」。
pub fn measure_page_visual(image: &DynamicImage) -> VisualSignal {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return VisualSignal::default();
    }
    let tw = 320u32.min(w).max(1);
    let th = ((h as f64 * tw as f64 / w as f64).round() as u32).max(1);
    let thumb = image.resize_exact(tw, th, imageops::FilterType::Triangle).to_rgb8();
    let total = (tw as usize * th as usize).max(1) as f32;
    let mut ink = 0usize;
    let mut red = 0usize;
    for px in thumb.pixels() {
        let r = px[0] as f32;
        let g = px[1] as f32;
        let b = px[2] as f32;
        let red_a = r > 140.0 && r > g * 1.35 && r > b * 1.35;
        let red_b = b > 140.0 && b > g * 1.35 && b > r * 1.35;
        if red_a || red_b {
            red += 1;
            continue;
        }
        let lum = 0.299 * r + 0.587 * g + 0.114 * b;
        if lum < 95.0 {
            ink += 1;
        }
    }
    VisualSignal {
        red_ratio: red as f32 / total,
        ink_ratio: ink as f32 / total,
    }
}

/// 是否属于「有图像内容但文本产量接近 0」的可疑页（需要方向检测/高分辨率重识别）。
pub fn is_suspect_page(text: &str, visual: VisualSignal) -> bool {
    ocr_text_score(text) < SUSPECT_TEXT_CHARS && visual.ink_ratio >= SUSPECT_MIN_INK_RATIO
}

/// 顺时针旋转图片；仅支持 0/90/180/270，其余按原图返回。
pub fn rotate_image_cw(image: &DynamicImage, degrees: u32) -> DynamicImage {
    match degrees % 360 {
        90 => image.rotate90(),
        180 => image.rotate180(),
        270 => image.rotate270(),
        _ => image.clone(),
    }
}

/// 将「顺时针旋转 deg 后的图」上的归一化区域坐标反变换回原页面方向。
///
/// 推导（旋转后坐标 x'/y' 为归一化值）：
/// - 90°： (x', y') = (1 - y, x)  → x = y', y = 1 - x'
/// - 180°：(x', y') = (1 - x, 1 - y) → x = 1 - x', y = 1 - y'
/// - 270°：(x', y') = (y, 1 - x) → x = 1 - y', y = x'
pub fn remap_regions_after_rotation(regions: &mut [RegionBox], degrees: u32) {
    let deg = degrees % 360;
    for r in regions.iter_mut() {
        let (x0, y0, x1, y1) = (r.x0, r.y0, r.x1, r.y1);
        let (nx0, ny0, nx1, ny1) = match deg {
            90 => (y0, 1.0 - x1, y1, 1.0 - x0),
            180 => (1.0 - x1, 1.0 - y1, 1.0 - x0, 1.0 - y0),
            270 => (1.0 - y1, x0, 1.0 - y0, x1),
            _ => (x0, y0, x1, y1),
        };
        r.x0 = nx0.clamp(0.0, 1.0);
        r.y0 = ny0.clamp(0.0, 1.0);
        r.x1 = nx1.clamp(0.0, 1.0);
        r.y1 = ny1.clamp(0.0, 1.0);
    }
}

/// 可疑页高分辨率重试的目标渲染尺寸（仅缩小/提升到 2400~3000）。
pub fn high_res_retry_dimension(current_dim: u32) -> u32 {
    current_dim
        .saturating_mul(2)
        .max(HIGH_RES_RETRY_MIN)
        .min(HIGH_RES_RETRY_MAX)
}

/// 图像质量分析结果
struct ImageQuality {
    contrast: f32,
    brightness: f32,
    is_clear: bool,
}

/// 分析图像质量
fn analyze_image_quality(image: &DynamicImage) -> ImageQuality {
    let gray = image.to_luma8();
    let (width, height) = gray.dimensions();

    // 采样分析（避免全图计算）
    let step = 10;
    let mut sum: f64 = 0.0;
    let mut sum_sq: f64 = 0.0;
    let mut count: u32 = 0;

    for y in (0..height).step_by(step) {
        for x in (0..width).step_by(step) {
            let pixel = gray.get_pixel(x, y)[0] as f64;
            sum += pixel;
            sum_sq += pixel * pixel;
            count += 1;
        }
    }

    let mean = sum / count as f64;
    let variance = (sum_sq / count as f64) - (mean * mean);
    let std_dev = variance.sqrt();

    ImageQuality {
        contrast: std_dev as f32,
        brightness: mean as f32,
        is_clear: std_dev > 40.0, // 标准差 > 40 认为清晰
    }
}

/// 预处理模式（T6：可配置预处理，设置键 `ocr_preprocess_mode`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PreprocessMode {
    /// 自动：按图像质量决定是否增强（默认，历史行为）
    Auto,
    /// 关闭：原图直出，完全跳过预处理
    Off,
    /// 强制：总是做轻度对比度增强（仍受 P0-7 动态范围保护）
    On,
}

impl Default for PreprocessMode {
    fn default() -> Self {
        PreprocessMode::Auto
    }
}

impl PreprocessMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreprocessMode::Auto => "auto",
            PreprocessMode::Off => "off",
            PreprocessMode::On => "on",
        }
    }

    /// 严格解析：非法值返回 None（设置层用它校验）
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(PreprocessMode::Auto),
            "off" => Some(PreprocessMode::Off),
            "on" => Some(PreprocessMode::On),
            _ => None,
        }
    }
}

/// 预处理图像以提高 OCR 识别正确率
/// 根据图像质量动态选择预处理方式
fn preprocess_image(image: &DynamicImage) -> DynamicImage {
    let quality = analyze_image_quality(image);

    // 清晰图像直接返回
    if quality.is_clear {
        debug!("图像质量良好，跳过预处理");
        return image.clone();
    }

    debug!("图像质量较差，应用轻度增强 (对比度={:.1}, 亮度={:.1})",
           quality.contrast, quality.brightness);

    // 低对比度：轻度对比度增强
    if quality.contrast < 40.0 {
        let gray = image.to_luma8();
        let enhanced = enhance_contrast(&gray);
        return DynamicImage::ImageLuma8(enhanced);
    }

    // 低光照：亮度调整
    if quality.brightness < 100.0 {
        return enhance_brightness(image, quality.brightness);
    }

    image.clone()
}

/// 亮度提升（把平均亮度拉到 128）
fn enhance_brightness(image: &DynamicImage, brightness: f32) -> DynamicImage {
    let rgb = image.to_rgb8();
    let factor = 128.0 / brightness.max(1.0) as f64;
    let enhanced: image::ImageBuffer<image::Rgb<u8>, Vec<u8>> =
        image::ImageBuffer::from_fn(rgb.width(), rgb.height(), |x, y| {
            let pixel = rgb.get_pixel(x, y);
            image::Rgb([
                ((pixel[0] as f64 * factor).min(255.0)) as u8,
                ((pixel[1] as f64 * factor).min(255.0)) as u8,
                ((pixel[2] as f64 * factor).min(255.0)) as u8,
            ])
        });
    DynamicImage::ImageRgb8(enhanced)
}

/// 按模式应用预处理（纯函数入口，便于单测；T6）
fn apply_preprocess(image: &DynamicImage, mode: PreprocessMode) -> DynamicImage {
    match mode {
        PreprocessMode::Off => {
            debug!("预处理已关闭 (off)，原图直出");
            image.clone()
        }
        PreprocessMode::Auto => preprocess_image(image),
        PreprocessMode::On => {
            let quality = analyze_image_quality(image);
            // 强制增强：先对比度（enhance_contrast 自带 P0-7 动态范围保护），偏暗再提亮
            let out = DynamicImage::ImageLuma8(enhance_contrast(&image.to_luma8()));
            if quality.brightness < 100.0 {
                enhance_brightness(&out, quality.brightness)
            } else {
                out
            }
        }
    }
}

/// 轻度对比度增强
fn enhance_contrast(image: &image::GrayImage) -> image::GrayImage {
    let (width, height) = image.dimensions();

    // 计算直方图
    let mut hist = [0u32; 256];
    for y in 0..height {
        for x in 0..width {
            let pixel = image.get_pixel(x, y)[0];
            hist[pixel as usize] += 1;
        }
    }

    // 简单的直方图拉伸
    let mut min_val = 0;
    let mut max_val = 255;
    for i in 0..256 {
        if hist[i] > height * width / 100 {
            min_val = i as u8;
            break;
        }
    }
    for i in (0..256).rev() {
        if hist[i] > height * width / 100 {
            max_val = i as u8;
            break;
        }
    }

    if max_val <= min_val {
        return image.clone();
    }

    // 动态范围过小时拉伸无意义且有害：大面积留白的扫描件上，1% 阈值可能选出
    // min=254/max=255 这类"伪范围"，1 级拉伸会把整页压成全黑，导致 OCR 输出为空（P0-7）
    if (max_val as u32) - (min_val as u32) < 16 {
        debug!(
            "对比度增强跳过: 动态范围过小 (min={}, max={})",
            min_val, max_val
        );
        return image.clone();
    }

    // 应用拉伸
    let mut result = image::GrayImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let pixel = image.get_pixel(x, y)[0];
            let new_val = if pixel < min_val {
                0
            } else if pixel > max_val {
                255
            } else {
                ((pixel - min_val) as f32 * 255.0 / (max_val - min_val) as f32) as u8
            };
            result.put_pixel(x, y, image::Luma([new_val]));
        }
    }

    result
}

pub struct OcrService {
    model_manager: Arc<ModelManager>,
    ocr: Option<OAROCR>,
    preprocess_mode: PreprocessMode,
    /// 当前启用的模型（None = 已禁用，OCR 不可用；默认 Mobile）
    active_model: Option<ModelType>,
}

/// 计算分块布局：返回 (x0, y0, x1, y1) 列表，**完整覆盖** [0,sw)×[0,sh)。
///
/// 两处根因修复：
/// 1. **只做纵向全宽横带切分（x 恒为 [0,sw)）**：2D 方块分块会把超过分块宽度的
///    横向文本行拦腰裁剪（dim=2000 时 A4 标题行 ~1225px > 1200px tile，
///    `NewTokenBeta` 被切成 `NewTokenBe` —— 历史 Q-2 的真实根因）。改为横带后
///    文本行只可能被上下边界截断，而行高 ≪ 重叠带宽（300px），任何行都完整落在
///    至少一个横带内。
/// 2. **数量向上取整改良**：旧 floor 公式 `((size-tile)/step + 1)` 会把右/下侧
///    不足一个 step 的条带整块丢掉（1414×2000 旧版只覆盖左上 1200×1200）。
fn compute_tiles(sw: u32, sh: u32, tile_size: u32, overlap: u32) -> Vec<(u32, u32, u32, u32)> {
    let step = tile_size.saturating_sub(overlap).max(1);
    let rows = if sh <= tile_size {
        1
    } else {
        (sh - tile_size).div_ceil(step) + 1
    };

    let mut tiles = Vec::new();
    for row in 0..rows {
        // 末带贴边：y0 封顶在 sh - tile（row>0 时 sh>tile 保证不下溢）
        let y0 = if row == 0 { 0 } else { (row * step).min(sh - tile_size) };
        let y1 = (y0 + tile_size).min(sh);
        if y0 < y1 {
            tiles.push((0, y0, sw, y1));
        }
    }
    tiles
}

/// 对单个分块做尺寸封顶：只在长边超过 `max_dimension` 时缩小。
///
/// 返回 `(处理后的分块, 原分块像素 → 处理后像素的坐标比例)`。
/// 关键：缩放发生在**分块之后**，不再先把整页压到 max_dimension 再分块
/// （否则 1414×2000 + max_dimension=1000 会被压成 707×1000，永远只有 1 块）。
fn fit_tile_to_max_dimension(tile: &DynamicImage, max_dimension: u32) -> (DynamicImage, f32) {
    let (w, h) = tile.dimensions();
    let limit = max_dimension.max(1);
    if w <= limit && h <= limit {
        return (tile.clone(), 1.0);
    }
    let scale = limit as f64 / w.max(h) as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    let resized = tile.resize_exact(nw, nh, imageops::FilterType::Lanczos3);
    let coord_scale = w as f32 / nw as f32;
    (resized, coord_scale)
}

/// 带整页坐标的识别区域（分块 OCR 结果合并用）
#[derive(Debug, Clone, PartialEq)]
struct OcrRegion {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    text: String,
    conf: f32,
}

/// 一次整页识别的结果。
///
/// `low_conf_dropped` 记录本次因置信度 < `MIN_CONFIDENCE` 而未收录的行数：
/// 这些文字既不进搜索结果、也不参与高亮，历史实现完全静默；上层据此在日志
/// 与界面上提示「本页可能有文字未被收录」，而不是让用户以为 PDF 里没有这些字。
#[derive(Debug, Clone)]
pub struct OcrOutcome {
    pub text: String,
    pub regions: Vec<RegionBox>,
    pub low_conf_dropped: usize,
}

/// 单条识别区域被丢弃的原因（用于统计，不参与文本生成）
#[derive(Debug, Clone, Copy)]
enum RegionDrop {
    /// 置信度低于阈值
    LowConfidence,
    /// 没有可用包围盒（坐标无法归一化）
    NoBoundingBox,
}

/// 识别区域的持久化形态（搜索预览高亮，2026-09-28）。
///
/// 坐标为 **0~1 归一化**（÷ 处理图像宽高）：OCR 渲染尺寸（默认 1000）与
/// 预览渲染尺寸（2000）不同，归一化后与渲染/缩放/适应窗口全部解耦，
/// 前端直接按百分比定位。
/// `text` 为 OCR **原始输出**（未 postprocess）；查询侧按整页语言检测
/// 逐区域跑同一后处理再匹配（见 `search_service::match_page_regions`）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RegionBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub text: String,
}

impl OcrRegion {
    fn area(&self) -> f32 {
        ((self.x1 - self.x0).max(0.0)) * ((self.y1 - self.y0).max(0.0))
    }

    /// 转为归一化持久化形态（像素坐标 ÷ 处理图像宽高，钳位到 [0,1]）
    fn to_region_box(&self, width: u32, height: u32) -> RegionBox {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        RegionBox {
            x0: (self.x0 / w).clamp(0.0, 1.0),
            y0: (self.y0 / h).clamp(0.0, 1.0),
            x1: (self.x1 / w).clamp(0.0, 1.0),
            y1: (self.y1 / h).clamp(0.0, 1.0),
            text: self.text.clone(),
        }
    }

    /// 从识别区域构造：置信度 < MIN_CONFIDENCE 丢弃；分块局部坐标换算为整页坐标
    fn from_text_region(
        region: &TextRegion,
        origin_x: f32,
        origin_y: f32,
        scale: f32,
    ) -> Result<Self, RegionDrop> {
        let (text, conf) = region
            .text_with_confidence()
            .ok_or(RegionDrop::NoBoundingBox)?;
        if conf < MIN_CONFIDENCE {
            debug!("过滤低置信度文本: {} (置信度: {:.2})", text, conf);
            return Err(RegionDrop::LowConfidence);
        }
        let pts = &region.bounding_box.points;
        if pts.is_empty() {
            return Err(RegionDrop::NoBoundingBox);
        }
        let min_x = pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let max_x = pts.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let min_y = pts.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        let max_y = pts.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);

        Ok(Self {
            x0: origin_x + min_x * scale,
            y0: origin_y + min_y * scale,
            x1: origin_x + max_x * scale,
            y1: origin_y + max_y * scale,
            text: text.to_string(),
            conf,
        })
    }
}

/// 两区域是否为「同一条被相邻横带重复识别」：交叠面积 / 较小面积 ≥ 0.5
fn is_duplicate_region(a: &OcrRegion, b: &OcrRegion) -> bool {
    let ix = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let iy = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    let inter = ix * iy;
    if inter <= 0.0 {
        return false;
    }
    let min_area = a.area().min(b.area());
    min_area > 0.0 && inter / min_area >= 0.5
}

/// 合并分块识别结果：按阅读顺序排序 + 去除相邻横带的重复行。
///
/// 重复时**保留包围盒更大的那份**：被横带边界裁掉一半的行识别结果框更小，
/// 完整识别的框覆盖整行——按面积取大即可保证「完整版胜出」。
fn merge_regions(mut regions: Vec<OcrRegion>) -> Vec<OcrRegion> {
    // 阅读顺序：行带（y0 归到 16px 带）优先，同行按 x
    regions.sort_by(|a, b| {
        let band_a = (a.y0 / 16.0).round() as i64;
        let band_b = (b.y0 / 16.0).round() as i64;
        band_a
            .cmp(&band_b)
            .then_with(|| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut kept: Vec<OcrRegion> = Vec::new();
    for region in regions {
        let dup_idx = kept.iter().position(|k| is_duplicate_region(k, &region));
        match dup_idx {
            Some(i) => {
                // 完整（更大包围盒）的识别胜出
                if region.area() > kept[i].area() {
                    kept[i] = region;
                }
            }
            None => kept.push(region),
        }
    }
    kept
}

/// 从一批 predict 结果收集整页坐标区域（origin = 分块在整页中的偏移）
///
/// 返回 (区域列表, 因置信度过低被丢弃的行数)
fn collect_regions(
    results: &[OAROCRResult],
    origin_x: f32,
    origin_y: f32,
    scale: f32,
) -> (Vec<OcrRegion>, usize) {
    let mut kept = Vec::new();
    let mut low_conf_dropped = 0usize;
    for region in results.iter().flat_map(|r| r.text_regions.iter()) {
        match OcrRegion::from_text_region(region, origin_x, origin_y, scale) {
            Ok(r) => kept.push(r),
            Err(RegionDrop::LowConfidence) => low_conf_dropped += 1,
            Err(RegionDrop::NoBoundingBox) => {}
        }
    }
    (kept, low_conf_dropped)
}

impl OcrService {
    /// 创建 OCR 服务（延迟加载模型）
    /// 使用 PP-OCRv5 Mobile 模型：速度快、内存约 300MB
    ///
    /// `models_dir` 直接传模型目录本身（固定为安装目录下的 `models/`），
    /// 不再由数据目录推导 —— 选数据目录只搬 PDF 库，模型留在安装目录。
    pub fn new(models_dir: &Path) -> Result<Self, OcrError> {
        info!("初始化 OCR 服务, models_dir={:?}", models_dir);

        let models_dir = models_dir.to_path_buf();

        // 确保模型目录存在
        if !models_dir.exists() {
            if let Err(_e) = std::fs::create_dir_all(&models_dir) {
                warn!("创建模型目录失败: {:?}", models_dir);
            }
        }

        let model_manager = Arc::new(ModelManager::new(models_dir));

        info!("OCR 服务初始化成功（模型延迟加载，使用 PP-OCRv5 Mobile 模型）");

        Ok(Self {
            model_manager,
            ocr: None,
            preprocess_mode: PreprocessMode::default(),
            active_model: Some(ModelType::Mobile),
        })
    }

    /// 当前启用的模型（None = 已禁用）
    pub fn active_model(&self) -> Option<ModelType> {
        self.active_model
    }

    /// 启用/禁用（切换）当前识别模型。
    ///
    /// 切换会卸载已加载的模型，下次识别时按新模型重新加载；
    /// 调用方负责把选择持久化到 settings（`ocr_active_model`）。
    pub fn set_active_model(&mut self, model: Option<ModelType>) {
        if self.active_model == model {
            return;
        }
        info!("切换启用模型: {:?} -> {:?}", self.active_model, model);
        self.active_model = model;
        // 卸载旧模型，保证下次 recognize 加载的是新模型
        self.unload_ocr();
    }

    /// 设置预处理模式（T6 可配置预处理）
    pub fn set_preprocess_mode(&mut self, mode: PreprocessMode) {
        if self.preprocess_mode != mode {
            info!("OCR 预处理模式: {} -> {}", self.preprocess_mode.as_str(), mode.as_str());
            self.preprocess_mode = mode;
        }
    }

    /// 当前预处理模式
    pub fn preprocess_mode(&self) -> PreprocessMode {
        self.preprocess_mode
    }

    /// 获取 OCR 状态
    pub fn get_status(&self) -> OcrStatus {
        // 已禁用（active_model=None）→ 模型未就绪、OCR 不可用
        let status = match self.active_model {
            Some(t) => self.model_manager.check_models(t),
            None => crate::services::model_manager::ModelStatus {
                ready: false,
                missing_files: Vec::new(),
                models_dir: self.model_manager.models_dir().to_string_lossy().to_string(),
            },
        };

        OcrStatus {
            available: self.ocr.is_some(),
            models_ready: status.ready,
            missing_files: status.missing_files,
            models_dir: status.models_dir,
            active_model: self.active_model.map(|t| t.to_string()),
        }
    }

    /// 检查模型是否可用
    pub fn is_available(&self) -> bool {
        self.ocr.is_some()
    }

    /// 检查模型文件是否存在（按当前启用模型）
    pub fn check_models(&self) -> bool {
        match self.active_model {
            Some(t) => self.model_manager.check_models(t).ready,
            None => false,
        }
    }

    /// 初始化 OCR（加载当前启用的模型）
    pub fn init_ocr(&mut self) -> Result<(), OcrError> {
        if self.ocr.is_some() {
            debug!("OCR 模型已加载");
            return Ok(());
        }

        let active = self.active_model.ok_or_else(|| {
            OcrError::ModelsMissing("OCR 模型已被禁用，请先启用一个模型".to_string())
        })?;

        let status = self.model_manager.check_models(active);

        if !status.ready {
            return Err(OcrError::ModelsMissing(format!(
                "缺少模型文件: {:?}",
                status.missing_files
            )));
        }

        let models_dir = self.model_manager.models_dir();

        // 按启用模型解析文件清单：[det, rec, dict]（get_model_files 各类型均按此顺序）
        let files = ModelManager::get_model_files_static(active);
        if files.len() < 3 {
            return Err(OcrError::InitFailed(format!(
                "模型 {} 文件清单不完整",
                active
            )));
        }
        let det_path = models_dir.join(&files[0].name);
        let rec_path = models_dir.join(&files[1].name);
        let dict_path = models_dir.join(&files[2].name);

        info!("加载 OCR 模型 ({}): det={:?}, rec={:?}, dict={:?}",
            active, det_path, rec_path, dict_path);

        let ocr = OAROCRBuilder::new(&det_path, &rec_path, &dict_path)
            .region_batch_size(4)  // 限制识别器批处理大小，避免内存溢出
            .build()
            .map_err(|e| {
                error!("OCR 模型加载失败: {}", e);
                OcrError::InitFailed(format!("模型加载失败: {}", e))
            })?;

        self.ocr = Some(ocr);
        info!("OCR 模型加载成功");

        Ok(())
    }

    /// 执行 OCR 识别（使用默认尺寸限制）
    pub fn recognize(&mut self, image: &DynamicImage) -> Result<String, OcrError> {
        self.recognize_with_limit(image, DEFAULT_MAX_IMAGE_DIMENSION)
    }

    /// 执行 OCR 识别（指定最大尺寸限制）——只要文本
    ///
    /// 薄封装：文本结果与 `recognize_with_regions` 完全一致（搜索预览高亮
    /// 需要坐标时走 `recognize_with_regions`，本函数保持历史签名与输出不变）。
    pub fn recognize_with_limit(&mut self, image: &DynamicImage, max_dimension: u32) -> Result<String, OcrError> {
        self.recognize_with_regions(image, max_dimension).map(|o| o.text)
    }

    /// 执行 OCR 识别并返回归一化区域坐标（文本 + `RegionBox` 列表 + 丢弃统计）
    ///
    /// - 文本生成路径与历史行为**完全一致**（分块：merge_regions 后 join；
    ///   小图：predict 原序 join；两者均接 `optimize_by_language`）。
    /// - 区域坐标 ÷ 处理图像宽高 归一化到 [0,1]，供搜索预览高亮定位。
    /// - `low_conf_dropped` = 本次因置信度不足被丢弃的行数（历史实现静默丢弃）。
    pub fn recognize_with_regions(
        &mut self,
        image: &DynamicImage,
        max_dimension: u32,
    ) -> Result<OcrOutcome, OcrError> {
        // 如果模型未加载，尝试加载
        if self.ocr.is_none() {
            self.init_ocr()?;
        }

        let ocr = self.ocr.as_ref().ok_or_else(|| {
            OcrError::OcrFailed("OCR 模型未初始化".to_string())
        })?;

        debug!("开始 OCR 识别, 图像大小: {}x{}, 最大尺寸限制: {}", image.width(), image.height(), max_dimension);

        let (width, height) = image.dimensions();

        // 如果图像较大，使用分块处理以减少内存峰值
        if width > TILE_MAX_DIMENSION || height > TILE_MAX_DIMENSION {
            info!("图像较大，使用分块处理: {}x{}", width, height);
            return self.recognize_with_tiling(image, max_dimension);
        }

        // 小图像同样遵守 max_dimension 上限（仅缩小，不放大；旧实现忽略该参数）
        let (bounded, bound_scale) = fit_tile_to_max_dimension(image, max_dimension);
        let (width, height) = bounded.dimensions();
        if bound_scale > 1.0 {
            debug!("小图按 max_dimension 缩小: {}x{} -> {}x{}", image.width(), image.height(), width, height);
        }

        // 按配置应用预处理以提高识别正确率（T6：auto/off/on 三模式）
        let preprocessed = apply_preprocess(&bounded, self.preprocess_mode);
        debug!("图像预处理完成 (mode={})", self.preprocess_mode.as_str());

        // 小图像直接处理，带有内存不足重试
        let mut current_tile_size = width.max(height).max(1);
        let mut retry_count = 0;

        loop {
            // 如果需要缩小处理
            let process_image = if current_tile_size < width.max(height) {
                let scale = current_tile_size as f64 / width.max(height) as f64;
                let new_width = (width as f64 * scale) as u32;
                let new_height = (height as f64 * scale) as u32;
                info!("内存不足重试 #{}: 缩小图像 {}x{} -> {}x{}",
                    retry_count, width, height, new_width, new_height);
                preprocessed.resize(new_width, new_height, imageops::FilterType::Lanczos3)
            } else {
                preprocessed.clone()
            };

            let rgb_image = process_image.to_rgb8();
            debug!("图像尺寸: {}x{}", rgb_image.width(), rgb_image.height());
            // 归一化除数 = 实际送入模型的图像尺寸（内存降级缩放后仍正确）
            let (norm_w, norm_h) = (rgb_image.width(), rgb_image.height());

            match ocr.predict(vec![rgb_image]) {
                Ok(results) => {
                    // 文本：保持历史行为（predict 原序、同置信度过滤、join "\n"）
                    let mut low_conf_dropped = 0usize;
                    let raw_text = results
                        .first()
                        .map(|r| {
                            r.text_regions
                                .iter()
                                .filter_map(|region| region.text_with_confidence())
                                .filter_map(|(t, conf)| {
                                    if conf >= MIN_CONFIDENCE {
                                        Some(t)
                                    } else {
                                        low_conf_dropped += 1;
                                        debug!("过滤低置信度文本: {} (置信度: {:.2})", t, conf);
                                        None
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();

                    // 区域：与文本同序收集（单 predict 即整页，无重叠去重需求）
                    let mut boxes: Vec<RegionBox> = Vec::new();
                    for region in results.iter().flat_map(|r| r.text_regions.iter()) {
                        match OcrRegion::from_text_region(region, 0.0, 0.0, 1.0) {
                            Ok(r) => boxes.push(r.to_region_box(norm_w, norm_h)),
                            // 与文本路径同一条置信度规则，不重复计数（上面已按行统计）
                            Err(RegionDrop::LowConfidence) | Err(RegionDrop::NoBoundingBox) => {}
                        }
                    }

                    // 应用后处理
                    let text = if !raw_text.is_empty() {
                        let lang = detect_text_language(&raw_text);
                        optimize_by_language(&raw_text, lang)
                    } else {
                        raw_text
                    };

                    if low_conf_dropped > 0 {
                        warn!(
                            "OCR 有 {} 行因置信度低于 {:.2} 未收录（这些文字不会出现在搜索结果中）",
                            low_conf_dropped, MIN_CONFIDENCE
                        );
                    }
                    info!("OCR 识别完成: {} 字符, {} 区域", text.len(), boxes.len());
                    return Ok(OcrOutcome { text, regions: boxes, low_conf_dropped });
                }
                Err(e) => {
                    let error_str = e.to_string();
                    // 检查是否是内存分配错误
                    if error_str.contains("allocate") || error_str.contains("memory") || error_str.contains("Failed to allocate") {
                        warn!("OCR 内存分配失败: {}", e);
                        retry_count += 1;

                        if retry_count >= MAX_MEMORY_RETRIES || current_tile_size <= MIN_TILE_DIMENSION {
                            error!("OCR 识别失败: 达到最大重试次数或最小尺寸");
                            return Err(OcrError::OcrFailed(format!("内存不足，无法完成识别: {}", e)));
                        }

                        // 缩小尺寸重试
                        current_tile_size = (current_tile_size * 3 / 4).max(MIN_TILE_DIMENSION);
                        info!("重试 OCR，减小处理尺寸至: {}", current_tile_size);
                        continue;
                    } else {
                        error!("OCR 识别失败: {}", e);
                        return Err(OcrError::OcrFailed(format!("识别失败: {}", e)));
                    }
                }
            }
        }
    }

    /// 分块处理大图像（返回文本 + 归一化区域坐标）
    ///
    /// 关键修复（2026-12-30）：**先分块、再缩放**。
    /// - 旧实现先把整页缩到 max_dimension（默认 1000 → 约 707×1000），再按 1200 横带切，
    ///   结果永远只有 1 块，等于整页低分辨率识别；
    /// - 新实现在原始渲染尺寸上切全宽横带（保留 m14 的覆盖/重叠/去重口径），
    ///   只对单个分块按 max_dimension 做上限缩放；1414×2000 在 max_dimension=1000 时
    ///   会得到 2 块 1414×1200，再各自缩到 1000×849，细节明显多于 707×1000；
    /// - 坐标仍为整页归一化坐标：origin = 分块在原图的左上角，
    ///   coord_scale = 原分块像素 / 处理后分块像素。
    fn recognize_with_tiling(&mut self, image: &DynamicImage, max_dimension: u32)
        -> Result<OcrOutcome, OcrError>
    {
        let ocr = self.ocr.as_ref().ok_or_else(|| {
            OcrError::OcrFailed("OCR 模型未初始化".to_string())
        })?;

        let (width, height) = image.dimensions();
        let tile_size = TILE_MAX_DIMENSION;
        let overlap = (tile_size as f32 * OVERLAP_RATIO) as u32;
        // 先按原始尺寸计算分块，绝不先缩整页
        let tiles = compute_tiles(width, height, tile_size, overlap);

        info!(
            "分块处理(先分块再缩放): {}x{} 图像分为 {} 块 (tile={}, 重叠 {}px, max_dim={})",
            width, height, tiles.len(), tile_size, overlap, max_dimension
        );

        let mut regions: Vec<OcrRegion> = Vec::new();
        // 各分块里因置信度过低被丢弃的行数（跨分块累加）
        let mut low_conf_dropped = 0usize;

        for (idx, &(x0, y0, x1, y1)) in tiles.iter().enumerate() {
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            debug!("处理分块 #{}: ({},{}) - ({},{})", idx, x0, y0, x1, y1);

            // 裁剪原始分辨率分块；只对分块做 max_dimension 上限缩放
            let tile = image.crop_imm(x0, y0, x1 - x0, y1 - y0);
            let (mut proc_tile, mut coord_scale) = fit_tile_to_max_dimension(&tile, max_dimension);
            let mut memory_retry_count = 0u32;

            // 带内存不足重试的识别
            loop {
                let rgb_tile = proc_tile.to_rgb8();

                match ocr.predict(vec![rgb_tile]) {
                    Ok(results) => {
                        let (mut kept, dropped) =
                            collect_regions(&results, x0 as f32, y0 as f32, coord_scale);
                        regions.append(&mut kept);
                        low_conf_dropped += dropped;
                        break;
                    }
                    Err(e) => {
                        let error_str = e.to_string();
                        let is_memory = error_str.contains("allocate")
                            || error_str.contains("memory")
                            || error_str.contains("Failed to allocate");
                        if !is_memory {
                            warn!("分块 #{} 识别失败: {}", idx, e);
                            break;
                        }
                        warn!("分块 #{} 内存分配失败: {}", idx, e);
                        memory_retry_count += 1;
                        if memory_retry_count >= MAX_MEMORY_RETRIES
                            || proc_tile.width().max(proc_tile.height()) <= MIN_TILE_DIMENSION
                        {
                            error!("分块处理达到最大重试次数或最小尺寸，跳过此分块");
                            break;
                        }

                        let retry_w = ((proc_tile.width() as f64 * 0.75) as u32).max(1);
                        let retry_h = ((proc_tile.height() as f64 * 0.75) as u32).max(1);
                        info!("重试分块 #{}，缩小至 {}x{}", idx, retry_w, retry_h);
                        proc_tile = proc_tile.resize_exact(
                            retry_w,
                            retry_h,
                            imageops::FilterType::Lanczos3,
                        );
                        // 局部坐标 → 原分块像素坐标（x1-x0 为原分块宽）
                        coord_scale = (x1 - x0) as f32 / retry_w.max(1) as f32;
                    }
                }
            }
        }

        // 合并分块结果（阅读顺序 + 重叠去重）并应用后处理
        let merged = merge_regions(regions);
        // 归一化区域（÷ 原始渲染尺寸），顺序 = merged 阅读顺序 = 文本顺序
        let boxes: Vec<RegionBox> = merged.iter().map(|r| r.to_region_box(width, height)).collect();
        let raw_text = merged
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let text = if !raw_text.is_empty() {
            let lang = detect_text_language(&raw_text);
            optimize_by_language(&raw_text, lang)
        } else {
            raw_text
        };

        if low_conf_dropped > 0 {
            warn!(
                "分块 OCR 有 {} 行因置信度低于 {:.2} 未收录（这些文字不会出现在搜索结果中）",
                low_conf_dropped, MIN_CONFIDENCE
            );
        }
        info!("分块 OCR 完成: {} 字符 ({} 个区域)", text.len(), merged.len());
        Ok(OcrOutcome { text, regions: boxes, low_conf_dropped })
    }

    /// 单张图识别 + 可疑页方向探测。
    ///
    /// 先按 0° 识别；若文本产量接近 0 且页面有墨迹（`is_suspect_page`），
    /// 再尝试顺时针 90°/180°/270°，取非空白字符数最多的结果，
    /// 并把区域坐标反变换回原页面方向。
    ///
    /// 返回 `(最佳结果, 采用的顺时针旋转角度, 是否建议高分辨率重试)`。
    /// 建议高分辨率重试 = 旋转后文本仍低于阈值，或方向探测确实纠正了侧转页。
    pub fn recognize_with_orientation_probe(
        &mut self,
        image: &DynamicImage,
        max_dimension: u32,
    ) -> Result<(OcrOutcome, u32, bool), OcrError> {
        let first = self.recognize_with_regions(image, max_dimension)?;
        let visual = measure_page_visual(image);
        if !is_suspect_page(&first.text, visual) {
            return Ok((first, 0, false));
        }

        let mut best = first;
        let mut best_deg = 0u32;
        let mut best_score = ocr_text_score(&best.text);

        for deg in [90u32, 180, 270] {
            let rotated = rotate_image_cw(image, deg);
            match self.recognize_with_regions(&rotated, max_dimension) {
                Ok(mut out) => {
                    remap_regions_after_rotation(&mut out.regions, deg);
                    let score = ocr_text_score(&out.text);
                    if score > best_score {
                        debug!(
                            "可疑页方向探测命中: deg={}, chars {} -> {}",
                            deg, best_score, score
                        );
                        best = out;
                        best_deg = deg;
                        best_score = score;
                    }
                }
                Err(e) => warn!("可疑页方向探测 OCR 失败: deg={}, {}", deg, e),
            }
        }

        let needs_high_res = is_suspect_page(&best.text, visual) || best_deg != 0;
        Ok((best, best_deg, needs_high_res))
    }

    /// 按指定顺时针角度旋转后识别（高分辨率重试用），区域坐标反变换回原页面方向。
    pub fn recognize_at_rotation(
        &mut self,
        image: &DynamicImage,
        max_dimension: u32,
        rotation_degrees: u32,
    ) -> Result<OcrOutcome, OcrError> {
        let deg = rotation_degrees % 360;
        if deg == 0 {
            return self.recognize_with_regions(image, max_dimension);
        }
        let rotated = rotate_image_cw(image, deg);
        let mut out = self.recognize_with_regions(&rotated, max_dimension)?;
        remap_regions_after_rotation(&mut out.regions, deg);
        Ok(out)
    }

    /// 获取模型管理器（用于下载等操作）
    pub fn model_manager(&self) -> Arc<ModelManager> {
        Arc::clone(&self.model_manager)
    }

    /// 释放 OCR 模型，释放内存
    ///
    /// 当内存紧张或不再需要 OCR 功能时调用此方法
    /// 下次使用时会自动重新加载模型
    pub fn unload_ocr(&mut self) {
        if self.ocr.take().is_some() {
            info!("OCR 模型已卸载，释放内存");
            // 强制触发内存回收
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 检查模型是否已加载
    pub fn is_model_loaded(&self) -> bool {
        self.ocr.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Luma, Rgb, RgbImage};

    // ===== 测试工具 =====

    fn gray(w: u32, h: u32, v: u8) -> image::GrayImage {
        image::ImageBuffer::from_pixel(w, h, Luma([v]))
    }

    /// 底色 base + 按索引改写部分像素的灰度图
    fn gray_mut(w: u32, h: u32, base: u8, paint: impl Fn(usize) -> Option<u8>) -> image::GrayImage {
        let mut raw = vec![base; (w * h) as usize];
        for (i, v) in raw.iter_mut().enumerate() {
            if let Some(nv) = paint(i) {
                *v = nv;
            }
        }
        image::GrayImage::from_raw(w, h, raw).unwrap()
    }

    fn mean_luma(img: &image::GrayImage) -> f64 {
        let raw = img.as_raw();
        raw.iter().map(|&p| p as f64).sum::<f64>() / raw.len() as f64
    }

    fn region(x0: f32, y0: f32, x1: f32, y1: f32, text: &str, conf: f32) -> OcrRegion {
        OcrRegion { x0, y0, x1, y1, text: text.to_string(), conf }
    }

    // ===== T5：分块几何（覆盖 bug + 行裁剪 bug 回归） =====

    /// 分块必须完整覆盖整页——旧 floor 公式在 1414×2000 下只覆盖左上 1200×1200
    #[test]
    fn test_compute_tiles_full_coverage() {
        let cases: [(u32, u32); 9] = [
            (1414, 2000), // dim=2000 的 A4：旧版只出 1 块，右 214px + 下 800px 丢失
            (999, 1400),  // dim=1400 的 A4：旧版下 200px 丢失
            (2500, 1600), // 旧版右 400px 丢失
            (3000, 4000), // 旧版末行下 100px 丢失
            (816, 1056),  // 样本页
            (1200, 1200), // 恰好一块
            (500, 500),   // 小于分块
            (1415, 2001), // 非对齐余量
            (2100, 2100), // 恰为 step 整数倍边界
        ];

        for (sw, sh) in cases {
            let tiles = compute_tiles(sw, sh, TILE_MAX_DIMENSION, (TILE_MAX_DIMENSION as f32 * OVERLAP_RATIO) as u32);
            assert!(!tiles.is_empty(), "{sw}x{sh} 应至少有 1 块");

            let mut covered = vec![false; (sw * sh) as usize];
            for &(x0, y0, x1, y1) in &tiles {
                assert!(x0 < x1 && y0 < y1, "{sw}x{sh} 出现空块 {:?}", (x0, y0, x1, y1));
                assert!(x1 <= sw && y1 <= sh, "{sw}x{sh} 块越界 {:?}", (x0, y0, x1, y1));
                assert!((y1 - y0) <= TILE_MAX_DIMENSION, "{sw}x{sh} 横带高度超过 TILE_MAX: {:?}", (x0, y0, x1, y1));
                for y in y0..y1 {
                    for x in x0..x1 {
                        covered[(y * sw + x) as usize] = true;
                    }
                }
            }
            assert!(covered.iter().all(|&c| c), "{sw}x{sh} 存在未覆盖像素, tiles={:?}", tiles);
        }
    }

    /// 文本行绝不能被左右裁剪：分块必须是全宽横带（Q-2 根因回归）
    #[test]
    fn test_compute_tiles_never_split_horizontally() {
        for (sw, sh) in [(1414u32, 2000u32), (1545, 1999), (3000, 4000), (816, 1056)] {
            let tiles = compute_tiles(sw, sh, TILE_MAX_DIMENSION, 300);
            for &(x0, _, x1, _) in &tiles {
                assert_eq!(x0, 0, "{sw}x{sh} 横带必须从 x=0 开始");
                assert_eq!(x1, sw, "{sw}x{sh} 横带必须覆盖全宽");
            }
        }
    }

    /// 行容纳性质：任何高度 ≤ overlap 的文本行都完整落在至少一个横带内
    /// （step = tile - overlap ⇒ 行顶距某带起点 < step，行底 < step + overlap ≤ tile）
    #[test]
    fn test_compute_tiles_line_containment() {
        let overlap = (TILE_MAX_DIMENSION as f32 * OVERLAP_RATIO) as u32; // 300
        for (sw, sh) in [(1545u32, 1999u32), (1414, 2000), (999, 1400), (3000, 4000)] {
            let tiles = compute_tiles(sw, sh, TILE_MAX_DIMENSION, overlap);
            for line_h in [40u32, 80, 160, overlap] {
                if line_h >= sh {
                    continue;
                }
                for line_top in (0..sh - line_h).step_by(37) {
                    let line_bottom = line_top + line_h;
                    let contained = tiles.iter().any(|&(_, y0, _, y1)| y0 <= line_top && line_bottom <= y1);
                    assert!(
                        contained,
                        "{sw}x{sh} 行 [{line_top},{line_bottom}) 未被任何横带完整包含, tiles={:?}",
                        tiles
                    );
                }
            }
        }
    }

    /// 相邻横带必须纵向重叠（防文字跨边界被截断）
    #[test]
    fn test_compute_tiles_overlap_between_adjacent() {
        let overlap = (TILE_MAX_DIMENSION as f32 * OVERLAP_RATIO) as u32;
        let tiles = compute_tiles(2500, 1600, TILE_MAX_DIMENSION, overlap);
        assert!(tiles.len() >= 2, "应产生多块: {:?}", tiles);

        for pair in tiles.windows(2) {
            let first = pair[0];
            let second = pair[1];
            assert_eq!(first.0, 0);
            assert!(second.1 < first.3, "相邻横带应纵向重叠: 上={:?} 下={:?}", first, second);
            assert!(first.3 - second.1 >= overlap, "重叠量应 ≥ overlap: 上={:?} 下={:?}", first, second);
        }
    }

    /// 小图不切块
    #[test]
    fn test_compute_tiles_small_image_single() {
        assert_eq!(compute_tiles(816, 1056, TILE_MAX_DIMENSION, 300).len(), 1);
        assert_eq!(compute_tiles(1200, 1200, TILE_MAX_DIMENSION, 300), vec![(0, 0, 1200, 1200)]);
    }

    // ===== T5：区域合并（阅读顺序 + 重叠去重） =====

    #[test]
    fn test_merge_regions_dedup_overlap_and_order() {
        let regions = vec![
            // 相邻分块把同一行识别了两次（整页坐标下高度重叠）
            region(100.0, 10.0, 600.0, 40.0, "同一行", 0.9),
            region(105.0, 12.0, 610.0, 42.0, "同一行", 0.8),
            // 不同行：保留
            region(100.0, 60.0, 500.0, 90.0, "第二行", 0.9),
            // 同行带靠右：保留（x 更大，不算重复）
            region(700.0, 11.0, 1100.0, 41.0, "同行右侧", 0.9),
        ];

        let merged = merge_regions(regions);
        let texts: Vec<&str> = merged.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts.len(), 3, "重叠的重复行应只保留一次: {:?}", texts);
        assert!(texts.contains(&"同一行") && texts.contains(&"第二行") && texts.contains(&"同行右侧"));

        // 阅读顺序：先按行带（y），同行按 x
        assert_eq!(merged[0].text, "同一行");
        assert_eq!(merged[1].text, "同行右侧");
        assert_eq!(merged[2].text, "第二行");
    }

    #[test]
    fn test_merge_regions_no_false_dedup() {
        // 上下相邻、无交叠的两行不得被误删
        let regions = vec![
            region(0.0, 0.0, 500.0, 30.0, "行一", 0.9),
            region(0.0, 35.0, 500.0, 65.0, "行二", 0.9),
        ];
        assert_eq!(merge_regions(regions).len(), 2);
    }

    /// Q-2 回归：被横带边界裁掉一部分的行 vs 完整识别 → 必须保留完整的那份
    #[test]
    fn test_merge_regions_prefers_larger_complete_box() {
        // partial 先进入阅读顺序（y0 更小），但包围盒小（被裁）
        let partial = region(50.0, 1160.0, 600.0, 1200.0, "新词贝塔NewTokenBe", 0.9);
        let full = region(95.0, 1165.0, 1330.0, 1232.0, "新词贝塔 NewTokenBeta", 0.95);

        let merged = merge_regions(vec![partial, full]);
        assert_eq!(merged.len(), 1, "同一行应去重: {:?}", merged);
        assert_eq!(merged[0].text, "新词贝塔 NewTokenBeta", "必须保留完整识别而非裁剪版");
        assert!(merged[0].text.ends_with("Beta"));
    }

    #[test]
    fn test_is_duplicate_region() {
        let a = region(0.0, 0.0, 100.0, 30.0, "a", 0.9);
        let dup = region(5.0, 2.0, 105.0, 32.0, "b", 0.9);
        let far = region(500.0, 0.0, 600.0, 30.0, "c", 0.9);
        let partial = region(60.0, 0.0, 160.0, 30.0, "d", 0.9); // 交叠 40/100 < 0.5

        assert!(is_duplicate_region(&a, &dup));
        assert!(!is_duplicate_region(&a, &far));
        assert!(!is_duplicate_region(&a, &partial));
    }

    #[test]
    fn test_from_text_region_confidence_and_offset() {
        use oar_ocr::processors::BoundingBox;

        let tr = TextRegion::with_recognition(
            BoundingBox::from_coords(10.0, 20.0, 110.0, 50.0),
            Some("识别行".into()),
            Some(0.92),
        );
        let r = OcrRegion::from_text_region(&tr, 900.0, 300.0, 1.0).expect("高置信度应保留");
        assert_eq!(r.text, "识别行");
        assert_eq!(r.x0, 910.0);
        assert_eq!(r.y0, 320.0);
        assert_eq!(r.x1, 1010.0);
        assert_eq!(r.y1, 350.0);
        assert_eq!(r.conf, 0.92);

        // 缩放分块（内存降级重试路径）：局部坐标乘 scale
        let r2 = OcrRegion::from_text_region(&tr, 0.0, 0.0, 1.333).expect("缩放路径应保留");
        assert!((r2.x1 - 110.0 * 1.333).abs() < 0.001);

        // 低置信度丢弃
        let low = TextRegion::with_recognition(
            BoundingBox::from_coords(0.0, 0.0, 10.0, 10.0),
            Some("噪声".into()),
            Some(MIN_CONFIDENCE - 0.1),
        );
        assert!(matches!(
            OcrRegion::from_text_region(&low, 0.0, 0.0, 1.0),
            Err(RegionDrop::LowConfidence)
        ));

        // 无文本/无置信度丢弃
        let none = TextRegion::with_recognition(
            BoundingBox::from_coords(0.0, 0.0, 10.0, 10.0),
            None,
            Some(0.9),
        );
        assert!(matches!(
            OcrRegion::from_text_region(&none, 0.0, 0.0, 1.0),
            Err(RegionDrop::NoBoundingBox)
        ));
    }

    // ===== T5：预处理 P0-7 回归 =====

    /// 大面积留白扫描件：直方图拉伸不得把整页压黑（P0-7 根因）
    #[test]
    fn test_enhance_contrast_p07_near_white_not_blackened() {
        // 30000×250 + 6000×254 + 4000×255 → min=250 max=255（范围 5 级 < 16）必须原样返回。
        // 若无动态范围保护（P0-7 旧码），250 会被拉到 0 → 整页压黑（均值会掉到 ~56）。
        let img = gray_mut(200, 200, 250, |i| {
            if i < 30_000 {
                None
            } else if i < 36_000 {
                Some(254)
            } else {
                Some(255)
            }
        });
        let before = mean_luma(&img);
        let out = enhance_contrast(&img);
        assert_eq!(out.as_raw(), img.as_raw(), "动态范围过小时应原样返回（P0-7 回归）");
        assert!(mean_luma(&out) >= before - 0.5);
        assert!(mean_luma(&out) > 200.0, "页面被压黑: mean={:.1}", mean_luma(&out));

        // 纯白页同样安全
        let white = gray(100, 100, 255);
        assert_eq!(enhance_contrast(&white).as_raw(), white.as_raw());
    }

    /// 正常动态范围必须真的被拉伸（保护不能误伤正常增强）
    #[test]
    fn test_enhance_contrast_stretches_normal_range() {
        let img = gray_mut(200, 200, 50, |i| if i % 2 == 0 { Some(200) } else { None });
        let out = enhance_contrast(&img);
        let raw = out.as_raw();
        assert!(raw.contains(&0), "低值应被拉到 0");
        assert!(raw.contains(&255), "高值应被拉到 255");
    }

    #[test]
    fn test_analyze_image_quality() {
        // 纯平图：不清晰
        let flat = gray(200, 200, 255);
        let q = analyze_image_quality(&DynamicImage::ImageLuma8(flat));
        assert!(!q.is_clear);
        assert!(q.contrast < 40.0);

        // 黑白棋盘：清晰
        let board = gray_mut(200, 200, 255, |i| {
            let x = (i % 200) as u32;
            let y = (i / 200) as u32;
            if ((x / 20) + (y / 20)) % 2 == 0 {
                Some(0)
            } else {
                None
            }
        });
        let q2 = analyze_image_quality(&DynamicImage::ImageLuma8(board));
        assert!(q2.is_clear, "对比度={:.1}", q2.contrast);
    }

    // ===== T6：可配置预处理 =====

    #[test]
    fn test_preprocess_mode_parse() {
        assert_eq!(PreprocessMode::parse("auto"), Some(PreprocessMode::Auto));
        assert_eq!(PreprocessMode::parse(" OFF "), Some(PreprocessMode::Off));
        assert_eq!(PreprocessMode::parse("On"), Some(PreprocessMode::On));
        assert_eq!(PreprocessMode::parse("yes"), None);
        assert_eq!(PreprocessMode::default(), PreprocessMode::Auto);
        // as_str ↔ parse 往返
        for m in [PreprocessMode::Auto, PreprocessMode::Off, PreprocessMode::On] {
            assert_eq!(PreprocessMode::parse(m.as_str()), Some(m));
        }
    }

    #[test]
    fn test_apply_preprocess_off_returns_original() {
        let img = gray_mut(120, 120, 100, |i| if i % 3 == 0 { Some(30) } else { None });
        let src = DynamicImage::ImageLuma8(img);
        let out = apply_preprocess(&src, PreprocessMode::Off);
        assert_eq!(out.to_luma8().as_raw(), src.to_luma8().as_raw(), "off 必须原图直出");
    }

    #[test]
    fn test_apply_preprocess_auto_keeps_clear_image() {
        // 黑白棋盘（is_clear）→ auto 不动
        let board = gray_mut(200, 200, 255, |i| {
            let x = (i % 200) as u32;
            let y = (i / 200) as u32;
            if ((x / 20) + (y / 20)) % 2 == 0 {
                Some(0)
            } else {
                None
            }
        });
        let src = DynamicImage::ImageLuma8(board);
        let out = apply_preprocess(&src, PreprocessMode::Auto);
        assert_eq!(out.to_luma8().as_raw(), src.to_luma8().as_raw());
    }

    #[test]
    fn test_apply_preprocess_auto_protects_near_white() {
        // P0-7 场景：近白低对比页走 auto 不得压黑
        let img = gray_mut(200, 200, 250, |i| {
            if i < 30_000 {
                None
            } else if i < 36_000 {
                Some(254)
            } else {
                Some(255)
            }
        });
        let src = DynamicImage::ImageLuma8(img);
        let out = apply_preprocess(&src, PreprocessMode::Auto);
        let mean = mean_luma(&out.to_luma8());
        assert!(mean > 200.0, "auto 模式下近白页被压黑: mean={:.1}", mean);
    }

    #[test]
    fn test_apply_preprocess_on_enhances_low_contrast() {
        // 强制模式：低对比灰图必须被增强（值域拉开）
        let img = gray_mut(200, 200, 100, |i| if i % 2 == 0 { Some(140) } else { None });
        let src = DynamicImage::ImageLuma8(img);
        let out = apply_preprocess(&src, PreprocessMode::On);
        let raw = out.to_luma8().into_raw();
        assert!(raw.contains(&0), "on 模式应把低值拉到 0");
        assert!(raw.contains(&255), "on 模式应把高值拉到 255");
    }

    // ===== 2026-12-30：先分块再缩放 / 可疑页兜底回归 =====

    /// 分块必须先于缩放：1414×2000 + max_dimension=1000 时先得到 2 个 1414×1200 横带，
    /// 再各自缩到 1000×849（不是把整页压成 707×1000 后只有 1 块）。
    #[test]
    fn test_tiling_splits_before_scaling() {
        let src = DynamicImage::ImageRgb8(RgbImage::new(1414, 2000));
        let overlap = (TILE_MAX_DIMENSION as f32 * OVERLAP_RATIO) as u32;
        let tiles = compute_tiles(1414, 2000, TILE_MAX_DIMENSION, overlap);
        assert_eq!(tiles.len(), 2, "1414×2000 应分为 2 个横带");

        for (x0, y0, x1, y1) in tiles {
            let tile = src.crop_imm(x0, y0, x1 - x0, y1 - y0);
            assert_eq!(tile.width(), 1414);
            let (proc_tile, coord_scale) = fit_tile_to_max_dimension(&tile, 1000);
            assert_eq!(proc_tile.width(), 1000, "分块宽度应封顶到 1000");
            assert!(proc_tile.height() <= 1000);
            assert!(
                (coord_scale - 1.414).abs() < 0.01,
                "坐标缩放比例应为 1414/1000，实际 {}",
                coord_scale
            );
        }

        // max_dimension=2000 时，1414×1200 分块不再缩放，保留原始细节
        let tile = src.crop_imm(0, 0, 1414, 1200);
        let (proc_tile, coord_scale) = fit_tile_to_max_dimension(&tile, 2000);
        assert_eq!((proc_tile.width(), proc_tile.height()), (1414, 1200));
        assert_eq!(coord_scale, 1.0);
    }

    /// 旋转后的归一化区域坐标必须能反变换回原页面方向（90/180/270）。
    #[test]
    fn test_remap_regions_after_rotation_roundtrip() {
        let original = RegionBox {
            x0: 0.1,
            y0: 0.2,
            x1: 0.3,
            y1: 0.4,
            text: "证书".to_string(),
        };
        for deg in [90u32, 180, 270] {
            // 正向旋转：原始框 → 旋转后图上的归一化框
            let rotated = match deg {
                90 => RegionBox {
                    x0: 1.0 - original.y1,
                    y0: original.x0,
                    x1: 1.0 - original.y0,
                    y1: original.x1,
                    text: original.text.clone(),
                },
                180 => RegionBox {
                    x0: 1.0 - original.x1,
                    y0: 1.0 - original.y1,
                    x1: 1.0 - original.x0,
                    y1: 1.0 - original.y0,
                    text: original.text.clone(),
                },
                _ => RegionBox {
                    x0: original.y0,
                    y0: 1.0 - original.x1,
                    x1: original.y1,
                    y1: 1.0 - original.x0,
                    text: original.text.clone(),
                },
            };
            let mut regions = vec![rotated];
            remap_regions_after_rotation(&mut regions, deg);
            let back = &regions[0];
            assert!((back.x0 - original.x0).abs() < 1e-5, "deg={} x0={}", deg, back.x0);
            assert!((back.y0 - original.y0).abs() < 1e-5, "deg={} y0={}", deg, back.y0);
            assert!((back.x1 - original.x1).abs() < 1e-5, "deg={} x1={}", deg, back.x1);
            assert!((back.y1 - original.y1).abs() < 1e-5, "deg={} y1={}", deg, back.y1);
        }
    }

    /// 可疑页判据：空白页与仅红章页不触发；有墨迹且文本近 0 才触发。
    #[test]
    fn test_suspect_page_detection() {
        let white = DynamicImage::ImageRgb8(RgbImage::from_pixel(320, 453, Rgb([255, 255, 255])));
        let v_white = measure_page_visual(&white);
        assert_eq!(v_white.ink_ratio, 0.0);
        assert!(!is_suspect_page("", v_white));

        let stamp = DynamicImage::ImageRgb8(RgbImage::from_pixel(320, 453, Rgb([200, 30, 30])));
        let v_stamp = measure_page_visual(&stamp);
        assert!(v_stamp.red_ratio > 0.9);
        assert_eq!(v_stamp.ink_ratio, 0.0, "纯红章不应计入墨迹");
        assert!(!is_suspect_page("", v_stamp), "仅红章页不触发高分辨率重识别");

        let mut content = RgbImage::from_pixel(320, 453, Rgb([255, 255, 255]));
        for y in 100..120 {
            for x in 100..120 {
                content.put_pixel(x, y, Rgb([20, 20, 20]));
            }
        }
        let v_content = measure_page_visual(&DynamicImage::ImageRgb8(content));
        assert!(
            v_content.ink_ratio >= SUSPECT_MIN_INK_RATIO,
            "20×20 黑块应被识别为有墨迹: {}",
            v_content.ink_ratio
        );
        assert!(is_suspect_page("", v_content));
        assert!(is_suspect_page("证书", v_content));
        assert!(!is_suspect_page(&"合同".repeat(20), v_content), "长文本正常页不触发");
    }

    #[test]
    fn test_ocr_text_score_ignores_whitespace() {
        assert_eq!(ocr_text_score("  a b\n c\t"), 3);
        assert_eq!(ocr_text_score(""), 0);
    }

    #[test]
    fn test_high_res_retry_dimension_bounds() {
        assert_eq!(high_res_retry_dimension(500), 2400);
        assert_eq!(high_res_retry_dimension(1000), 2400);
        assert_eq!(high_res_retry_dimension(2000), 3000);
        assert_eq!(high_res_retry_dimension(3000), 3000);
    }

    // ===== 模型集成测试（默认忽略） =====

    /// 端到端模型测试：`PDF_MANAGER_TEST_DATA_DIR=<含 models/ 的目录> `
    /// `PDF_MANAGER_TEST_IMAGE=<图片>` 后运行：
    /// `cargo test --lib -- --ignored ocr_model_integration`
    #[test]
    #[ignore = "需要本地模型与图片：PDF_MANAGER_TEST_DATA_DIR / PDF_MANAGER_TEST_IMAGE"]
    fn ocr_model_integration_recognize() {
        let data_dir = std::env::var("PDF_MANAGER_TEST_DATA_DIR")
            .expect("请设置 PDF_MANAGER_TEST_DATA_DIR（其下需有 models/）");
        let image_path = std::env::var("PDF_MANAGER_TEST_IMAGE")
            .expect("请设置 PDF_MANAGER_TEST_IMAGE（待识别图片路径）");

        let mut svc = OcrService::new(&Path::new(&data_dir).join("models"))
            .expect("OCR service init failed");
        svc.init_ocr().expect("模型加载失败");
        assert!(svc.is_available());

        let img = image::open(&image_path).expect("读取测试图片失败");
        let text = svc
            .recognize_with_limit(&img, 1000)
            .expect("OCR 识别失败");
        assert!(!text.trim().is_empty(), "OCR 输出不应为空");
    }
}