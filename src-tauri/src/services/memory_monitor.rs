use crate::services::model_manager::ModelType;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use sysinfo::System;
use tracing::{debug, info};

/// 内存安全阈值：保留 1GB 给系统
const MEMORY_SAFETY_THRESHOLD: u64 = 1024 * 1024 * 1024; // 1GB

/// 内存采样短缓存 TTL：OCR 每页会多次询问内存水位，
/// 每次都枚举全系统进程（System::new_all）会带来明显开销。
const MEMORY_CACHE_TTL: Duration = Duration::from_millis(500);

static MEMORY_CACHE: OnceLock<Mutex<Option<(Instant, MemoryInfo)>>> = OnceLock::new();

fn memory_cache() -> &'static Mutex<Option<(Instant, MemoryInfo)>> {
    MEMORY_CACHE.get_or_init(|| Mutex::new(None))
}

/// OCR 模型预估内存占用（字节）
/// 实际加载文件：pp-ocrv5_mobile_det/rec.onnx + ppocrv5_dict.txt
/// - Lite (PP-OCRv4 Mobile): ~200MB
/// - Mobile (PP-OCRv5 Mobile，默认): ~300MB
/// - Server (PP-OCRv5 Server): ~1.5GB
pub fn get_model_memory(model_type: &ModelType) -> u64 {
    match model_type {
        ModelType::Lite => 200 * 1024 * 1024,      // ~200MB
        ModelType::Mobile => 300 * 1024 * 1024,    // ~300MB
        ModelType::Server => 1500 * 1024 * 1024,   // ~1.5GB
    }
}

/// 内存信息
#[derive(Debug, Clone, serde::Serialize)]
pub struct MemoryInfo {
    /// 总内存（字节）
    pub total: u64,
    /// 可用内存（字节）
    pub available: u64,
    /// 已使用百分比
    pub used_percent: f32,
}

/// 获取系统内存信息（500ms 短缓存）
///
/// 仅刷新内存指标，不做进程枚举；调用方可能在 OCR 每页反复询问，
/// 500ms 的陈旧度对“低内存”判定完全可接受。
pub fn get_system_memory_info() -> MemoryInfo {
    let cache = memory_cache();
    if let Ok(guard) = cache.lock() {
        if let Some((sampled_at, cached)) = guard.as_ref() {
            if sampled_at.elapsed() < MEMORY_CACHE_TTL {
                return cached.clone();
            }
        }
    }

    let mut sys = System::new();
    sys.refresh_memory();

    let total = sys.total_memory();
    let available = sys.available_memory();
    let used = total.saturating_sub(available);
    let used_percent = if total > 0 {
        (used as f64 / total as f64 * 100.0) as f32
    } else {
        0.0
    };

    debug!(
        "系统内存: 总计={:.2}GB, 可用={:.2}GB, 已用={:.1}%",
        total as f64 / 1024.0 / 1024.0 / 1024.0,
        available as f64 / 1024.0 / 1024.0 / 1024.0,
        used_percent
    );

    let info = MemoryInfo {
        total,
        available,
        used_percent,
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), info.clone()));
    }
    info
}

/// 估算单页处理所需内存（字节）
///
/// 计算公式：
/// - PDF 渲染: max_dimension² × 4 bytes (RGBA)
/// - OCR 处理: max_dimension² × 3 bytes (RGB)
/// - 预留 50% buffer
pub fn estimate_page_memory(max_dimension: u32) -> u64 {
    let pixels = max_dimension as u64 * max_dimension as u64;

    // PDF 渲染 (RGBA)
    let render_memory = pixels * 4;

    // OCR 处理 (RGB)
    let ocr_memory = pixels * 3;

    // 总计 + 50% buffer
    let total = (render_memory + ocr_memory) * 3 / 2;

    debug!(
        "估算单页内存: dimension={}, pixels={}, render={}MB, ocr={}MB, total={}MB",
        max_dimension,
        pixels,
        render_memory / 1024 / 1024,
        ocr_memory / 1024 / 1024,
        total / 1024 / 1024
    );

    total
}

/// 估算整个任务所需内存（字节）
///
/// 包括：
/// - OCR 模型内存
/// - 图像处理内存（峰值约 2-3 页）
pub fn estimate_task_memory(
    page_count: u32,
    max_dimension: u32,
    model_type: &ModelType,
) -> u64 {
    let per_page = estimate_page_memory(max_dimension);
    let model_memory = get_model_memory(model_type);

    // 图像内存峰值：假设同时持有 2 个页面的图像
    let peak_pages = 2.min(page_count as usize);
    let image_memory = per_page * peak_pages as u64;

    // 总内存 = OCR 模型内存 + 图像内存
    let total = model_memory + image_memory;

    info!(
        "估算任务内存: pages={}, peak_pages={}, per_page={}MB, image={}MB, model={}MB, total={}MB",
        page_count,
        peak_pages,
        per_page / 1024 / 1024,
        image_memory / 1024 / 1024,
        model_memory / 1024 / 1024,
        total / 1024 / 1024
    );

    total
}

/// 检查是否可以启动新任务
pub fn can_start_task(required_memory: u64) -> bool {
    let mem_info = get_system_memory_info();

    // 检查可用内存是否足够（保留安全阈值）
    let safe_available = mem_info.available.saturating_sub(MEMORY_SAFETY_THRESHOLD);
    let can_start = safe_available >= required_memory;

    if can_start {
        info!(
            "可以启动任务: 需要={}MB, 安全可用={}MB",
            required_memory / 1024 / 1024,
            safe_available / 1024 / 1024
        );
    } else {
        info!(
            "内存不足，无法启动任务: 需要={}MB, 安全可用={}MB",
            required_memory / 1024 / 1024,
            safe_available / 1024 / 1024
        );
    }

    can_start
}

/// 检查系统是否处于低内存状态
pub fn is_low_memory() -> bool {
    let mem_info = get_system_memory_info();
    mem_info.available < MEMORY_SAFETY_THRESHOLD * 2 // 低于 2GB 可用内存视为低内存
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_system_memory_info() {
        let info = get_system_memory_info();
        assert!(info.total > 0);
        assert!(info.available > 0);
        assert!(info.used_percent >= 0.0 && info.used_percent <= 100.0);
    }

    #[test]
    fn test_estimate_page_memory() {
        // 500x500 图像：(500²×4 + 500²×3) × 1.5 = 2.625MB
        let mem = estimate_page_memory(500);
        assert!(mem > 2_000_000 && mem < 3_500_000, "500x500 => {}", mem);

        // 2000x2000 图像：(2000²×4 + 2000²×3) × 1.5 = 42MB
        let mem = estimate_page_memory(2000);
        assert!(mem > 40_000_000 && mem < 45_000_000, "2000x2000 => {}", mem);
    }

    #[test]
    fn test_estimate_task_memory() {
        let mem = estimate_task_memory(10, 2000, &ModelType::Mobile);
        // 应该至少包含模型内存 (300MB)
        assert!(mem >= 300 * 1024 * 1024);
    }

    #[test]
    fn test_estimate_task_memory_follows_selected_pages() {
        let model_only = get_model_memory(&ModelType::Mobile);
        let one = estimate_task_memory(1, 2000, &ModelType::Mobile);
        let two = estimate_task_memory(2, 2000, &ModelType::Mobile);
        let full = estimate_task_memory(500, 2000, &ModelType::Mobile);
        assert_eq!(estimate_task_memory(0, 2000, &ModelType::Mobile), model_only);
        assert_eq!(one, model_only + estimate_page_memory(2000));
        assert_eq!(
            two,
            model_only + estimate_page_memory(2000) * 2,
            "2 页文档的峰值按 2 页图像估算"
        );
        assert_eq!(full, two, "大文档估算不高于 2 页峰值，关键页模式无需按总页数放大");
    }

    #[test]
    fn test_can_start_task() {
        // 请求 1MB 内存应该总是可以
        assert!(can_start_task(1024 * 1024));
    }

    #[test]
    fn test_get_model_memory() {
        assert_eq!(get_model_memory(&ModelType::Lite), 200 * 1024 * 1024);
        assert_eq!(get_model_memory(&ModelType::Mobile), 300 * 1024 * 1024);
        assert_eq!(get_model_memory(&ModelType::Server), 1500 * 1024 * 1024);
    }
}
