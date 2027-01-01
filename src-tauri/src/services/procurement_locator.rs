//! 采购内容页定位与预算规划（探针驱动，不直接写库）。
//!
//! 流程（与 `docs/optimization/procurement-content-ocr-20270101.md` 对齐）：
//! 1. 扫描页逐页用“顶部条带 OCR 探针”读取页顶标题/表头；
//! 2. 命中采购锚点（`procurement_roles::detect_anchor`）即开启一个采购段；
//! 3. 段内后续页继续探针：遇到非采购一级标题/分隔页（`is_stop_boundary`）关闭段；
//! 4. 限额模式下，达到 `max_pages` 后停止探测与展开，剩余扫描页保持 pending_scan；
//! 5. 未定位到任何采购段时，不给 OCR 页，全部扫描页 pending_scan（由调用方提示全量/手动）。
//!
//! 探针 OCR 由调用方通过闭包提供，本模块可用假探针做纯逻辑单测。

use std::collections::{BTreeSet, HashMap, HashSet};

use image::{imageops, DynamicImage, GenericImageView, GrayImage};

use crate::models::ProcurementSegmentInfo;
use crate::services::procurement_roles::{
    anchor_line_is_heading, cjk_char_count, detect_anchor, first_content_line, is_stop_boundary,
    normalize_line, strip_repeated_header_lines, AnchorHit, ProcurementKind,
};

/// 扫描件首页固定 OCR 窗口：合同标的/产品清单常出现在 P1–P3。
pub const FRONT_WINDOW_PAGES: i32 = 3;
/// 采购模式默认每份最多 OCR 页数（用户已确认“限额优先”）。
pub const DEFAULT_PROCUREMENT_MAX_PAGES: u32 = 60;
/// 探针渲染长边（低分辨率，只读页顶标题/表头）。
pub const PROBE_RENDER_DIMENSION: u32 = 1200;
/// 探针裁剪比例：顶部 55%（覆盖页眉下方 20% 左右的标题与页中分隔页标题）。
pub const PROBE_TOP_RATIO: f32 = 0.55;
/// 探针 OCR 的最大尺寸上限（条带本身已较小，单次 predict 即可）。
pub const PROBE_OCR_MAX_DIM: u32 = 1000;

pub const REASON_PROCUREMENT: &str = "采购内容";
pub const REASON_SEGMENT_PREFIX: &str = "采购段:";
pub const REASON_ANCHOR_PREFIX: &str = "锚点:";
pub const REASON_FRONT_WINDOW: &str = "首页窗口";
pub const REASON_MANUAL: &str = "手动标记";
pub const REASON_SKIPPED: &str = "非采购页";
pub const REASON_PENDING: &str = "采购段待补扫";
/// 写在上一次限额停止页上的续跑标记。
pub const REASON_BUDGET_CAP: &str = "procurement_budget_cap";

/// 单页输入状态（由调用方从 DB/信号汇总）。
#[derive(Debug, Clone)]
pub struct ProcurementPageInput {
    pub page_number: i32,
    /// 是否为需要 OCR 的扫描页（无原生可用文本）。
    pub scanned: bool,
    /// 已有可搜索文本（原生或历史 OCR）。
    pub already_indexed: bool,
    /// 之前采购模式已判为非采购并跳过的页（续跑时不重探）。
    pub previously_skipped: bool,
    /// 用户手动标记的页（必须 OCR）。
    pub manual_key: bool,
    /// 上一轮写入的 key_reasons（用于识别限额续跑点与段类型）。
    pub existing_reasons: Vec<String>,
}

impl ProcurementPageInput {
    pub fn new(page_number: i32) -> Self {
        Self {
            page_number,
            scanned: false,
            already_indexed: false,
            previously_skipped: false,
            manual_key: false,
            existing_reasons: Vec::new(),
        }
    }

}

/// 一次条带探针的结果。
#[derive(Debug, Clone, Default)]
pub struct ProbeText {
    pub text: String,
    /// 探针为找到可读方向而顺时针旋转的角度（0/90/270）；整页 OCR 复用该角度。
    pub rotation: u32,
}

/// 采购定位输出（供 `apply_procurement_plan` 映射到 SelectionPlan）。
#[derive(Debug, Clone, Default)]
pub struct ProcurementPlan {
    pub located: bool,
    pub budget_limited: bool,
    pub max_pages: u32,
    pub segments: Vec<ProcurementSegmentInfo>,
    /// 本次实际要整页 OCR 的页（按优先级排序：首页窗口 → 报价表段 → 技术规范段 → 手动页）。
    pub ocr_pages: Vec<i32>,
    /// 已确认非采购、无需 OCR 的扫描页。
    pub skipped_pages: Vec<i32>,
    /// 限额/未定位留下的待补扫页。
    pub pending_pages: Vec<i32>,
    /// 页 → key_reasons（用于 UI 展示采购段/锚点/跳过原因）。
    pub page_reasons: HashMap<i32, Vec<String>>,
    /// 页 → 整页 OCR 应使用的旋转角（探针旋转结果）。
    pub page_rotations: HashMap<i32, u32>,
    /// 页 → 所属采购段类型（用于排序）。
    pub page_segment_kind: HashMap<i32, ProcurementKind>,
    /// 页 → coverage_note（采购段/首页窗口/手动/非采购页/待补扫说明）。
    pub page_notes: HashMap<i32, String>,
    pub front_pages: Vec<i32>,
    pub manual_pages: Vec<i32>,
    pub probed_pages: Vec<i32>,
}

#[derive(Debug, Clone)]
struct OpenSegment {
    start: i32,
    end: i32,
    kind: ProcurementKind,
    title: String,
}

impl OpenSegment {
    fn close(&mut self) {
        if self.end < self.start {
            self.end = self.start;
        }
    }
}

fn parse_existing_segment_context(reasons: &[String]) -> Option<(ProcurementKind, String)> {
    if !reasons.iter().any(|r| r == REASON_BUDGET_CAP) {
        return None;
    }
    let mut kind = ProcurementKind::Mixed;
    let mut title = "采购段（续）".to_string();
    for r in reasons {
        if let Some(rest) = r.strip_prefix(REASON_SEGMENT_PREFIX) {
            kind = ProcurementKind::parse(rest);
        } else if let Some(rest) = r.strip_prefix(REASON_ANCHOR_PREFIX) {
            if !rest.trim().is_empty() {
                title = rest.trim().to_string();
            }
        }
    }
    Some((kind, title))
}

fn make_segment_info(
    open: &OpenSegment,
    ocr_set: &BTreeSet<i32>,
) -> ProcurementSegmentInfo {
    let mut ocr_pages = 0i32;
    for p in open.start..=open.end {
        if ocr_set.contains(&p) {
            ocr_pages += 1;
        }
    }
    ProcurementSegmentInfo {
        start_page: open.start,
        end_page: open.end,
        kind: open.kind.as_str().to_string(),
        kind_label: open.kind.label().to_string(),
        anchor_title: open.title.clone(),
        ocr_pages,
    }
}

fn add_page_reason(map: &mut HashMap<i32, Vec<String>>, page: i32, reason: &str) {
    let entry = map.entry(page).or_default();
    if !entry.iter().any(|r| r == reason) {
        entry.push(reason.to_string());
    }
}

fn push_unique(v: &mut Vec<i32>, p: i32) {
    if !v.contains(&p) {
        v.push(p);
    }
}

/// 采购页定位主函数。
///
/// `probe` 接收页号，返回该页顶部条带（或分隔页整页）的 OCR 文本与旋转角。
pub fn plan_procurement_pages<F>(
    pages: &[ProcurementPageInput],
    page_count: i32,
    max_pages: u32,
    mut probe: F,
) -> Result<ProcurementPlan, String>
where
    F: FnMut(i32) -> Result<ProbeText, String>,
{
    let mut sorted: Vec<&ProcurementPageInput> = pages.iter().collect();
    sorted.sort_by_key(|p| p.page_number);

    let effective_max = if max_pages == 0 {
        usize::MAX
    } else {
        max_pages as usize
    };

    let mut plan = ProcurementPlan {
        max_pages,
        ..Default::default()
    };

    // 续跑：上一轮限额停在某一页时，从该页下一页继续同一采购段（不要求下一页重新命中锚点）。
    let mut open: Option<OpenSegment> = None;
    for p in &sorted {
        if let Some((kind, title)) = parse_existing_segment_context(&p.existing_reasons) {
            let next = p.page_number + 1;
            if next <= page_count {
                open = Some(OpenSegment {
                    start: next,
                    end: next - 1,
                    kind,
                    title,
                });
            }
            break;
        }
    }

    let mut ocr_set: BTreeSet<i32> = BTreeSet::new();
    let mut pending_set: BTreeSet<i32> = BTreeSet::new();
    let mut manual_set: BTreeSet<i32> = BTreeSet::new();
    let mut front_pages: Vec<i32> = Vec::new();
    let mut segments_raw: Vec<OpenSegment> = Vec::new();
    let mut repeated_headers: HashSet<String> = HashSet::new();
    let mut first_line_counts: HashMap<String, usize> = HashMap::new();
    let mut stop_probing = false;
    let mut budget_limited = false;

    for p in &sorted {
        let pn = p.page_number;
        if pn < 1 || pn > page_count {
            continue;
        }
        if !p.scanned || p.already_indexed || (p.previously_skipped && !p.manual_key) {
            continue;
        }
        if p.manual_key {
            manual_set.insert(pn);
            // 手动标记页必定 OCR；若之后落在采购段内，段标签会覆盖“手动标记”之外的描述。
            ocr_set.insert(pn);
            add_page_reason(&mut plan.page_reasons, pn, REASON_PROCUREMENT);
            add_page_reason(&mut plan.page_reasons, pn, REASON_MANUAL);
        }
        if stop_probing {
            pending_set.insert(pn);
            continue;
        }

        let in_front_window = pn <= FRONT_WINDOW_PAGES;

        // 探针：所有需要判定的扫描页都读顶部条带；首页窗口页也同样探测用于识别段起点。
        let probed = probe(pn)?;
        plan.probed_pages.push(pn);
        if probed.rotation != 0 {
            plan.page_rotations.insert(pn, probed.rotation);
        }

        // 页眉去重：先按已知重复页眉清理，再更新计数。
        let had_repeated = first_content_line(&probed.text)
            .map(|f| repeated_headers.contains(&f))
            .unwrap_or(false);
        let clean = if had_repeated {
            strip_repeated_header_lines(&probed.text, &repeated_headers)
        } else {
            probed.text.clone()
        };
        if let Some(first) = first_content_line(&probed.text) {
            let c = first_line_counts.entry(first.clone()).or_insert(0);
            *c += 1;
            if *c >= 2 {
                repeated_headers.insert(first);
            }
        }

        if in_front_window {
            if !front_pages.contains(&pn) {
                front_pages.push(pn);
            }
            ocr_set.insert(pn);
            add_page_reason(&mut plan.page_reasons, pn, REASON_PROCUREMENT);
            add_page_reason(&mut plan.page_reasons, pn, REASON_FRONT_WINDOW);
            let stop_at_front = is_stop_boundary(&clean, false);
            if stop_at_front {
                if let Some(mut seg) = open.take() {
                    seg.close();
                    segments_raw.push(seg);
                }
            } else if let Some(seg) = open.as_mut() {
                // 首页窗口内的续页同样属于当前采购段
                seg.end = pn;
                plan.page_segment_kind.insert(pn, seg.kind);
                add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_SEGMENT_PREFIX, seg.kind.label()));
                add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_ANCHOR_PREFIX, seg.title));
            }
            if open.is_none() && !stop_at_front {
                if let Some(hit) = detect_anchor(&clean, false) {
                    open = Some(OpenSegment {
                        start: pn,
                        end: pn,
                        kind: hit.kind,
                        title: hit.title.clone(),
                    });
                    plan.page_segment_kind.insert(pn, hit.kind);
                    add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_SEGMENT_PREFIX, hit.kind.label()));
                    add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_ANCHOR_PREFIX, hit.title));
                }
            }
            if ocr_set.len() >= effective_max {
                budget_limited = true;
                stop_probing = true;
                if let Some(mut seg) = open.take() {
                    seg.close();
                    add_page_reason(&mut plan.page_reasons, pn, REASON_BUDGET_CAP);
                    segments_raw.push(seg);
                }
            }
            continue;
        }

        let mut included_now = false;
        let mut closed_segment: Option<OpenSegment> = None;
        let mut next_segment: Option<AnchorHit> = None;
        if let Some(seg) = open.as_mut() {
            if is_stop_boundary(&clean, false) {
                seg.close();
                closed_segment = Some(seg.clone());
            } else {
                // 段内遇到另一类采购内容的真实标题（如报价表之后进入技术规范书）：切段。
                let new_heading = detect_anchor(&clean, false)
                    .filter(|h| h.kind != seg.kind && anchor_line_is_heading(&clean, h));
                if let Some(hit) = new_heading {
                    seg.close();
                    closed_segment = Some(seg.clone());
                    next_segment = Some(hit);
                } else {
                    // 段内续页：包含进采购段
                    seg.end = pn;
                    ocr_set.insert(pn);
                    plan.page_segment_kind.insert(pn, seg.kind);
                    add_page_reason(&mut plan.page_reasons, pn, REASON_PROCUREMENT);
                    add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_SEGMENT_PREFIX, seg.kind.label()));
                    add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_ANCHOR_PREFIX, seg.title));
                    included_now = true;
                }
            }
        }
        if let Some(seg) = closed_segment {
            segments_raw.push(seg);
            open = None;
        }
        if let Some(hit) = next_segment {
            let seg = OpenSegment {
                start: pn,
                end: pn,
                kind: hit.kind,
                title: hit.title.clone(),
            };
            plan.page_segment_kind.insert(pn, hit.kind);
            ocr_set.insert(pn);
            add_page_reason(&mut plan.page_reasons, pn, REASON_PROCUREMENT);
            add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_SEGMENT_PREFIX, hit.kind.label()));
            add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_ANCHOR_PREFIX, hit.title));
            open = Some(seg);
            included_now = true;
        }

        if open.is_none() && !included_now {
            // 不在采购段内：检查是否是新段起点；先做段界判断避免把非采购分隔页当锚点。
            if is_stop_boundary(&clean, false) {
                // 明确的非采购分隔页，跳过
            } else if let Some(hit) = detect_anchor(&clean, false) {
                let seg = OpenSegment {
                    start: pn,
                    end: pn,
                    kind: hit.kind,
                    title: hit.title.clone(),
                };
                plan.page_segment_kind.insert(pn, hit.kind);
                ocr_set.insert(pn);
                add_page_reason(&mut plan.page_reasons, pn, REASON_PROCUREMENT);
                add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_SEGMENT_PREFIX, hit.kind.label()));
                add_page_reason(&mut plan.page_reasons, pn, &format!("{}{}", REASON_ANCHOR_PREFIX, hit.title));
                open = Some(seg);
                included_now = true;
            }
        }

        if included_now && ocr_set.len() >= effective_max {
            budget_limited = true;
            stop_probing = true;
            if let Some(mut seg) = open.take() {
                seg.close();
                add_page_reason(&mut plan.page_reasons, pn, REASON_BUDGET_CAP);
                segments_raw.push(seg);
            }
        }
    }

    if let Some(mut seg) = open.take() {
        seg.close();
        segments_raw.push(seg);
    }

    plan.front_pages = front_pages.clone();
    plan.manual_pages = manual_set.iter().copied().collect();
    plan.budget_limited = budget_limited;

    // 汇总采购段（只保留实际包含 OCR 页的段）。
    for seg in &segments_raw {
        let info = make_segment_info(seg, &ocr_set);
        if info.ocr_pages > 0 {
            plan.segments.push(info);
        }
    }

    plan.located = !plan.segments.is_empty();

    if !plan.located {
        // 兜底：未定位到采购段 → 不给 OCR 页，全部扫描页保持待补扫（手动标记页除外）。
        plan.front_pages.clear();
        plan.ocr_pages.clear();
        plan.skipped_pages.clear();
        plan.pending_pages.clear();
        plan.segments.clear();
        for p in &sorted {
            let pn = p.page_number;
            if !p.scanned || p.already_indexed || (p.previously_skipped && !p.manual_key) {
                continue;
            }
            if manual_set.contains(&pn) {
                // 手动标记页仍然 OCR（明确的用户意图），放在 ocr_pages 中。
                plan.ocr_pages.push(pn);
                plan.page_reasons
                    .insert(pn, vec![REASON_MANUAL.to_string()]);
            } else {
                plan.pending_pages.push(pn);
                plan.page_reasons
                    .insert(pn, vec![REASON_PENDING.to_string()]);
            }
        }
        plan.pending_pages.sort_unstable();
        plan.ocr_pages.sort_unstable();
        plan.ocr_pages.dedup();
        for pn in &plan.pending_pages {
            plan.page_notes.insert(
                *pn,
                "未定位采购段，待补扫（可全量或手动选页）".to_string(),
            );
        }
        for pn in &plan.ocr_pages {
            plan.page_notes.insert(*pn, "手动标记页".to_string());
        }
        return Ok(plan);
    }

    // 定位成功：未进入 OCR 集合的扫描页区分 skipped / pending。
    for p in &sorted {
        let pn = p.page_number;
        if !p.scanned || p.already_indexed || p.previously_skipped {
            continue;
        }
        if ocr_set.contains(&pn) {
            continue;
        }
        if pending_set.contains(&pn) {
            plan.pending_pages.push(pn);
            plan.page_reasons
                .insert(pn, vec![REASON_PENDING.to_string()]);
        } else {
            plan.skipped_pages.push(pn);
            plan.page_reasons
                .insert(pn, vec![REASON_SKIPPED.to_string()]);
        }
    }
    plan.pending_pages.sort_unstable();
    plan.skipped_pages.sort_unstable();

    // OCR 执行顺序：首页窗口 → 报价/清单表段 → 技术规范段 → 手动页 → 其余。
    let mut ordered: Vec<i32> = Vec::new();
    for &pn in &plan.front_pages {
        if ocr_set.contains(&pn) {
            push_unique(&mut ordered, pn);
        }
    }
    for seg in &plan.segments {
        if seg.kind == ProcurementKind::QuoteTable.as_str() {
            for pn in seg.start_page..=seg.end_page {
                if ocr_set.contains(&pn) {
                    push_unique(&mut ordered, pn);
                }
            }
        }
    }
    for seg in &plan.segments {
        if seg.kind != ProcurementKind::QuoteTable.as_str() {
            for pn in seg.start_page..=seg.end_page {
                if ocr_set.contains(&pn) {
                    push_unique(&mut ordered, pn);
                }
            }
        }
    }
    for &pn in &plan.manual_pages {
        if ocr_set.contains(&pn) {
            push_unique(&mut ordered, pn);
        }
    }
    for &pn in &ocr_set {
        push_unique(&mut ordered, pn);
    }
    plan.ocr_pages = ordered;

    // coverage_note：采购段页写入“采购段:<锚点标题>”，其余按来源说明。
    for seg in &plan.segments {
        let title = seg.anchor_title.trim();
        let note = format!(
            "采购段:{}",
            if title.is_empty() { seg.kind_label.as_str() } else { title }
        );
        for pn in seg.start_page..=seg.end_page {
            if ocr_set.contains(&pn) {
                plan.page_notes.insert(pn, note.clone());
            }
        }
    }
    for pn in &plan.front_pages {
        if ocr_set.contains(pn) {
            plan.page_notes
                .entry(*pn)
                .or_insert_with(|| "首页窗口".to_string());
        }
    }
    for pn in &plan.manual_pages {
        if ocr_set.contains(pn) {
            plan.page_notes
                .entry(*pn)
                .or_insert_with(|| "手动标记页".to_string());
        }
    }
    for pn in &plan.pending_pages {
        plan.page_notes.insert(
            *pn,
            "受采购预算限制，待补扫（可一键继续）".to_string(),
        );
    }
    for pn in &plan.skipped_pages {
        plan.page_notes
            .insert(*pn, "非采购页（采购模式）".to_string());
    }

    Ok(plan)
}

/// 条带探针输入：对整页图先判断是否像侧转内容，再对 0°/90°/270° 的顶部条带 OCR，
/// 以“中文字符数优先、总字符数次之、同分保留 0°”选出可读方向。
///
/// 说明：旋转表格页在 0° 下常会识别出大量数字/乱码（字符数不少），
/// 不能按“字符数接近 0”触发方向探测；用中文有效字数选向对中文合同更稳。
pub fn probe_image_with_rotation(
    ocr_service: &mut crate::services::ocr_service::OcrService,
    image: &DynamicImage,
    suspect_rotation: bool,
) -> Result<ProbeText, String> {
    let mut degrees: Vec<u32> = if suspect_rotation {
        vec![0, 90, 270]
    } else {
        vec![0]
    };
    degrees.dedup();

    let mut best: Option<(usize, usize, ProbeText)> = None;
    for deg in degrees {
        let rotated = if deg == 0 {
            image.clone()
        } else {
            crate::services::ocr_service::rotate_image_cw(image, deg)
        };
        let (w, h) = rotated.dimensions();
        let crop_h = ((h as f32) * PROBE_TOP_RATIO).round().max(1.0) as u32;
        let crop_h = crop_h.clamp(1, h.max(1));
        let strip = rotated.crop_imm(0, 0, w.max(1), crop_h);
        let text = ocr_service
            .recognize_with_limit(&strip, PROBE_OCR_MAX_DIM)
            .map_err(|e| e.to_string())?;
        let cjk = cjk_char_count(&text);
        let total = crate::services::ocr_service::ocr_text_score(&text);
        let better = match &best {
            None => true,
            Some((best_cjk, best_total, _)) => cjk > *best_cjk || (cjk == *best_cjk && total > *best_total),
        };
        if better {
            best = Some((
                cjk,
                total,
                ProbeText {
                    text,
                    rotation: deg,
                },
            ));
        }
    }
    Ok(best
        .map(|(_, _, p)| p)
        .unwrap_or_else(|| ProbeText::default()))
}

/// 便宜的侧转内容初判：把缩略图二值化、抹掉长表格线后比较行/列投影方差。
/// 横向排版（正常）行投影起伏大；内容被侧转 90° 后变成列投影起伏大。
pub fn detect_rotation_suspect(image: &DynamicImage) -> bool {
    let gray: GrayImage = image.to_luma8();
    let (w, h) = gray.dimensions();
    if w < 40 || h < 40 {
        return false;
    }
    let tw: u32 = 300;
    let th: u32 = ((h as f64 * tw as f64 / w as f64).round() as u32).max(1);
    let small = imageops::resize(&gray, tw, th, imageops::FilterType::Triangle);
    let (sw, sh) = small.dimensions();
    let mut mask: Vec<u8> = vec![0u8; (sw as usize) * (sh as usize)];
    for y in 0..sh {
        for x in 0..sw {
            if small.get_pixel(x, y)[0] < 170 {
                mask[(y * sw + x) as usize] = 1;
            }
        }
    }

    // 抹掉长横线（表格横边框/下划线）
    let min_h_run = ((sw as f32 * 0.25).round() as usize).max(12);
    for y in 0..sh as usize {
        let row = &mut mask[y * sw as usize..(y + 1) * sw as usize];
        let mut run_start: Option<usize> = None;
        for x in 0..=sw as usize {
            let on = x < sw as usize && row[x] != 0;
            if on {
                if run_start.is_none() {
                    run_start = Some(x);
                }
            } else if let Some(s) = run_start.take() {
                if x - s >= min_h_run {
                    for v in &mut row[s..x] {
                        *v = 0;
                    }
                }
            }
        }
    }
    // 抹掉长竖线（表格竖边框）
    let min_v_run = ((sh as f32 * 0.25).round() as usize).max(12);
    for x in 0..sw as usize {
        let mut run_start: Option<usize> = None;
        for y in 0..=sh as usize {
            let on = y < sh as usize && mask[y * sw as usize + x] != 0;
            if on {
                if run_start.is_none() {
                    run_start = Some(y);
                }
            } else if let Some(s) = run_start.take() {
                if y - s >= min_v_run {
                    for yy in s..y {
                        mask[yy * sw as usize + x] = 0;
                    }
                }
            }
        }
    }

    let mut row_counts: Vec<f64> = Vec::with_capacity(sh as usize);
    for y in 0..sh as usize {
        let mut c = 0f64;
        for x in 0..sw as usize {
            c += f64::from(mask[y * sw as usize + x]);
        }
        row_counts.push(c);
    }
    let mut col_counts: Vec<f64> = Vec::with_capacity(sw as usize);
    for x in 0..sw as usize {
        let mut c = 0f64;
        for y in 0..sh as usize {
            c += f64::from(mask[y * sw as usize + x]);
        }
        col_counts.push(c);
    }
    let mean = |v: &[f64]| -> f64 {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    let var = |v: &[f64], m: f64| -> f64 {
        if v.is_empty() {
            0.0
        } else {
            v.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / v.len() as f64
        }
    };
    let rm = mean(&row_counts);
    let cm = mean(&col_counts);
    if rm < 0.5 || cm < 0.5 {
        return false;
    }
    let rv = var(&row_counts, rm);
    let cv = var(&col_counts, cm);
    cv > rv * 1.2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(pn: i32, scanned: bool) -> ProcurementPageInput {
        let mut p = ProcurementPageInput::new(pn);
        p.scanned = scanned;
        p
    }

    #[test]
    fn locates_quote_and_tech_spec_segments_and_stops() {
        // 10 页模拟：P2 产品清单；P5 技术规范；P8 拟委任人员分隔页
        let mut pages: Vec<ProcurementPageInput> = (1..=10).map(|p| page(p, true)).collect();
        // 预置一个已 OCR 页不会影响未索引页
        pages[9].already_indexed = true;

        let mut probe = |pn: i32| -> Result<ProbeText, String> {
            let text = match pn {
                2 => "二、产品清单\n序号 货物名称 规格 参数 数量 单位",
                5 => "第六部分 服务内容和要求",
                8 => "拟委任的主要人员",
                _ => "合同条款正文",
            };
            Ok(ProbeText {
                text: text.to_string(),
                rotation: 0,
            })
        };
        let plan = plan_procurement_pages(&pages, 10, 60, &mut probe).unwrap();
        assert!(plan.located);
        assert!(!plan.budget_limited);
        assert_eq!(plan.segments.len(), 2);
        assert_eq!(plan.segments[0].start_page, 2);
        assert_eq!(plan.segments[0].end_page, 4);
        assert_eq!(plan.segments[1].start_page, 5);
        assert_eq!(plan.segments[1].end_page, 7);
        assert_eq!(plan.ocr_pages, vec![1, 2, 3, 4, 5, 6, 7]);
        assert!(plan.skipped_pages.contains(&8));
        assert!(plan.skipped_pages.contains(&9));
    }

    #[test]
    fn budget_caps_and_marks_resume_context() {
        let pages: Vec<ProcurementPageInput> = (1..=20).map(|p| page(p, true)).collect();
        let mut probe = |pn: i32| -> Result<ProbeText, String> {
            let text = if pn == 5 {
                "技术规范书"
            } else {
                "本页为合同条款正文说明，详见后续章节。"
            };
            Ok(ProbeText {
                text: text.to_string(),
                rotation: 0,
            })
        };
        let plan = plan_procurement_pages(&pages, 20, 6, &mut probe).unwrap();
        assert!(plan.located);
        assert!(plan.budget_limited);
        assert_eq!(plan.ocr_pages.len(), 6);
        // 第 6 个 OCR 页（首页 3 页 + P5–P7 = 6）应带限额标记
        let cap_pages: Vec<i32> = plan
            .page_reasons
            .iter()
            .filter(|(_, rs)| rs.iter().any(|r| r == REASON_BUDGET_CAP))
            .map(|(p, _)| *p)
            .collect();
        assert_eq!(cap_pages, vec![7]);
        assert!(plan.pending_pages.contains(&8));

        // 续跑：已 OCR 页不再进入，P7 带限额标记 → 从 P8 继续同一段
        let mut resume_pages = pages.clone();
        for p in resume_pages.iter_mut() {
            if p.page_number <= 7 {
                p.already_indexed = true;
            }
        }
        resume_pages[6].existing_reasons = plan.page_reasons.get(&7).cloned().unwrap_or_default();
        let mut probe2 = |pn: i32| -> Result<ProbeText, String> {
            let text = if pn == 15 {
                "拟委任的主要人员"
            } else {
                "本页为合同条款正文说明，详见后续章节。"
            };
            Ok(ProbeText { text: text.to_string(), rotation: 0 })
        };
        let plan2 = plan_procurement_pages(&resume_pages, 20, 60, &mut probe2).unwrap();
        assert!(plan2.located);
        assert!(plan2.ocr_pages.contains(&8));
        assert!(plan2.ocr_pages.contains(&14));
        assert!(!plan2.ocr_pages.contains(&15));
    }

    #[test]
    fn unlocated_marks_all_pending_and_keeps_manual_pages() {
        let mut pages: Vec<ProcurementPageInput> = (1..=8).map(|p| page(p, true)).collect();
        pages[4].manual_key = true;
        let mut probe = |_pn: i32| -> Result<ProbeText, String> {
            Ok(ProbeText {
                text: "合同条款正文".to_string(),
                rotation: 0,
            })
        };
        let plan = plan_procurement_pages(&pages, 8, 60, &mut probe).unwrap();
        assert!(!plan.located);
        assert_eq!(plan.ocr_pages, vec![5]);
        assert!(plan.pending_pages.contains(&1));
        assert!(!plan.pending_pages.contains(&5));
        assert!(plan.skipped_pages.is_empty());
    }

    #[test]
    fn repeated_header_is_stripped_before_anchor_match() {
        let pages: Vec<ProcurementPageInput> = (1..=6).map(|p| page(p, true)).collect();
        let mut probe = |pn: i32| -> Result<ProbeText, String> {
            let text = if pn == 4 {
                "XX项目投标文件\n二、投标报价表"
            } else {
                "XX项目投标文件\n合同条款正文"
            };
            Ok(ProbeText { text: text.to_string(), rotation: 0 })
        };
        let plan = plan_procurement_pages(&pages, 6, 60, &mut probe).unwrap();
        assert!(plan.located);
        assert!(plan.ocr_pages.contains(&4));
    }

    #[test]
    fn rotation_probe_picks_upright_text_or_keeps_zero() {
        // 纯函数部分无法在此构造 OcrService；detect_rotation_suspect 在空白图上应为 false
        let blank = DynamicImage::new_luma8(200, 300);
        assert!(!detect_rotation_suspect(&blank));
    }
}
