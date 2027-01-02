//! PDF 水印识别与原地删除。
//!
//! 说明（对应 docs/optimization/watermark-detection-removal.md）：
//! - 只处理 PDF 图层中的水印：文字水印、批注/图章水印、Artifact/OCG 水印图层、
//!   重复的窗体/图片 XObject。
//! - 已与扫描图像合并的水印只提示、不强行擦除；加密 PDF 直接拒绝。
//! - 删除流程：同目录写临时文件 → 重新加载校验页数 → 复检选中候选已消失 →
//!   原子替换原文件（失败时回滚，原文件保持不变）。
//!
//! 约束：本模块对 lopdf 的使用全部在同步阻塞函数内完成，命令层通过
//! `spawn_blocking` 调用；不得在持有数据库 Mutex 时调用本模块。

use crate::models::watermark::WatermarkCandidate;
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use tracing::{info, warn};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// 对外数据结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WatermarkAnalysis {
    pub page_count: u32,
    pub candidates: Vec<WatermarkCandidate>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WatermarkRemovalOutcome {
    pub removed_candidates: usize,
    pub removed_occurrences: u32,
    pub modified_pages: u32,
    pub warnings: Vec<String>,
    pub removed_texts: Vec<String>,
    pub affected_pages: Vec<u32>,
}

// ---------------------------------------------------------------------------
// 对外入口
// ---------------------------------------------------------------------------

/// 检测单个 PDF 中的水印候选（不修改文件）。
pub fn detect_watermarks(path: &Path) -> Result<WatermarkAnalysis, String> {
    let path = path.to_path_buf();
    match catch_unwind(AssertUnwindSafe(|| detect_watermarks_inner(&path))) {
        Ok(result) => result,
        Err(payload) => Err(format!(
            "水印检测发生内部错误: {}",
            panic_payload_message(payload.as_ref())
        )),
    }
}

/// 原地删除选中的水印候选。
///
/// - `candidate_ids` 来自 `detect_watermarks` 返回的 `WatermarkCandidate.id`。
/// - 成功返回时原文件已替换为删除后的内容，不保留长期副本。
/// - 任一步失败时原文件保持不变。
pub fn remove_watermarks_in_place(
    path: &Path,
    candidate_ids: &[String],
) -> Result<WatermarkRemovalOutcome, String> {
    if candidate_ids.is_empty() {
        return Err("未选择要删除的水印".to_string());
    }
    let path = path.to_path_buf();
    let ids = candidate_ids.to_vec();
    match catch_unwind(AssertUnwindSafe(|| {
        remove_watermarks_in_place_inner(&path, &ids)
    })) {
        Ok(result) => result,
        Err(payload) => Err(format!(
            "水印删除发生内部错误: {}",
            panic_payload_message(payload.as_ref())
        )),
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知错误".to_string()
    }
}

fn detect_watermarks_inner(path: &Path) -> Result<WatermarkAnalysis, String> {
    if !path.is_file() {
        return Err(format!("文件不存在: {}", path.display()));
    }
    let doc = load_pdf(path)?;
    analyze_loaded_document(&doc)
}

fn load_pdf(path: &Path) -> Result<Document, String> {
    let doc = Document::load(path).map_err(|e| format!("打开 PDF 失败: {}", e))?;
    if doc.is_encrypted() {
        return Err("该 PDF 已加密，请先解密后再处理水印".to_string());
    }
    Ok(doc)
}

/// 把重写后的文档保存到临时文件。
///
/// lopdf 保存时会原样保留旧 trailer 中的增量更新/交叉引用流字段，但 save
/// 写出的是全量重写文件，旧偏移在新文件中已经失效；重新打开校验时 lopdf
/// 会沿旧 /Prev 读到错误位置并报 Invalid file trailer。这里在保存前清掉
/// 旧文件的增量引用与 xref 流参数，由 lopdf 按新文件重建 /Size、/Type、/W 等。
fn save_rewritten_pdf(doc: &mut Document, path: &Path) -> Result<(), String> {
    let stale_keys: [&[u8]; 8] = [
        b"Prev",
        b"XRefStm",
        b"DecodeParms",
        b"Filter",
        b"W",
        b"Index",
        b"Length",
        b"Type",
    ];
    for key in stale_keys {
        doc.trailer.remove(key);
    }
    let file = doc
        .save(path)
        .map_err(|e| format!("写入临时 PDF 失败: {}", e))?;
    file.sync_all()
        .map_err(|e| format!("写入临时 PDF 失败（落盘失败）: {}", e))?;
    drop(file);
    Ok(())
}

fn remove_watermarks_in_place_inner(
    path: &Path,
    candidate_ids: &[String],
) -> Result<WatermarkRemovalOutcome, String> {
    if !path.is_file() {
        return Err(format!("文件不存在: {}", path.display()));
    }
    let mut doc = load_pdf(path)?;
    let original_page_count = doc.get_pages().len() as u32;

    // 先复检候选 ID，避免前端列表过期导致误删
    let before = analyze_loaded_document(&doc)?;
    let selected: HashSet<String> = candidate_ids.iter().cloned().collect();
    let known: HashSet<String> = before.candidates.iter().map(|c| c.id.clone()).collect();
    if selected.iter().any(|id| !known.contains(id)) {
        return Err("部分水印候选已失效（文件可能已变化），请重新识别后再处理".to_string());
    }

    let mut outcome = remove_selected_in_doc(&mut doc, &selected)?;
    if outcome.removed_occurrences == 0 {
        return Err("未找到可删除的水印对象（文件可能已变化），已放弃修改原文件".to_string());
    }

    let parent = path
        .parent()
        .ok_or_else(|| "无法获取文件所在目录".to_string())?;
    let tmp_path = parent.join(format!(
        ".pdf-manager-watermark-{}.tmp.pdf",
        Uuid::new_v4()
    ));

    if let Err(e) = save_rewritten_pdf(&mut doc, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // 校验 1：页数一致
    let verify_doc = match Document::load(&tmp_path) {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "水印删除校验失败：临时文件无法重新打开（{}），已放弃修改原文件",
                e
            ));
        }
    };
    if verify_doc.get_pages().len() != original_page_count as usize {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("水印删除校验失败：页数发生变化，已放弃修改原文件".to_string());
    }

    // 校验 2：选中候选已全部消失
    let after = match analyze_loaded_document(&verify_doc) {
        Ok(a) => a,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "水印删除校验失败：{}，已放弃修改原文件",
                e
            ));
        }
    };
    if after.candidates.iter().any(|c| selected.contains(&c.id)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("水印删除校验失败：仍有选中的水印残留，已放弃修改原文件".to_string());
    }
    drop(verify_doc);

    // 原子替换：原文件 → 回滚名；临时文件 → 原文件名
    let backup_path = parent.join(format!(
        ".pdf-manager-watermark-{}.bak.tmp",
        Uuid::new_v4()
    ));
    if let Err(e) = std::fs::rename(path, &backup_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "无法替换原文件（可能正被其他程序占用）: {}",
            e
        ));
    }
    match std::fs::rename(&tmp_path, path) {
        Ok(_) => {
            if let Err(e) = std::fs::remove_file(&backup_path) {
                warn!(
                    "watermark backup cleanup failed: backup={}, err={}",
                    backup_path.display(),
                    e
                );
                outcome.warnings.push(format!(
                    "临时备份清理失败，可手动删除 {}",
                    backup_path.display()
                ));
            }
        }
        Err(e) => {
            let _ = std::fs::rename(&backup_path, path);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("替换原文件失败，已回滚: {}", e));
        }
    }

    outcome.removed_candidates = selected.len();
    info!(
        "watermark removed in place: path={:?}, candidates={}, occurrences={}, pages={}",
        path, outcome.removed_candidates, outcome.removed_occurrences, outcome.modified_pages
    );
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// 内部数据结构
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Matrix {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Matrix {
    fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    fn translate(tx: f32, ty: f32) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: tx,
            f: ty,
        }
    }

    /// 行向量约定：先作用 self，再作用 other。
    fn mul(self, other: Matrix) -> Self {
        Self {
            a: self.a * other.a + self.b * other.c,
            b: self.a * other.b + self.b * other.d,
            c: self.c * other.a + self.d * other.c,
            d: self.c * other.b + self.d * other.d,
            e: self.e * other.a + self.f * other.c + other.e,
            f: self.e * other.b + self.f * other.d + other.f,
        }
    }

    fn scale_x_abs(&self) -> f32 {
        (self.a * self.a + self.b * self.b).sqrt()
    }

    fn scale_y_abs(&self) -> f32 {
        (self.c * self.c + self.d * self.d).sqrt()
    }

    fn average_scale(&self) -> f32 {
        ((self.scale_x_abs() + self.scale_y_abs()) * 0.5).max(0.01)
    }

    fn abs_sin(&self) -> f32 {
        let sx = self.scale_x_abs();
        if sx < 1e-6 {
            return 0.0;
        }
        (self.b / sx).abs().clamp(0.0, 1.0)
    }

    /// 文字基线相对水平方向（0°/180°）的偏角，范围 0~90。
    fn deviation_from_horizontal_deg(&self) -> f32 {
        let sx = self.scale_x_abs();
        if sx < 1e-6 {
            return 0.0;
        }
        let mut deg = self.b.atan2(self.a).to_degrees();
        deg = ((deg % 180.0) + 180.0) % 180.0;
        let dev = if deg > 90.0 { 180.0 - deg } else { deg };
        dev.abs()
    }
}

#[derive(Clone, Copy, Debug)]
struct GState {
    ctm: Matrix,
    fill_lum: f32,
    fill_alpha: f32,
}

impl Default for GState {
    fn default() -> Self {
        Self {
            ctm: Matrix::identity(),
            fill_lum: 0.0,
            fill_alpha: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
struct XObjMeta {
    id: ObjectId,
    name: String,
    is_form: bool,
    is_image: bool,
    width: f32,
    height: f32,
}

struct ParsedResources<'a> {
    font_encodings: HashMap<Vec<u8>, Encoding<'a>>,
    /// 字体 /Encoding 名称（如 UniGB-UTF16-H），用于 lopdf 未覆盖的 CJK 编码解码
    font_encoding_names: HashMap<Vec<u8>, String>,
    ext_alpha: HashMap<Vec<u8>, f32>,
    xobjects: HashMap<Vec<u8>, XObjMeta>,
    ocg_names: HashMap<Vec<u8>, String>,
    ocg_watermark: HashMap<Vec<u8>, bool>,
}

impl<'a> ParsedResources<'a> {
    fn empty() -> Self {
        Self {
            font_encodings: HashMap::new(),
            font_encoding_names: HashMap::new(),
            ext_alpha: HashMap::new(),
            xobjects: HashMap::new(),
            ocg_names: HashMap::new(),
            ocg_watermark: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct TextMetrics {
    max_abs_sin: f32,
    angle_deg: f32,
    max_font_size: f32,
    min_lum: f32,
    min_alpha: f32,
}

impl Default for TextMetrics {
    fn default() -> Self {
        Self {
            max_abs_sin: 0.0,
            angle_deg: 0.0,
            max_font_size: 0.0,
            min_lum: 1.0,
            min_alpha: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
struct TextObject {
    start: usize,
    end: usize,
    text: String,
    norm: String,
    candidate_id: String,
    max_abs_sin: f32,
    angle_deg: f32,
    font_size: f32,
    luminance: f32,
    alpha: f32,
    inside_watermark: bool,
}

#[derive(Clone, Debug)]
struct ArtifactBlock {
    start: usize,
    end: usize,
    candidate_id: String,
    text: String,
    norm: String,
    label: String,
    tag: String,
}

#[derive(Clone, Debug)]
struct XObjectDraw {
    op_index: usize,
    meta: XObjMeta,
    ctm: Matrix,
    alpha: f32,
    inside_watermark: bool,
    form: Option<FormSummary>,
}

#[derive(Clone, Debug, Default)]
struct ParseOutput {
    text_objects: Vec<TextObject>,
    artifact_blocks: Vec<ArtifactBlock>,
    xobject_draws: Vec<XObjectDraw>,
}

#[derive(Clone, Debug)]
struct FormSummary {
    text_objects: Vec<TextObject>,
    artifact_blocks: Vec<ArtifactBlock>,
    has_nested_explicit: bool,
    nested_xobject_count: usize,
}

impl FormSummary {
    fn empty() -> Self {
        Self {
            text_objects: Vec::new(),
            artifact_blocks: Vec::new(),
            has_nested_explicit: false,
            nested_xobject_count: 0,
        }
    }

    fn has_explicit_watermark(&self) -> bool {
        !self.artifact_blocks.is_empty() || self.has_nested_explicit
    }

    fn text_chars(&self) -> usize {
        self.text_objects
            .iter()
            .filter(|t| !t.inside_watermark)
            .map(|t| t.norm.chars().count())
            .sum()
    }

    fn combined_norm(&self) -> String {
        let mut s = String::new();
        for t in &self.text_objects {
            if !t.inside_watermark {
                s.push_str(&t.norm);
                s.push(' ');
            }
        }
        for a in &self.artifact_blocks {
            if !a.norm.is_empty() {
                s.push_str(&a.norm);
                s.push(' ');
            }
        }
        s
    }

    fn preview(&self) -> String {
        for t in &self.text_objects {
            if !t.inside_watermark && !t.text.trim().is_empty() {
                return preview_text(&t.text);
            }
        }
        for t in &self.text_objects {
            if !t.text.trim().is_empty() {
                return preview_text(&t.text);
            }
        }
        for a in &self.artifact_blocks {
            if !a.text.trim().is_empty() {
                return preview_text(&a.text);
            }
            if !a.label.trim().is_empty() {
                return a.label.clone();
            }
        }
        String::new()
    }
}

#[derive(Clone, Debug)]
struct TextRun {
    active: bool,
    start: usize,
    tm: Matrix,
    lm: Matrix,
    metrics: TextMetrics,
    collected: String,
    has_show: bool,
    inside_watermark: bool,
}

impl TextRun {
    fn inactive() -> Self {
        Self {
            active: false,
            start: 0,
            tm: Matrix::identity(),
            lm: Matrix::identity(),
            metrics: TextMetrics::default(),
            collected: String::new(),
            has_show: false,
            inside_watermark: false,
        }
    }

    fn begin(&mut self, idx: usize) {
        self.active = true;
        self.start = idx;
        self.tm = Matrix::identity();
        self.lm = Matrix::identity();
        self.metrics = TextMetrics::default();
        self.collected.clear();
        self.has_show = false;
        self.inside_watermark = false;
    }

    fn ensure(&mut self, idx: usize) {
        if !self.active {
            self.begin(idx);
        }
    }

    fn finalize(&mut self, end_idx: usize, out: &mut ParseOutput) {
        if !self.active {
            return;
        }
        self.active = false;
        if !self.has_show {
            return;
        }
        let norm = normalize_text(&self.collected);
        if norm.is_empty() {
            return;
        }
        let candidate_id = text_candidate_id(
            &norm,
            self.metrics.max_abs_sin,
            self.metrics.min_alpha,
            self.metrics.min_lum,
            self.metrics.max_font_size,
        );
        out.text_objects.push(TextObject {
            start: self.start,
            end: end_idx,
            text: self.collected.trim().to_string(),
            norm,
            candidate_id,
            max_abs_sin: self.metrics.max_abs_sin,
            angle_deg: self.metrics.angle_deg,
            font_size: self.metrics.max_font_size,
            luminance: self.metrics.min_lum,
            alpha: self.metrics.min_alpha,
            inside_watermark: self.inside_watermark,
        });
    }
}

struct MarkFrame {
    start: usize,
    tag: String,
    label: String,
}

#[derive(Clone)]
struct AnnotationInfo {
    candidate_id: String,
    subtype: String,
    display: String,
    norm: String,
    keyword: bool,
    strong_keyword: bool,
    explicit: bool,
}

struct PageData {
    page_number: u32,
    page_width: f32,
    page_height: f32,
    parse: ParseOutput,
    annotations: Vec<AnnotationInfo>,
}

struct RemovalStats {
    removed_candidates: usize,
    removed_occurrences: u32,
    modified_pages: u32,
    removed_texts: Vec<String>,
    affected_pages: BTreeSet<u32>,
    warnings: Vec<String>,
}

enum AnnotsUpdate {
    PageArray(Vec<Object>),
    IndirectArray(ObjectId, Vec<Object>),
}

struct PageRemovalPlan {
    new_content: Option<Vec<u8>>,
    annots_update: Option<AnnotsUpdate>,
    removed_occurrences: u32,
    removed_texts: Vec<String>,
}

// ---------------------------------------------------------------------------
// 文本与关键字工具
// ---------------------------------------------------------------------------

const STRONG_WATERMARK_KEYWORDS: &[&str] = &[
    "水印",
    "机密",
    "秘密",
    "绝密",
    "保密",
    "严禁",
    "禁止",
    "翻印",
    "样本",
    "样张",
    "草稿",
    "作废",
    "无效",
    "受控",
    "非正式",
    "未经授权",
    "watermark",
    "confidential",
    "secret",
    "draft",
    "sample",
    "specimen",
    "do not copy",
    "proprietary",
    "trial",
    "demo",
    "void",
];

const WEAK_WATERMARK_KEYWORDS: &[&str] = &[
    "内部",
    "仅供",
    "复制",
    "试用",
    "演示",
    "版权所有",
    "internal use",
    "for internal",
    "restricted",
    "controlled",
    "copyright",
];

fn contains_strong_keyword(norm: &str) -> bool {
    let lower = norm.to_lowercase();
    STRONG_WATERMARK_KEYWORDS
        .iter()
        .any(|k| lower.contains(k))
}

fn contains_watermark_keyword(norm: &str) -> bool {
    let lower = norm.to_lowercase();
    STRONG_WATERMARK_KEYWORDS
        .iter()
        .chain(WEAK_WATERMARK_KEYWORDS.iter())
        .any(|k| lower.contains(k))
}

fn looks_like_watermark(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("watermark") || lower.contains("水印") || lower == "wm"
}

fn normalize_text(s: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn preview_text(s: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    let count = trimmed.chars().count();
    if count > 32 {
        let mut short: String = trimmed.chars().take(32).collect();
        short.push('…');
        short
    } else {
        trimmed.to_string()
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn text_candidate_id(
    norm: &str,
    max_abs_sin: f32,
    alpha: f32,
    lum: f32,
    font_size: f32,
) -> String {
    let angle_bucket: i32 = if max_abs_sin <= 0.15 {
        0
    } else {
        ((max_abs_sin.asin().to_degrees() / 10.0).round()) as i32
    };
    let alpha_bucket: i32 = if alpha < 0.90 { 1 } else { 0 };
    let light_bucket: i32 = if lum > 0.62 { 1 } else { 0 };
    let size_bucket: i32 = if font_size >= 60.0 {
        3
    } else if font_size >= 32.0 {
        2
    } else if font_size >= 18.0 {
        1
    } else {
        0
    };
    let key = format!(
        "{}|a{}|al{}|l{}|s{}",
        norm, angle_bucket, alpha_bucket, light_bucket, size_bucket
    );
    format!("txt:{:016x}", fnv1a_64(key.as_bytes()))
}

fn artifact_candidate_id(norm: &str, tag: &str, label: &str) -> String {
    let key = format!("{}|{}|{}", norm, tag, label);
    format!("art:{:016x}", fnv1a_64(key.as_bytes()))
}

fn xobject_candidate_id(id: ObjectId) -> String {
    format!("xobj:{}:{}", id.0, id.1)
}

fn fallback_decode_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let mut chars = Vec::new();
        let mut i = 2;
        while i + 1 < bytes.len() {
            let code = ((bytes[i] as u32) << 8) | bytes[i + 1] as u32;
            if let Some(ch) = char::from_u32(code) {
                chars.push(ch);
            }
            i += 2;
        }
        return chars.into_iter().collect();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        if s.chars().all(|c| !c.is_control() || c.is_whitespace()) {
            return s.to_string();
        }
    }
    let mut hex = String::with_capacity(bytes.len() * 2 + 2);
    hex.push('[');
    for b in bytes {
        hex.push_str(&format!("{:02X}", b));
    }
    hex.push(']');
    hex
}

fn is_utf16_cjk_encoding_name(name: &str) -> bool {
    // PDF 中常见 /UniGB-UTF16-H、/UniGB-UCS2-H、/UniCNS-UTF16-H 等编码；
    // lopdf 0.34 未覆盖 UniGB-UTF16-H，会把字节解码失败退回十六进制串。
    let lower = name.to_ascii_lowercase().replace('\u{2212}', "-");
    lower.contains("utf16") || lower.contains("utf-16") || lower.contains("ucs2") || lower.contains("ucs-2")
}

fn decode_utf16be_without_bom(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 || bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let mut s = String::from_utf16(&units).ok()?;
    if s.starts_with('\u{FEFF}') {
        s.remove(0);
    }
    if s.is_empty()
        || s.chars()
            .any(|c| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace()))
    {
        return None;
    }
    Some(s)
}

/// 把 PDF 预定义 CJK 编码名（GBK-EUC-H / B5pc-H / 90ms-RKSJ-H 等）映射到 encoding_rs。
fn legacy_cjk_encoding(name: &str) -> Option<&'static encoding_rs::Encoding> {
    let n = name.to_ascii_lowercase().replace('\u{2212}', "-");
    if n.contains("gbk") || n.contains("gb2312") || n.contains("gb18030") || n.contains("gb-euc") || n.contains("gbpc-euc") {
        Some(encoding_rs::GBK)
    } else if n.contains("b5pc") || n.contains("eten") || n.contains("cns-euc") || n.contains("big5") {
        Some(encoding_rs::BIG5)
    } else if n.contains("rksj") || n.contains("shift_jis") || n.contains("shift-jis") {
        Some(encoding_rs::SHIFT_JIS)
    } else if n.contains("ksc") {
        Some(encoding_rs::EUC_KR)
    } else if n.starts_with("euc-") {
        Some(encoding_rs::EUC_JP)
    } else {
        None
    }
}

fn decode_legacy_cjk_font_bytes(enc_name: &str, bytes: &[u8]) -> Option<String> {
    let encoding = legacy_cjk_encoding(enc_name)?;
    let (decoded, _, had_errors) = encoding.decode(bytes);
    if had_errors || decoded.is_empty() {
        return None;
    }
    let s = decoded.into_owned();
    if s.chars()
        .any(|c| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace()))
    {
        return None;
    }
    Some(s)
}

fn decode_show_bytes(
    bytes: &[u8],
    font_name: &[u8],
    resources: &ParsedResources<'_>,
) -> String {
    if let Some(enc_name) = resources.font_encoding_names.get(font_name) {
        if is_utf16_cjk_encoding_name(enc_name) {
            if let Some(s) = decode_utf16be_without_bom(bytes) {
                return s;
            }
        }
        if let Some(s) = decode_legacy_cjk_font_bytes(enc_name, bytes) {
            return s;
        }
    }
    if let Some(enc) = resources.font_encodings.get(font_name) {
        if let Ok(s) = Document::decode_text(enc, bytes) {
            if !s.is_empty() && !s.contains('\u{FFFD}') {
                return s;
            }
        }
    }
    fallback_decode_bytes(bytes)
}

fn decode_pdf_text_object(obj: &Object) -> Option<String> {
    match obj {
        Object::String(_, _) => lopdf::decode_text_string(obj).ok(),
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).to_string()),
        _ => None,
    }
}

fn object_as_f32(obj: &Object) -> Option<f32> {
    obj.as_float().ok()
}

fn read_xy(operands: &[Object]) -> Option<(f32, f32)> {
    if operands.len() < 2 {
        return None;
    }
    Some((object_as_f32(&operands[0])?, object_as_f32(&operands[1])?))
}

fn read_matrix(operands: &[Object]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix {
        a: object_as_f32(&operands[0])?,
        b: object_as_f32(&operands[1])?,
        c: object_as_f32(&operands[2])?,
        d: object_as_f32(&operands[3])?,
        e: object_as_f32(&operands[4])?,
        f: object_as_f32(&operands[5])?,
    })
}

fn matrix_from_object(doc: &Document, obj: &Object) -> Option<Matrix> {
    let arr = match obj {
        Object::Array(a) => a,
        Object::Reference(id) => doc.get_object(*id).ok()?.as_array().ok()?,
        _ => return None,
    };
    if arr.len() < 6 {
        return None;
    }
    Some(Matrix {
        a: object_as_f32(&arr[0])?,
        b: object_as_f32(&arr[1])?,
        c: object_as_f32(&arr[2])?,
        d: object_as_f32(&arr[3])?,
        e: object_as_f32(&arr[4])?,
        f: object_as_f32(&arr[5])?,
    })
}

fn color_luminance(operator: &str, operands: &[Object]) -> Option<f32> {
    let vals: Vec<f32> = operands.iter().filter_map(object_as_f32).collect();
    match operator {
        "g" if !vals.is_empty() => Some(vals[0].clamp(0.0, 1.0)),
        "rg" if vals.len() >= 3 => Some(
            (0.299 * vals[0] + 0.587 * vals[1] + 0.114 * vals[2]).clamp(0.0, 1.0),
        ),
        "k" if vals.len() >= 4 => {
            let c = vals[0].clamp(0.0, 1.0);
            let m = vals[1].clamp(0.0, 1.0);
            let y = vals[2].clamp(0.0, 1.0);
            let k = vals[3].clamp(0.0, 1.0);
            let r = (1.0 - c) * (1.0 - k);
            let g = (1.0 - m) * (1.0 - k);
            let b = (1.0 - y) * (1.0 - k);
            Some((0.299 * r + 0.587 * g + 0.114 * b).clamp(0.0, 1.0))
        }
        "sc" | "scn" => match vals.len() {
            1 => Some(vals[0].clamp(0.0, 1.0)),
            3 => Some(
                (0.299 * vals[0] + 0.587 * vals[1] + 0.114 * vals[2]).clamp(0.0, 1.0),
            ),
            4 => {
                let k = vals[3].clamp(0.0, 1.0);
                let r = (1.0 - vals[0].clamp(0.0, 1.0)) * (1.0 - k);
                let g = (1.0 - vals[1].clamp(0.0, 1.0)) * (1.0 - k);
                let b = (1.0 - vals[2].clamp(0.0, 1.0)) * (1.0 - k);
                Some((0.299 * r + 0.587 * g + 0.114 * b).clamp(0.0, 1.0))
            }
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 资源解析
// ---------------------------------------------------------------------------

fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        _ => None,
    }
}

fn build_resources<'a>(
    doc: &'a Document,
    dicts: &[&'a Dictionary],
) -> ParsedResources<'a> {
    let mut res = ParsedResources::empty();

    for &dict in dicts {
        // Fonts
        if let Ok(fonts_obj) = dict.get(b"Font") {
            if let Some(fonts) = resolve_dict(doc, fonts_obj) {
                for (name, val) in fonts.iter() {
                    if res.font_encoding_names.contains_key(name.as_slice()) {
                        continue;
                    }
                    if let Some(font_dict) = resolve_dict(doc, val) {
                        if !font_dict.type_is(b"Font") {
                            continue;
                        }
                        let enc_name = font_dict
                            .get(b"Encoding")
                            .ok()
                            .and_then(|o| o.as_name_str().ok())
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        let encoding = font_dict.get_font_encoding(doc).ok();
                        res.font_encoding_names.insert(name.clone(), enc_name);
                        if let Some(encoding) = encoding {
                            res.font_encodings.insert(name.clone(), encoding);
                        }
                    }
                }
            }
        }

        // ExtGState: 只关心填充透明度 ca
        if let Ok(gs_obj) = dict.get(b"ExtGState") {
            if let Some(gs_dict) = resolve_dict(doc, gs_obj) {
                for (name, val) in gs_dict.iter() {
                    if res.ext_alpha.contains_key(name.as_slice()) {
                        continue;
                    }
                    if let Some(eg) = resolve_dict(doc, val) {
                        let alpha = eg
                            .get(b"ca")
                            .ok()
                            .and_then(object_as_f32)
                            .unwrap_or(1.0);
                        res.ext_alpha.insert(name.clone(), alpha.clamp(0.0, 1.0));
                    }
                }
            }
        }

        // XObject
        if let Ok(xobj_obj) = dict.get(b"XObject") {
            if let Some(xobjects) = resolve_dict(doc, xobj_obj) {
                for (name, val) in xobjects.iter() {
                    if res.xobjects.contains_key(name.as_slice()) {
                        continue;
                    }
                    let id = match val {
                        Object::Reference(id) => *id,
                        _ => continue,
                    };
                    let stream = match doc.get_object(id) {
                        Ok(Object::Stream(s)) => s,
                        _ => continue,
                    };
                    let subtype = stream
                        .dict
                        .get(b"Subtype")
                        .ok()
                        .and_then(|o| o.as_name_str().ok())
                        .unwrap_or("");
                    let width = stream
                        .dict
                        .get(b"Width")
                        .ok()
                        .and_then(object_as_f32)
                        .unwrap_or(0.0);
                    let height = stream
                        .dict
                        .get(b"Height")
                        .ok()
                        .and_then(object_as_f32)
                        .unwrap_or(0.0);
                    res.xobjects.insert(
                        name.clone(),
                        XObjMeta {
                            id,
                            name: String::from_utf8_lossy(name).to_string(),
                            is_form: subtype.eq_ignore_ascii_case("Form"),
                            is_image: subtype.eq_ignore_ascii_case("Image"),
                            width,
                            height,
                        },
                    );
                }
            }
        }

        // Optional Content Properties（OCG 图层）
        if let Ok(props_obj) = dict.get(b"Properties") {
            if let Some(props) = resolve_dict(doc, props_obj) {
                for (name, val) in props.iter() {
                    if res.ocg_names.contains_key(name.as_slice()) {
                        continue;
                    }
                    if let Some(pd) = resolve_dict(doc, val) {
                        let label = pd
                            .get(b"Name")
                            .ok()
                            .and_then(decode_pdf_text_object)
                            .unwrap_or_else(|| String::from_utf8_lossy(name).to_string());
                        let key_str = String::from_utf8_lossy(name).to_string();
                        let is_wm =
                            looks_like_watermark(&label) || looks_like_watermark(&key_str);
                        res.ocg_names.insert(name.clone(), label);
                        res.ocg_watermark.insert(name.clone(), is_wm);
                    }
                }
            }
        }
    }

    res
}

fn collect_page_resource_dicts<'a>(
    doc: &'a Document,
    page_id: ObjectId,
) -> Vec<&'a Dictionary> {
    let mut out: Vec<&'a Dictionary> = Vec::new();
    let mut current = Some(page_id);
    let mut seen: HashSet<ObjectId> = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id) {
            break;
        }
        let dict = match doc.get_dictionary(id) {
            Ok(d) => d,
            Err(_) => break,
        };
        if let Ok(res_obj) = dict.get(b"Resources") {
            if let Some(rd) = resolve_dict(doc, res_obj) {
                out.push(rd);
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok());
    }
    out
}

fn page_size(doc: &Document, page_id: ObjectId) -> (f32, f32) {
    let mut current = Some(page_id);
    let mut seen: HashSet<ObjectId> = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id) {
            break;
        }
        let dict = match doc.get_dictionary(id) {
            Ok(d) => d,
            Err(_) => break,
        };
        if let Ok(mb_obj) = dict.get(b"MediaBox") {
            if let Some(m) = matrix_from_object(doc, mb_obj) {
                let w = (m.e - m.a).abs();
                let h = (m.f - m.b).abs();
                if w > 1.0 && h > 1.0 {
                    return (w, h);
                }
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok());
    }
    (595.0, 842.0)
}

// ---------------------------------------------------------------------------
// 页面内容流解析
// ---------------------------------------------------------------------------

fn load_page_operations(doc: &Document, page_id: ObjectId) -> Result<Vec<Operation>, String> {
    let ids = doc.get_page_contents(page_id);
    let mut bytes: Vec<u8> = Vec::new();
    for id in ids {
        let object = doc
            .get_object(id)
            .map_err(|e| format!("读取页面内容流对象失败: {}", e))?;
        let stream = object
            .as_stream()
            .map_err(|e| format!("页面内容对象不是流: {}", e))?;
        let content = match stream.decompressed_content() {
            Ok(d) => d,
            Err(_) => stream.content.clone(),
        };
        bytes.extend_from_slice(&content);
        bytes.push(b'\n');
    }
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    let content = Content::decode(&bytes).map_err(|e| format!("解析页面内容流失败: {}", e))?;
    Ok(content.operations)
}

fn load_form_operations(doc: &Document, obj_id: ObjectId) -> Result<Vec<Operation>, String> {
    let object = doc
        .get_object(obj_id)
        .map_err(|e| format!("读取窗体对象失败: {}", e))?;
    let stream = object
        .as_stream()
        .map_err(|e| format!("窗体对象不是流: {}", e))?;
    let bytes = match stream.decompressed_content() {
        Ok(d) => d,
        Err(_) => stream.content.clone(),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    let content = Content::decode(&bytes).map_err(|e| format!("解析窗体内容流失败: {}", e))?;
    Ok(content.operations)
}

fn summarize_form<'a>(
    doc: &'a Document,
    meta: &XObjMeta,
    state: GState,
    depth: usize,
    visited: &mut HashSet<ObjectId>,
    fallback_dicts: &[&'a Dictionary],
) -> FormSummary {
    if depth > 4 || visited.contains(&meta.id) {
        return FormSummary::empty();
    }
    let ops = match load_form_operations(doc, meta.id) {
        Ok(o) => o,
        Err(_) => return FormSummary::empty(),
    };
    let stream = match doc.get_object(meta.id) {
        Ok(Object::Stream(s)) => s,
        _ => return FormSummary::empty(),
    };
    let mut form_dicts: Vec<&'a Dictionary> = Vec::new();
    if let Ok(res_obj) = stream.dict.get(b"Resources") {
        if let Some(rd) = resolve_dict(doc, res_obj) {
            form_dicts.push(rd);
        }
    }
    for d in fallback_dicts {
        form_dicts.push(*d);
    }
    let form_resources = build_resources(doc, &form_dicts);
    let mut initial = state;
    if let Ok(matrix_obj) = stream.dict.get(b"Matrix") {
        if let Some(m) = matrix_from_object(doc, matrix_obj) {
            initial.ctm = initial.ctm.mul(m);
        }
    }
    visited.insert(meta.id);
    let out = parse_operations(
        doc,
        &ops,
        &form_resources,
        initial,
        depth,
        visited,
        &form_dicts,
    );
    visited.remove(&meta.id);
    let has_nested_explicit = out.xobject_draws.iter().any(|d| {
        d.inside_watermark
            || d.form
                .as_ref()
                .map(|f| f.has_explicit_watermark())
                .unwrap_or(false)
    });
    let nested_xobject_count = out.xobject_draws.len();
    FormSummary {
        text_objects: out.text_objects,
        artifact_blocks: out.artifact_blocks,
        has_nested_explicit,
        nested_xobject_count,
    }
}

fn accumulate_show(
    metrics: &mut TextMetrics,
    gs: &GState,
    tm: &Matrix,
    font_size: f32,
) {
    let combined = gs.ctm.mul(*tm);
    let sin = combined.abs_sin();
    if sin > metrics.max_abs_sin {
        metrics.max_abs_sin = sin;
        metrics.angle_deg = combined.deviation_from_horizontal_deg();
    }
    let eff = font_size.abs() * combined.average_scale();
    if eff > metrics.max_font_size {
        metrics.max_font_size = eff;
    }
    if gs.fill_lum < metrics.min_lum {
        metrics.min_lum = gs.fill_lum;
    }
    if gs.fill_alpha < metrics.min_alpha {
        metrics.min_alpha = gs.fill_alpha;
    }
}

fn append_show_bytes<'a>(
    bytes: &[u8],
    run: &mut TextRun,
    gs: &GState,
    font_name: &[u8],
    font_size: f32,
    resources: &ParsedResources<'a>,
) {
    run.collected
        .push_str(&decode_show_bytes(bytes, font_name, resources));
    run.has_show = true;
    accumulate_show(&mut run.metrics, gs, &run.tm, font_size);
}

fn operand_name(op: &Operation, index: usize) -> Option<String> {
    match op.operands.get(index) {
        Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).to_string()),
        _ => None,
    }
}

fn dict_watermark_label(dict: &Dictionary) -> Option<String> {
    let is_subtype_wm = dict
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name_str().ok())
        .map(|s| s.eq_ignore_ascii_case("Watermark"))
        .unwrap_or(false);
    let name_opt = dict.get(b"Name").ok().and_then(decode_pdf_text_object);
    let name_is_wm = name_opt
        .as_deref()
        .map(looks_like_watermark)
        .unwrap_or(false);
    if is_subtype_wm || name_is_wm {
        if let Some(name) = name_opt {
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
        return Some("水印图层".to_string());
    }
    None
}

fn is_watermark_mark(
    tag: &str,
    props: Option<&Object>,
    doc: &Document,
    resources: &ParsedResources<'_>,
) -> Option<String> {
    if looks_like_watermark(tag) {
        return Some(tag.to_string());
    }
    let tag_is_artifact = tag.eq_ignore_ascii_case("Artifact");
    let tag_is_oc = tag.eq_ignore_ascii_case("OC");

    if let Some(p) = props {
        match p {
            Object::Dictionary(d) => {
                if tag_is_artifact || tag_is_oc {
                    if let Some(label) = dict_watermark_label(d) {
                        return Some(label);
                    }
                }
                if tag_is_oc {
                    if let Some(name) = d.get(b"Name").ok().and_then(decode_pdf_text_object) {
                        if looks_like_watermark(&name) {
                            return Some(name);
                        }
                    }
                }
            }
            Object::Reference(id) => {
                if let Ok(d) = doc.get_dictionary(*id) {
                    if tag_is_artifact || tag_is_oc {
                        if let Some(label) = dict_watermark_label(d) {
                            return Some(label);
                        }
                    }
                    if tag_is_oc {
                        if let Some(name) = d.get(b"Name").ok().and_then(decode_pdf_text_object) {
                            if looks_like_watermark(&name) {
                                return Some(name);
                            }
                        }
                    }
                }
            }
            Object::Name(bytes) => {
                let s = String::from_utf8_lossy(bytes).to_string();
                if looks_like_watermark(&s) {
                    return Some(s);
                }
                if tag_is_oc {
                    if resources
                        .ocg_watermark
                        .get(bytes.as_slice())
                        .copied()
                        .unwrap_or(false)
                    {
                        return Some(
                            resources
                                .ocg_names
                                .get(bytes.as_slice())
                                .cloned()
                                .unwrap_or_else(|| s.clone()),
                        );
                    }
                }
            }
            Object::String(_, _) => {
                if let Some(s) = decode_pdf_text_object(p) {
                    if looks_like_watermark(&s) {
                        return Some(s);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_operations<'a>(
    doc: &'a Document,
    operations: &[Operation],
    resources: &ParsedResources<'a>,
    initial: GState,
    depth: usize,
    visited: &mut HashSet<ObjectId>,
    resource_dicts: &[&'a Dictionary],
) -> ParseOutput {
    let mut out = ParseOutput::default();
    let mut gs = initial;
    let mut gs_stack: Vec<GState> = Vec::new();
    let mut font_name: Vec<u8> = Vec::new();
    let mut font_size: f32 = 0.0;
    let mut leading: f32 = 0.0;
    let mut run = TextRun::inactive();
    let mut mark_stack: Vec<Option<MarkFrame>> = Vec::new();

    for (idx, op) in operations.iter().enumerate() {
        let inside_wm_now = mark_stack.iter().any(|m| m.is_some());
        match op.operator.as_str() {
            "q" => gs_stack.push(gs),
            "Q" => {
                if let Some(prev) = gs_stack.pop() {
                    gs = prev;
                }
            }
            "cm" => {
                if let Some(m) = read_matrix(&op.operands) {
                    gs.ctm = gs.ctm.mul(m);
                }
            }
            "g" | "rg" | "k" | "sc" | "scn" => {
                if let Some(lum) = color_luminance(&op.operator, &op.operands) {
                    gs.fill_lum = lum;
                }
            }
            "gs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    if let Some(alpha) = resources.ext_alpha.get(name.as_slice()) {
                        gs.fill_alpha = *alpha;
                    }
                }
            }
            "BT" => {
                if run.active {
                    run.finalize(idx.saturating_sub(1), &mut out);
                }
                run.begin(idx);
            }
            "ET" => {
                run.finalize(idx, &mut out);
            }
            "Tm" => {
                if let Some(m) = read_matrix(&op.operands) {
                    run.ensure(idx);
                    run.tm = m;
                    run.lm = m;
                }
            }
            "Td" => {
                if let Some((tx, ty)) = read_xy(&op.operands) {
                    run.ensure(idx);
                    let t = Matrix::translate(tx, ty);
                    run.lm = t.mul(run.lm);
                    run.tm = run.lm;
                }
            }
            "TD" => {
                if let Some((tx, ty)) = read_xy(&op.operands) {
                    leading = -ty;
                    run.ensure(idx);
                    let t = Matrix::translate(tx, ty);
                    run.lm = t.mul(run.lm);
                    run.tm = run.lm;
                }
            }
            "T*" => {
                run.ensure(idx);
                let t = Matrix::translate(0.0, -leading);
                run.lm = t.mul(run.lm);
                run.tm = run.lm;
            }
            "TL" => {
                if let Some(v) = op.operands.first().and_then(object_as_f32) {
                    leading = v;
                }
            }
            "Tf" => {
                if let Some(Object::Name(n)) = op.operands.first() {
                    font_name = n.clone();
                }
                if let Some(v) = op.operands.get(1).and_then(object_as_f32) {
                    font_size = v;
                }
            }
            "Tj" => {
                run.ensure(idx);
                if inside_wm_now {
                    run.inside_watermark = true;
                }
                if let Some(Object::String(bytes, _)) = op.operands.first() {
                    append_show_bytes(bytes, &mut run, &gs, &font_name, font_size, resources);
                }
            }
            "'" => {
                run.ensure(idx);
                if inside_wm_now {
                    run.inside_watermark = true;
                }
                let t = Matrix::translate(0.0, -leading);
                run.lm = t.mul(run.lm);
                run.tm = run.lm;
                if let Some(Object::String(bytes, _)) = op.operands.first() {
                    append_show_bytes(bytes, &mut run, &gs, &font_name, font_size, resources);
                }
            }
            "\"" => {
                run.ensure(idx);
                if inside_wm_now {
                    run.inside_watermark = true;
                }
                let t = Matrix::translate(0.0, -leading);
                run.lm = t.mul(run.lm);
                run.tm = run.lm;
                if let Some(Object::String(bytes, _)) = op.operands.get(2) {
                    append_show_bytes(bytes, &mut run, &gs, &font_name, font_size, resources);
                }
            }
            "TJ" => {
                run.ensure(idx);
                if inside_wm_now {
                    run.inside_watermark = true;
                }
                if let Some(Object::Array(items)) = op.operands.first() {
                    for item in items {
                        match item {
                            Object::String(bytes, _) => {
                                append_show_bytes(
                                    bytes,
                                    &mut run,
                                    &gs,
                                    &font_name,
                                    font_size,
                                    resources,
                                );
                            }
                            Object::Integer(n) => {
                                if *n < -120 {
                                    run.collected.push(' ');
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "BMC" => {
                let tag = operand_name(op, 0).unwrap_or_default();
                let frame = if looks_like_watermark(&tag) {
                    Some(MarkFrame {
                        start: idx,
                        tag: tag.clone(),
                        label: tag,
                    })
                } else {
                    None
                };
                mark_stack.push(frame);
            }
            "BDC" => {
                let tag = operand_name(op, 0).unwrap_or_default();
                let props = op.operands.get(1);
                let label = is_watermark_mark(&tag, props, doc, resources);
                let frame = label.map(|l| MarkFrame {
                    start: idx,
                    tag: tag.clone(),
                    label: l,
                });
                mark_stack.push(frame);
            }
            "EMC" => {
                if let Some(frame_opt) = mark_stack.pop() {
                    if let Some(frame) = frame_opt {
                        // 水印文字可能直接写在页面内容流，也可能封装在 Form XObject
                        // （如 /Artifact ... BDC q ... /Fm0 Do Q EMC）内部；两者都要收集。
                        // 按操作序号排序，保证多段文字顺序与内容流一致。
                        let mut pieces: Vec<(usize, String)> = Vec::new();
                        for t in &out.text_objects {
                            if t.start >= frame.start
                                && t.end <= idx
                                && !t.text.trim().is_empty()
                            {
                                pieces.push((t.start, t.text.trim().to_string()));
                            }
                        }
                        for d in &out.xobject_draws {
                            if d.op_index >= frame.start && d.op_index <= idx {
                                if let Some(form) = &d.form {
                                    for t in &form.text_objects {
                                        if !t.text.trim().is_empty() {
                                            pieces.push((d.op_index, t.text.trim().to_string()));
                                        }
                                    }
                                }
                            }
                        }
                        pieces.sort_by_key(|(op_idx, _)| *op_idx);
                        let texts: Vec<String> =
                            pieces.into_iter().map(|(_, text)| text).collect();
                        let combined = texts.join(" ");
                        let norm = normalize_text(&combined);
                        let candidate_id =
                            artifact_candidate_id(&norm, &frame.tag, &frame.label);
                        let label = if !combined.trim().is_empty() {
                            preview_text(&combined)
                        } else if !frame.label.trim().is_empty() {
                            frame.label.clone()
                        } else {
                            "水印图层".to_string()
                        };
                        out.artifact_blocks.push(ArtifactBlock {
                            start: frame.start,
                            end: idx,
                            candidate_id,
                            text: combined,
                            norm,
                            label,
                            tag: frame.tag,
                        });
                    }
                }
            }
            "Do" => {
                if let Some(Object::Name(name_bytes)) = op.operands.first() {
                    if let Some(meta) = resources.xobjects.get(name_bytes.as_slice()) {
                        let mut form_summary: Option<FormSummary> = None;
                        if meta.is_form && depth < 4 && !visited.contains(&meta.id) {
                            form_summary = Some(summarize_form(
                                doc,
                                meta,
                                gs,
                                depth + 1,
                                visited,
                                resource_dicts,
                            ));
                        }
                        out.xobject_draws.push(XObjectDraw {
                            op_index: idx,
                            meta: meta.clone(),
                            ctm: gs.ctm,
                            alpha: gs.fill_alpha,
                            inside_watermark: inside_wm_now,
                            form: form_summary,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if !operations.is_empty() {
        run.finalize(operations.len().saturating_sub(1), &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// 批注识别
// ---------------------------------------------------------------------------

fn inspect_annotation<'a>(
    doc: &'a Document,
    ann: &Dictionary,
    resource_dicts: &[&'a Dictionary],
) -> Option<AnnotationInfo> {
    let subtype = ann
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name_str().ok())
        .unwrap_or("")
        .to_string();
    if !(subtype.eq_ignore_ascii_case("Watermark")
        || subtype.eq_ignore_ascii_case("Stamp")
        || subtype.eq_ignore_ascii_case("FreeText"))
    {
        return None;
    }

    let mut parts: Vec<String> = Vec::new();
    let keys: [&[u8]; 4] = [&b"Contents"[..], &b"T"[..], &b"NM"[..], &b"Name"[..]];
    for key in keys {
        if let Ok(obj) = ann.get(key) {
            if let Some(s) = decode_pdf_text_object(obj) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }

    let mut ap_explicit = false;
    if let Ok(ap_obj) = ann.get(b"AP") {
        if let Some(ap_dict) = resolve_dict(doc, ap_obj) {
            if let Ok(n_obj) = ap_dict.get(b"N") {
                let form_id = match n_obj {
                    Object::Reference(id) => Some(*id),
                    _ => None,
                };
                if let Some(id) = form_id {
                    let is_form = doc
                        .get_object(id)
                        .ok()
                        .and_then(|o| o.as_stream().ok())
                        .map(|s| {
                            s.dict
                                .get(b"Subtype")
                                .ok()
                                .and_then(|o| o.as_name_str().ok())
                                .map(|st| st.eq_ignore_ascii_case("Form"))
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if is_form {
                        let meta = XObjMeta {
                            id,
                            name: "AP".to_string(),
                            is_form: true,
                            is_image: false,
                            width: 0.0,
                            height: 0.0,
                        };
                        let mut visited = HashSet::new();
                        let summary = summarize_form(
                            doc,
                            &meta,
                            GState::default(),
                            1,
                            &mut visited,
                            resource_dicts,
                        );
                        if summary.has_explicit_watermark() {
                            ap_explicit = true;
                        }
                        for t in &summary.text_objects {
                            if !t.text.trim().is_empty() {
                                parts.push(t.text.trim().to_string());
                            }
                        }
                        for a in &summary.artifact_blocks {
                            if !a.text.trim().is_empty() {
                                parts.push(a.text.trim().to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let display = parts.join(" ");
    let norm = normalize_text(&display);
    let subtype_is_wm = subtype.eq_ignore_ascii_case("Watermark");
    let strong_keyword = contains_strong_keyword(&norm);
    let keyword = contains_watermark_keyword(&norm);
    let explicit = subtype_is_wm || ap_explicit;
    let sig = format!(
        "{}|{}|{}",
        subtype,
        norm,
        if explicit { "e" } else { "n" }
    );
    let candidate_id = format!("ann:{:016x}", fnv1a_64(sig.as_bytes()));
    Some(AnnotationInfo {
        candidate_id,
        subtype,
        display,
        norm,
        keyword,
        strong_keyword,
        explicit,
    })
}

fn collect_page_annotations<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    resource_dicts: &[&'a Dictionary],
) -> Vec<AnnotationInfo> {
    let mut out = Vec::new();
    let page_dict = match doc.get_dictionary(page_id) {
        Ok(d) => d,
        Err(_) => return out,
    };
    let annots_obj = match page_dict.get(b"Annots") {
        Ok(o) => o,
        Err(_) => return out,
    };
    let arr_opt: Option<&Vec<Object>> = match annots_obj {
        Object::Array(arr) => Some(arr),
        Object::Reference(id) => doc
            .get_object(*id)
            .ok()
            .and_then(|o| o.as_array().ok()),
        _ => None,
    };
    if let Some(arr) = arr_opt {
        for item in arr {
            let info = match item {
                Object::Dictionary(d) => inspect_annotation(doc, d, resource_dicts),
                Object::Reference(id) => doc
                    .get_dictionary(*id)
                    .ok()
                    .and_then(|d| inspect_annotation(doc, d, resource_dicts)),
                _ => None,
            };
            if let Some(info) = info {
                out.push(info);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 整文档分析
// ---------------------------------------------------------------------------

fn analyze_loaded_document(doc: &Document) -> Result<WatermarkAnalysis, String> {
    let pages_map = doc.get_pages();
    let page_count = pages_map.len() as u32;
    let pages: Vec<(u32, ObjectId)> = pages_map.into_iter().collect();
    let mut notes: Vec<String> = Vec::new();
    let mut page_datas: Vec<PageData> = Vec::with_capacity(pages.len());
    let mut scanned_page_hint = false;

    for (page_no, page_id) in pages {
        let (page_w, page_h) = page_size(doc, page_id);
        let resource_dicts = collect_page_resource_dicts(doc, page_id);
        let resources = build_resources(doc, &resource_dicts);
        let ops = match load_page_operations(doc, page_id) {
            Ok(o) => o,
            Err(e) => {
                notes.push(format!("第 {} 页内容流解析失败，已跳过: {}", page_no, e));
                Vec::new()
            }
        };
        let mut visited = HashSet::new();
        let parsed = parse_operations(
            doc,
            &ops,
            &resources,
            GState::default(),
            0,
            &mut visited,
            &resource_dicts,
        );
        if page_looks_scanned(&parsed, page_w, page_h) {
            scanned_page_hint = true;
        }
        let annotations = collect_page_annotations(doc, page_id, &resource_dicts);
        page_datas.push(PageData {
            page_number: page_no,
            page_width: page_w,
            page_height: page_h,
            parse: parsed,
            annotations,
        });
    }

    let mut candidates = build_candidates(&page_datas, page_count);
    if candidates.len() > 120 {
        candidates.truncate(120);
        notes.push("候选水印超过 120 项，已仅保留前 120 项，请处理后重新识别。".to_string());
    }
    if candidates.is_empty() {
        notes.push("未发现可无损删除的 PDF 图层水印。".to_string());
    }
    if scanned_page_hint {
        notes.push("检测到大幅页面图像：若水印已与扫描图片合并，本功能不会强行擦除。".to_string());
    }

    Ok(WatermarkAnalysis {
        page_count,
        candidates,
        notes,
    })
}

fn page_looks_scanned(parsed: &ParseOutput, page_w: f32, page_h: f32) -> bool {
    let page_area = (page_w * page_h).max(1.0);
    parsed.xobject_draws.iter().any(|d| {
        if !d.meta.is_image {
            return false;
        }
        let w = d.ctm.scale_x_abs();
        let h = d.ctm.scale_y_abs();
        (w * h) / page_area >= 0.6
    })
}

// ---------------------------------------------------------------------------
// 候选聚合
// ---------------------------------------------------------------------------

struct TextGroupAccum {
    display: String,
    norm: String,
    pages: BTreeSet<u32>,
    occurrences: u32,
    page_occ: HashMap<u32, u32>,
    max_abs_sin: f32,
    angle_deg: f32,
    max_font: f32,
    max_font_ratio: f32,
    min_lum: f32,
    min_alpha: f32,
}

struct ArtifactAccum {
    display: String,
    tag: String,
    pages: BTreeSet<u32>,
    occurrences: u32,
    has_text: bool,
}

struct XObjAccum {
    meta: XObjMeta,
    pages: BTreeSet<u32>,
    occurrences: u32,
    page_occ: HashMap<u32, u32>,
    max_form_chars: usize,
    preview: String,
    any_keyword: bool,
    any_rotated: bool,
    any_light: bool,
    any_large: bool,
    any_explicit: bool,
    min_alpha: f32,
    any_small_image: bool,
}

struct AnnAccum {
    subtype: String,
    display: String,
    explicit: bool,
    keyword: bool,
    strong_keyword: bool,
    pages: BTreeSet<u32>,
    occurrences: u32,
}

fn kind_priority(kind: &str) -> u8 {
    match kind {
        "artifact" => 0,
        "annotation" => 1,
        "xobject" => 2,
        "text" => 3,
        "image" => 4,
        _ => 9,
    }
}

fn build_candidates(page_datas: &[PageData], page_count: u32) -> Vec<WatermarkCandidate> {
    let mut candidates: Vec<WatermarkCandidate> = Vec::new();
    let denom_pages = page_count.max(1) as f32;

    // ---- 1. 顶层文字水印 ----
    let mut text_groups: HashMap<String, TextGroupAccum> = HashMap::new();
    for page in page_datas {
        for t in &page.parse.text_objects {
            if t.inside_watermark {
                continue;
            }
            let len = t.norm.chars().count();
            if len == 0 || len > 80 {
                continue;
            }
            let entry = text_groups
                .entry(t.candidate_id.clone())
                .or_insert_with(|| TextGroupAccum {
                    display: t.text.clone(),
                    norm: t.norm.clone(),
                    pages: BTreeSet::new(),
                    occurrences: 0,
                    page_occ: HashMap::new(),
                    max_abs_sin: 0.0,
                    angle_deg: 0.0,
                    max_font: 0.0,
                    max_font_ratio: 0.0,
                    min_lum: 1.0,
                    min_alpha: 1.0,
                });
            if entry.display.trim().is_empty() {
                entry.display = t.text.clone();
            }
            entry.pages.insert(page.page_number);
            entry.occurrences += 1;
            *entry.page_occ.entry(page.page_number).or_insert(0) += 1;
            if t.max_abs_sin > entry.max_abs_sin {
                entry.max_abs_sin = t.max_abs_sin;
                entry.angle_deg = t.angle_deg;
            }
            if t.font_size > entry.max_font {
                entry.max_font = t.font_size;
            }
            let ratio = if page.page_height > 1.0 {
                t.font_size / page.page_height
            } else {
                0.0
            };
            if ratio > entry.max_font_ratio {
                entry.max_font_ratio = ratio;
            }
            if t.luminance < entry.min_lum {
                entry.min_lum = t.luminance;
            }
            if t.alpha < entry.min_alpha {
                entry.min_alpha = t.alpha;
            }
        }
    }

    for (id, g) in text_groups {
        let len = g.norm.chars().count();
        if len > 48 {
            continue;
        }
        let max_occ_page = g.page_occ.values().copied().max().unwrap_or(0);
        let pages_n = g.pages.len() as u32;
        let multipage_ratio = pages_n as f32 / denom_pages;
        let rotated = g.max_abs_sin > 0.15;
        let light = g.min_lum > 0.62;
        let transparent = g.min_alpha < 0.90;
        let light_or_transparent = light || transparent;
        let large = g.max_font >= 24.0 || g.max_font_ratio >= 0.025;
        let repeated = max_occ_page >= 2;
        let multipage = pages_n >= 2 && multipage_ratio >= 0.5;
        let keyword = contains_watermark_keyword(&g.norm);

        let qualifies = (keyword
            && (rotated || light_or_transparent || repeated || multipage || large))
            || (rotated && (light_or_transparent || repeated || multipage || large))
            || (repeated && (light_or_transparent || multipage || large))
            || (multipage && light_or_transparent && large);
        if !qualifies {
            continue;
        }

        let mut conf: f32 = 0.45;
        if keyword {
            conf += 0.20;
        }
        if rotated {
            conf += 0.18;
        }
        if light_or_transparent {
            conf += 0.12;
        }
        if repeated {
            conf += 0.12;
        }
        if multipage {
            conf += 0.08;
        }
        if large {
            conf += 0.05;
        }
        let conf = conf.min(0.97);

        let mut parts: Vec<String> = Vec::new();
        if rotated {
            parts.push(format!("旋转 {:.0}°", g.angle_deg.max(1.0)));
        }
        if light {
            parts.push("浅色".to_string());
        }
        if transparent {
            parts.push(format!("透明度 {:.0}%", g.min_alpha * 100.0));
        }
        if large {
            parts.push(format!("字号 {:.0}", g.max_font));
        }
        if repeated {
            parts.push(format!("每页最多 {} 处", max_occ_page));
        }
        parts.push(format!("覆盖 {}/{} 页", pages_n, page_count));
        let detail = format!("文字水印 · {}", parts.join(" · "));
        candidates.push(WatermarkCandidate {
            id,
            kind: "text".to_string(),
            label: preview_text(&g.display),
            detail,
            pages: g.pages.into_iter().collect(),
            occurrences: g.occurrences,
            confidence: conf,
            auto_selected: conf >= 0.60,
            removable: true,
        });
    }

    // ---- 2. Artifact / OCG 水印图层 ----
    let mut artifact_groups: HashMap<String, ArtifactAccum> = HashMap::new();
    for page in page_datas {
        for a in &page.parse.artifact_blocks {
            let has_text = !a.text.trim().is_empty();
            let entry = artifact_groups
                .entry(a.candidate_id.clone())
                .or_insert_with(|| ArtifactAccum {
                    display: a.label.clone(),
                    tag: a.tag.clone(),
                    pages: BTreeSet::new(),
                    occurrences: 0,
                    has_text,
                });
            if has_text {
                entry.has_text = true;
            }
            if entry.display.trim().is_empty() || entry.display == "水印图层" {
                if has_text {
                    entry.display = preview_text(&a.text);
                } else if !a.label.trim().is_empty() {
                    entry.display = a.label.clone();
                }
            }
            entry.pages.insert(page.page_number);
            entry.occurrences += 1;
        }
    }
    for (id, g) in artifact_groups {
        let pages_n = g.pages.len() as u32;
        let label = if g.display.trim().is_empty() {
            "水印图层".to_string()
        } else {
            preview_text(&g.display)
        };
        let tag_desc = if g.tag.trim().is_empty() {
            "Artifact".to_string()
        } else {
            g.tag.clone()
        };
        let detail = if g.has_text {
            format!("水印文字（{} 图层）· 覆盖 {}/{} 页", tag_desc, pages_n, page_count)
        } else {
            format!(
                "未提取到文字（{} 图层，可能为图形水印）· 覆盖 {}/{} 页",
                tag_desc, pages_n, page_count
            )
        };
        candidates.push(WatermarkCandidate {
            id,
            kind: "artifact".to_string(),
            label,
            detail,
            pages: g.pages.into_iter().collect(),
            occurrences: g.occurrences,
            confidence: 0.99,
            auto_selected: true,
            removable: true,
        });
    }

    // ---- 3. 窗体 / 图片 XObject ----
    let mut xobj_groups: HashMap<String, XObjAccum> = HashMap::new();
    for page in page_datas {
        for d in &page.parse.xobject_draws {
            if d.inside_watermark {
                continue;
            }
            if !d.meta.is_form && !d.meta.is_image {
                continue;
            }
            let id = xobject_candidate_id(d.meta.id);
            let entry = xobj_groups.entry(id).or_insert_with(|| XObjAccum {
                meta: d.meta.clone(),
                pages: BTreeSet::new(),
                occurrences: 0,
                page_occ: HashMap::new(),
                max_form_chars: 0,
                preview: String::new(),
                any_keyword: false,
                any_rotated: false,
                any_light: false,
                any_large: false,
                any_explicit: false,
                min_alpha: 1.0,
                any_small_image: false,
            });
            entry.pages.insert(page.page_number);
            entry.occurrences += 1;
            *entry.page_occ.entry(page.page_number).or_insert(0) += 1;
            if d.alpha < entry.min_alpha {
                entry.min_alpha = d.alpha;
            }

            if d.meta.is_image {
                let w = d.ctm.scale_x_abs();
                let h = d.ctm.scale_y_abs();
                let small = (w <= page.page_width * 0.5 && h <= page.page_height * 0.5)
                    || (w * h <= page.page_width * page.page_height * 0.15);
                if small {
                    entry.any_small_image = true;
                }
            }

            if let Some(form) = &d.form {
                if form.has_explicit_watermark() {
                    entry.any_explicit = true;
                }
                let chars = form.text_chars();
                if chars > entry.max_form_chars {
                    entry.max_form_chars = chars;
                }
                if entry.preview.is_empty() {
                    let p = form.preview();
                    if !p.is_empty() {
                        entry.preview = p;
                    }
                }
                if contains_watermark_keyword(&form.combined_norm()) {
                    entry.any_keyword = true;
                }
                for t in &form.text_objects {
                    if t.inside_watermark {
                        continue;
                    }
                    if t.max_abs_sin > 0.15 {
                        entry.any_rotated = true;
                    }
                    if t.luminance > 0.62 || t.alpha < 0.90 {
                        entry.any_light = true;
                    }
                    if t.font_size >= 24.0 {
                        entry.any_large = true;
                    }
                    if t.alpha < entry.min_alpha {
                        entry.min_alpha = t.alpha;
                    }
                }
            }
        }
    }

    for (id, e) in xobj_groups {
        let pages_n = e.pages.len() as u32;
        let multipage = pages_n >= 2 && (pages_n as f32 / denom_pages) >= 0.5;
        let max_occ_page = e.page_occ.values().copied().max().unwrap_or(0);
        let repeated = max_occ_page >= 2;
        let pages_vec: Vec<u32> = e.pages.iter().copied().collect();

        if e.meta.is_form {
            let name_wm = looks_like_watermark(&e.meta.name);
            let short_form = e.max_form_chars > 0 && e.max_form_chars <= 160;
            let mut conf_opt: Option<f32> = None;
            if e.any_explicit {
                conf_opt = Some(0.96);
            } else if name_wm {
                conf_opt = Some(0.88);
            } else if short_form {
                let qualifies = (e.any_keyword
                    && (e.any_rotated || e.any_light || multipage || e.any_large))
                    || (e.any_rotated && (e.any_light || multipage || e.any_large))
                    || (multipage && e.any_light && e.any_large);
                if qualifies {
                    let mut c: f32 = 0.55;
                    if e.any_keyword {
                        c += 0.15;
                    }
                    if e.any_rotated {
                        c += 0.12;
                    }
                    if e.any_light {
                        c += 0.08;
                    }
                    if multipage {
                        c += 0.06;
                    }
                    if repeated {
                        c += 0.04;
                    }
                    conf_opt = Some(c.min(0.95));
                }
            }
            if let Some(conf) = conf_opt {
                let label = if !e.preview.is_empty() {
                    e.preview.clone()
                } else {
                    format!("窗体水印（{}）", e.meta.name)
                };
                let mut parts: Vec<String> = vec!["窗体对象".to_string()];
                if e.any_explicit {
                    parts.push("带水印标记".to_string());
                }
                if e.any_rotated {
                    parts.push("旋转".to_string());
                }
                if e.any_light {
                    parts.push("浅色/半透明".to_string());
                }
                if repeated {
                    parts.push(format!("每页最多 {} 处", max_occ_page));
                }
                parts.push(format!("覆盖 {}/{} 页", pages_n, page_count));
                candidates.push(WatermarkCandidate {
                    id,
                    kind: "xobject".to_string(),
                    label,
                    detail: format!("窗体水印 · {}", parts.join(" · ")),
                    pages: pages_vec,
                    occurrences: e.occurrences,
                    confidence: conf,
                    auto_selected: conf >= 0.60,
                    removable: true,
                });
            }
        } else if e.meta.is_image {
            let name_wm = looks_like_watermark(&e.meta.name);
            let mut conf_opt: Option<f32> = None;
            if name_wm {
                conf_opt = Some(0.82);
            } else if e.any_small_image
                && ((e.min_alpha < 0.85 && (multipage || repeated)) || max_occ_page >= 3)
            {
                conf_opt = Some(if multipage && repeated { 0.74 } else { 0.64 });
            }
            if let Some(conf) = conf_opt {
                let dims = if e.meta.width > 0.0 && e.meta.height > 0.0 {
                    format!(
                        " · 原图 {:.0}×{:.0}px",
                        e.meta.width, e.meta.height
                    )
                } else {
                    String::new()
                };
                let mut parts: Vec<String> = vec![format!("图片对象{}", dims)];
                if e.min_alpha < 0.95 {
                    parts.push(format!("透明度 {:.0}%", e.min_alpha * 100.0));
                }
                if repeated {
                    parts.push(format!("每页最多 {} 处", max_occ_page));
                }
                parts.push(format!("覆盖 {}/{} 页", pages_n, page_count));
                candidates.push(WatermarkCandidate {
                    id,
                    kind: "image".to_string(),
                    label: format!("图片水印（{}）", e.meta.name),
                    detail: parts.join(" · "),
                    pages: pages_vec,
                    occurrences: e.occurrences,
                    confidence: conf,
                    auto_selected: conf >= 0.72,
                    removable: true,
                });
            }
        }
    }

    // ---- 4. 批注 / 图章水印 ----
    let mut ann_groups: HashMap<String, AnnAccum> = HashMap::new();
    for page in page_datas {
        for a in &page.annotations {
            let entry = ann_groups
                .entry(a.candidate_id.clone())
                .or_insert_with(|| AnnAccum {
                    subtype: a.subtype.clone(),
                    display: a.display.clone(),
                    explicit: a.explicit,
                    keyword: a.keyword,
                    strong_keyword: a.strong_keyword,
                    pages: BTreeSet::new(),
                    occurrences: 0,
                });
            if entry.display.trim().is_empty() && !a.display.trim().is_empty() {
                entry.display = a.display.clone();
            }
            entry.pages.insert(page.page_number);
            entry.occurrences += 1;
        }
    }
    for (id, e) in ann_groups {
        let pages_n = e.pages.len() as u32;
        let multipage = pages_n >= 2;
        let eligible = e.explicit || e.strong_keyword || (e.keyword && multipage);
        if !eligible {
            continue;
        }
        let subtype_is_wm = e.subtype.eq_ignore_ascii_case("Watermark");
        let subtype_is_stamp = e.subtype.eq_ignore_ascii_case("Stamp");
        let conf: f32 = if e.explicit {
            0.99
        } else if subtype_is_stamp {
            0.84
        } else {
            0.78
        };
        let label = if !e.display.trim().is_empty() {
            format!("批注：{}", preview_text(&e.display))
        } else if subtype_is_wm || e.explicit {
            "水印批注".to_string()
        } else {
            format!("{} 批注", e.subtype)
        };
        let detail = format!(
            "批注对象（{}）· 覆盖 {}/{} 页",
            e.subtype, pages_n, page_count
        );
        candidates.push(WatermarkCandidate {
            id,
            kind: "annotation".to_string(),
            label,
            detail,
            pages: e.pages.into_iter().collect(),
            occurrences: e.occurrences,
            confidence: conf,
            auto_selected: conf >= 0.75,
            removable: true,
        });
    }

    candidates.sort_by(|a, b| {
        kind_priority(&a.kind)
            .cmp(&kind_priority(&b.kind))
            .then_with(|| b.occurrences.cmp(&a.occurrences))
            .then_with(|| b.pages.len().cmp(&a.pages.len()))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates
}

// ---------------------------------------------------------------------------
// 原地删除
// ---------------------------------------------------------------------------

fn remove_selected_in_doc(
    doc: &mut Document,
    selected: &HashSet<String>,
) -> Result<WatermarkRemovalOutcome, String> {
    let pages: Vec<(u32, ObjectId)> = doc.get_pages().into_iter().collect();
    let mut stats = RemovalStats {
        removed_candidates: selected.len(),
        removed_occurrences: 0,
        modified_pages: 0,
        removed_texts: Vec::new(),
        affected_pages: BTreeSet::new(),
        warnings: Vec::new(),
    };

    for (page_no, page_id) in pages {
        let plan = match plan_page_removal(doc, page_id, selected) {
            Ok(p) => p,
            Err(e) => {
                stats
                    .warnings
                    .push(format!("第 {} 页处理跳过: {}", page_no, e));
                continue;
            }
        };
        if plan.new_content.is_none() && plan.annots_update.is_none() {
            continue;
        }
        apply_page_plan(doc, page_id, &plan)?;
        stats.modified_pages += 1;
        stats.affected_pages.insert(page_no);
        stats.removed_occurrences += plan.removed_occurrences;
        stats.removed_texts.extend(plan.removed_texts);
    }

    // 去重并限制清理文本数量，避免特别大的注释文本进入索引清理
    let mut seen_texts: HashSet<String> = HashSet::new();
    let mut removed_texts: Vec<String> = Vec::new();
    for t in stats.removed_texts {
        let trimmed = t.trim().to_string();
        if trimmed.is_empty() || trimmed.chars().count() > 200 {
            continue;
        }
        if seen_texts.insert(trimmed.clone()) {
            removed_texts.push(trimmed);
        }
    }

    Ok(WatermarkRemovalOutcome {
        removed_candidates: stats.removed_candidates,
        removed_occurrences: stats.removed_occurrences,
        modified_pages: stats.modified_pages,
        warnings: stats.warnings,
        removed_texts,
        affected_pages: stats.affected_pages.into_iter().collect(),
    })
}

fn plan_page_removal(
    doc: &Document,
    page_id: ObjectId,
    selected: &HashSet<String>,
) -> Result<PageRemovalPlan, String> {
    let resource_dicts = collect_page_resource_dicts(doc, page_id);
    let resources = build_resources(doc, &resource_dicts);
    let ops = load_page_operations(doc, page_id)?;
    let mut visited = HashSet::new();
    let parsed = parse_operations(
        doc,
        &ops,
        &resources,
        GState::default(),
        0,
        &mut visited,
        &resource_dicts,
    );

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut remove_indices: HashSet<usize> = HashSet::new();
    let mut removed_occurrences: u32 = 0;
    let mut removed_texts: Vec<String> = Vec::new();

    for t in &parsed.text_objects {
        if selected.contains(&t.candidate_id) {
            ranges.push((t.start, t.end));
            removed_occurrences += 1;
            if !t.text.trim().is_empty() {
                removed_texts.push(t.text.trim().to_string());
            }
        }
    }
    for a in &parsed.artifact_blocks {
        if selected.contains(&a.candidate_id) {
            ranges.push((a.start, a.end));
            removed_occurrences += 1;
            if !a.text.trim().is_empty() {
                removed_texts.push(a.text.trim().to_string());
            }
        }
    }
    for d in &parsed.xobject_draws {
        let candidate_id = xobject_candidate_id(d.meta.id);
        if selected.contains(&candidate_id) {
            let inside_selected_range = ranges
                .iter()
                .any(|(s, e)| d.op_index >= *s && d.op_index <= *e);
            if !inside_selected_range {
                remove_indices.insert(d.op_index);
                removed_occurrences += 1;
            }
        }
    }

    let mut new_content: Option<Vec<u8>> = None;
    if !ranges.is_empty() || !remove_indices.is_empty() {
        let filtered: Vec<Operation> = ops
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                if remove_indices.contains(i) {
                    return false;
                }
                !ranges.iter().any(|(s, e)| *i >= *s && *i <= *e)
            })
            .map(|(_, op)| (*op).clone())
            .collect();
        let content = Content { operations: filtered };
        let bytes = content
            .encode()
            .map_err(|e| format!("编码页面内容流失败: {}", e))?;
        new_content = Some(bytes);
    }

    let (annots_update, ann_removed, ann_texts) =
        plan_annotation_removal(doc, page_id, &resource_dicts, selected)?;
    removed_occurrences += ann_removed;
    removed_texts.extend(ann_texts);

    Ok(PageRemovalPlan {
        new_content,
        annots_update,
        removed_occurrences,
        removed_texts,
    })
}

fn plan_annotation_removal<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    resource_dicts: &[&'a Dictionary],
    selected: &HashSet<String>,
) -> Result<(Option<AnnotsUpdate>, u32, Vec<String>), String> {
    let page_dict = match doc.get_dictionary(page_id) {
        Ok(d) => d,
        Err(_) => return Ok((None, 0, Vec::new())),
    };
    let annots_obj = match page_dict.get(b"Annots") {
        Ok(o) => o,
        Err(_) => return Ok((None, 0, Vec::new())),
    };
    let (array, indirect_id) = match annots_obj {
        Object::Array(arr) => (arr.clone(), None),
        Object::Reference(id) => match doc.get_object(*id).ok().and_then(|o| o.as_array().ok()) {
            Some(arr) => (arr.clone(), Some(*id)),
            None => return Ok((None, 0, Vec::new())),
        },
        _ => return Ok((None, 0, Vec::new())),
    };

    let mut kept: Vec<Object> = Vec::new();
    let mut removed_count: u32 = 0;
    let mut removed_texts: Vec<String> = Vec::new();

    for item in array {
        let info_opt = match &item {
            Object::Dictionary(d) => inspect_annotation(doc, d, resource_dicts),
            Object::Reference(id) => doc
                .get_dictionary(*id)
                .ok()
                .and_then(|d| inspect_annotation(doc, d, resource_dicts)),
            _ => None,
        };
        if let Some(info) = info_opt {
            if selected.contains(&info.candidate_id) {
                removed_count += 1;
                if !info.display.trim().is_empty() {
                    removed_texts.push(info.display.trim().to_string());
                }
                continue;
            }
        }
        kept.push(item);
    }

    if removed_count == 0 {
        return Ok((None, 0, Vec::new()));
    }
    let update = match indirect_id {
        Some(id) => AnnotsUpdate::IndirectArray(id, kept),
        None => AnnotsUpdate::PageArray(kept),
    };
    Ok((Some(update), removed_count, removed_texts))
}

fn apply_page_plan(
    doc: &mut Document,
    page_id: ObjectId,
    plan: &PageRemovalPlan,
) -> Result<(), String> {
    if let Some(bytes) = &plan.new_content {
        doc.change_page_content(page_id, bytes.clone())
            .map_err(|e| format!("替换页面内容流失败: {}", e))?;
    }
    if let Some(update) = &plan.annots_update {
        match update {
            AnnotsUpdate::PageArray(kept) => {
                let page_dict = doc
                    .get_dictionary_mut(page_id)
                    .map_err(|e| format!("获取页面字典失败: {}", e))?;
                if kept.is_empty() {
                    let _ = page_dict.remove(b"Annots");
                } else {
                    page_dict.set(b"Annots".to_vec(), Object::Array(kept.clone()));
                }
            }
            AnnotsUpdate::IndirectArray(arr_id, kept) => {
                let obj = doc
                    .get_object_mut(*arr_id)
                    .map_err(|e| format!("获取批注数组对象失败: {}", e))?;
                *obj = Object::Array(kept.clone());
            }
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Stream, StringFormat};
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempPdf(PathBuf);

    impl Drop for TempPdf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn obj_name(value: &str) -> Object {
        Object::Name(value.as_bytes().to_vec())
    }

    fn obj_int(value: i64) -> Object {
        Object::Integer(value)
    }

    fn obj_real(value: f32) -> Object {
        Object::Real(value)
    }

    fn obj_text(value: &str) -> Object {
        Object::String(value.as_bytes().to_vec(), StringFormat::Literal)
    }

    fn dict(entries: Vec<(&str, Object)>) -> Dictionary {
        let mut d = Dictionary::new();
        for (key, value) in entries {
            d.set(key.as_bytes().to_vec(), value);
        }
        d
    }

    fn op(operator: &str, operands: Vec<Object>) -> Operation {
        Operation::new(operator, operands)
    }

    fn content_ops(ops: Vec<Operation>) -> Vec<u8> {
        Content { operations: ops }.encode().expect("encode content")
    }

    fn make_resource_dict(doc: &mut Document, font_id: ObjectId, xobjects: Vec<(&str, ObjectId)>) -> ObjectId {
        let mut font_map = Dictionary::new();
        font_map.set("F1".as_bytes().to_vec(), Object::Reference(font_id));
        let mut entries = vec![("Font", Object::Dictionary(font_map))];
        if !xobjects.is_empty() {
            let mut xmap = Dictionary::new();
            for (name, id) in xobjects {
                xmap.set(name.as_bytes().to_vec(), Object::Reference(id));
            }
            entries.push(("XObject", Object::Dictionary(xmap)));
        }
        doc.add_object(Object::Dictionary(dict(entries)))
    }

    fn add_page(
        doc: &mut Document,
        pages_id: ObjectId,
        resources_id: ObjectId,
        ops: Vec<Operation>,
        annots: Option<Vec<Object>>,
    ) -> ObjectId {
        let content_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            content_ops(ops),
        )));
        let mut entries = vec![
            ("Type", obj_name("Page")),
            ("Parent", Object::Reference(pages_id)),
            (
                "MediaBox",
                Object::Array(vec![obj_int(0), obj_int(0), obj_int(595), obj_int(842)]),
            ),
            ("Resources", Object::Reference(resources_id)),
            ("Contents", Object::Reference(content_id)),
        ];
        if let Some(annots) = annots {
            entries.push(("Annots", Object::Array(annots)));
        }
        doc.add_object(Object::Dictionary(dict(entries)))
    }

    fn finish_doc(doc: &mut Document, pages_id: ObjectId, page_ids: Vec<ObjectId>) {
        let kids: Vec<Object> = page_ids.iter().map(|id| Object::Reference(*id)).collect();
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dict(vec![
                ("Type", obj_name("Pages")),
                ("Kids", Object::Array(kids)),
                ("Count", obj_int(page_ids.len() as i64)),
            ])),
        );
        let catalog_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Catalog")),
            ("Pages", Object::Reference(pages_id)),
        ])));
        doc.trailer.set(b"Root".to_vec(), Object::Reference(catalog_id));
    }

    fn save_temp(doc: &mut Document, tag: &str) -> TempPdf {
        let path = std::env::temp_dir().join(format!(
            "pdf-manager-watermark-test-{}-{}.pdf",
            tag,
            Uuid::new_v4()
        ));
        doc.save(&path).expect("save synthetic PDF");
        TempPdf(path)
    }

    fn watermark_ops(text: &str, size: f32, gray: f32, rotated: bool) -> Vec<Operation> {
        let mut ops = vec![
            op("q", vec![]),
            op("BT", vec![]),
            op("Tf", vec![obj_name("F1"), obj_real(size)]),
            op("g", vec![obj_real(gray)]),
        ];
        if rotated {
            ops.push(op(
                "Tm",
                vec![
                    obj_real(0.7071),
                    obj_real(0.7071),
                    obj_real(-0.7071),
                    obj_real(0.7071),
                    obj_real(100.0),
                    obj_real(280.0),
                ],
            ));
        } else {
            ops.push(op(
                "Tm",
                vec![
                    obj_real(1.0),
                    obj_real(0.0),
                    obj_real(0.0),
                    obj_real(1.0),
                    obj_real(100.0),
                    obj_real(280.0),
                ],
            ));
        }
        ops.push(op("Tj", vec![obj_text(text)]));
        ops.push(op("ET", vec![]));
        ops.push(op("Q", vec![]));
        ops
    }

    fn body_ops(text: &str) -> Vec<Operation> {
        vec![
            op("BT", vec![]),
            op("Tf", vec![obj_name("F1"), obj_real(12.0)]),
            op("g", vec![obj_real(0.0)]),
            op(
                "Tm",
                vec![
                    obj_real(1.0),
                    obj_real(0.0),
                    obj_real(0.0),
                    obj_real(1.0),
                    obj_real(72.0),
                    obj_real(760.0),
                ],
            ),
            op("Tj", vec![obj_text(text)]),
            op("ET", vec![]),
        ]
    }

    fn page_contains_text(doc: &Document, page_id: ObjectId, needle: &str) -> bool {
        let ops = match load_page_operations(doc, page_id) {
            Ok(o) => o,
            Err(_) => return false,
        };
        ops.iter().any(|op| {
            op.operands.iter().any(|operand| match operand {
                Object::String(bytes, _) => String::from_utf8_lossy(bytes).contains(needle),
                Object::Array(items) => items.iter().any(|item| match item {
                    Object::String(bytes, _) => String::from_utf8_lossy(bytes).contains(needle),
                    _ => false,
                }),
                _ => false,
            })
        })
    }

    fn page_has_do_operator(doc: &Document, page_id: ObjectId, xobject_name: &str) -> bool {
        let ops = match load_page_operations(doc, page_id) {
            Ok(o) => o,
            Err(_) => return false,
        };
        ops.iter().any(|op| {
            if op.operator != "Do" {
                return false;
            }
            matches!(op.operands.first(), Some(Object::Name(bytes)) if bytes.as_slice() == xobject_name.as_bytes())
        })
    }

    fn one_page_doc(ops: Vec<Operation>, annots: Option<Vec<Object>>) -> (Document, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));
        let resources_id = make_resource_dict(&mut doc, font_id, vec![]);
        let page_id = add_page(&mut doc, pages_id, resources_id, ops, annots);
        finish_doc(&mut doc, pages_id, vec![page_id]);
        (doc, page_id)
    }

    #[test]
    fn keyword_and_normalize_helpers() {
        assert!(contains_watermark_keyword("仅供内部使用"));
        assert!(contains_watermark_keyword("CONFIDENTIAL"));
        assert!(!contains_watermark_keyword("普通正文内容"));
        assert_eq!(normalize_text("  Confidential \n Copy "), "confidential copy");
        assert_eq!(preview_text("机密"), "机密");
    }

    #[test]
    fn body_text_only_is_not_flagged() {
        let (mut doc, _page_id) = one_page_doc(body_ops("BODY TEXT ONLY"), None);
        let temp = save_temp(&mut doc, "body-only");
        let analysis = detect_watermarks(&temp.0).expect("detect");
        assert!(
            analysis.candidates.is_empty(),
            "normal body text must not be treated as watermark: {:?}",
            analysis.candidates
        );
    }

    #[test]
    fn detect_and_remove_rotated_text_watermark() {
        let mut ops = watermark_ops("CONFIDENTIAL", 48.0, 0.8, true);
        ops.extend(body_ops("BODY TEXT KEEP"));
        let (mut doc, _page_id) = one_page_doc(ops, None);
        let temp = save_temp(&mut doc, "text");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "text")
            .expect("rotated text watermark candidate");
        assert!(candidate.label.contains("CONFIDENTIAL"));
        assert_eq!(candidate.pages, vec![1]);
        assert!(candidate.occurrences >= 1);
        assert!(candidate.confidence >= 0.6);
        let id = candidate.id.clone();

        let outcome = remove_watermarks_in_place(&temp.0, &[id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);
        assert!(outcome.removed_occurrences >= 1);
        assert_eq!(outcome.modified_pages, 1);
        assert_eq!(outcome.affected_pages, vec![1]);

        let reloaded = Document::load(&temp.0).expect("reload");
        let page_id = *reloaded.get_pages().get(&1).expect("page 1");
        assert!(!page_contains_text(&reloaded, page_id, "CONFIDENTIAL"));
        assert!(page_contains_text(&reloaded, page_id, "BODY TEXT KEEP"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != id));
        assert!(after.candidates.iter().all(|c| c.kind != "text"));
    }

    #[test]
    fn detect_and_remove_watermark_annotation() {
        // 构建带 Watermark 批注的单页 PDF
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));
        let resources_id = make_resource_dict(&mut doc, font_id, vec![]);
        let annot_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Annot")),
            ("Subtype", obj_name("Watermark")),
            ("Rect", Object::Array(vec![obj_int(100), obj_int(100), obj_int(500), obj_int(300)])),
            ("Contents", obj_text("DRAFT")),
            ("Name", obj_name("Watermark")),
        ])));
        let page_id = add_page(
            &mut doc,
            pages_id,
            resources_id,
            body_ops("BODY TEXT KEEP"),
            Some(vec![Object::Reference(annot_id)]),
        );
        finish_doc(&mut doc, pages_id, vec![page_id]);
        let temp = save_temp(&mut doc, "annot");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "annotation")
            .expect("annotation watermark candidate");
        assert!(candidate.label.contains("DRAFT"));
        let id = candidate.id.clone();

        let outcome = remove_watermarks_in_place(&temp.0, &[id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);
        assert_eq!(outcome.removed_occurrences, 1);

        let reloaded = Document::load(&temp.0).expect("reload");
        let page_id = *reloaded.get_pages().get(&1).expect("page 1");
        let has_annots = reloaded
            .get_dictionary(page_id)
            .ok()
            .and_then(|d| d.get(b"Annots").ok())
            .is_some();
        assert!(!has_annots, "watermark annotation should be removed");
        assert!(page_contains_text(&reloaded, page_id, "BODY TEXT KEEP"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.is_empty(), "no candidates expected: {:?}", after.candidates);
    }

    #[test]
    fn detect_and_remove_artifact_watermark_layer() {
        let mut ops = vec![
            op(
                "BDC",
                vec![
                    obj_name("Artifact"),
                    Object::Dictionary(dict(vec![("Subtype", obj_name("Watermark"))])),
                ],
            ),
        ];
        ops.extend(watermark_ops("SAMPLE", 36.0, 0.85, true));
        ops.push(op("EMC", vec![]));
        ops.extend(body_ops("BODY TEXT KEEP"));
        let (mut doc, _page_id) = one_page_doc(ops, None);
        let temp = save_temp(&mut doc, "artifact");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "artifact")
            .expect("artifact watermark candidate");
        assert!(candidate.label.contains("SAMPLE"));
        let id = candidate.id.clone();

        let outcome = remove_watermarks_in_place(&temp.0, &[id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);
        assert!(outcome.affected_pages.contains(&1));

        let reloaded = Document::load(&temp.0).expect("reload");
        let page_id = *reloaded.get_pages().get(&1).expect("page 1");
        assert!(!page_contains_text(&reloaded, page_id, "SAMPLE"));
        assert!(page_contains_text(&reloaded, page_id, "BODY TEXT KEEP"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != id));
    }

    #[test]
    fn artifact_watermark_shows_text_inside_form_xobject() {
        // 复现真实合同水印：/Artifact <</Subtype /Watermark>> BDC ... /Fm0 Do EMC，
        // 水印文字在 Form XObject 内，字体编码为 UniGB-UTF16-H。
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type0")),
            ("BaseFont", obj_name("SimSun")),
            ("Encoding", obj_name("UniGB-UTF16-H")),
        ])));

        let text = "仅供测试使用";
        let encoded: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| unit.to_be_bytes())
            .collect();
        let form_ops = vec![
            op("BT", vec![]),
            op(
                "Tf",
                vec![obj_name("SimSun"), obj_real(24.0)],
            ),
            op(
                "Tj",
                vec![Object::String(encoded, StringFormat::Hexadecimal)],
            ),
            op("ET", vec![]),
        ];
        let mut form_font_map = Dictionary::new();
        form_font_map.set("SimSun".as_bytes().to_vec(), Object::Reference(font_id));
        let form_id = doc.add_object(Object::Stream(Stream::new(
            dict(vec![
                ("Type", obj_name("XObject")),
                ("Subtype", obj_name("Form")),
                (
                    "BBox",
                    Object::Array(vec![obj_int(0), obj_int(-24), obj_int(600), obj_int(8)]),
                ),
                (
                    "Resources",
                    Object::Dictionary(dict(vec![("Font", Object::Dictionary(form_font_map))])),
                ),
            ]),
            content_ops(form_ops),
        )));

        let mut xobj_map = Dictionary::new();
        xobj_map.set("Fm0".as_bytes().to_vec(), Object::Reference(form_id));
        let resources_id = doc.add_object(Object::Dictionary(dict(vec![(
            "XObject",
            Object::Dictionary(xobj_map),
        )])));
        let page_ops = vec![
            op(
                "BDC",
                vec![
                    obj_name("Artifact"),
                    Object::Dictionary(dict(vec![("Subtype", obj_name("Watermark"))])),
                ],
            ),
            op("q", vec![]),
            op("Do", vec![obj_name("Fm0")]),
            op("Q", vec![]),
            op("EMC", vec![]),
        ];
        let page_id = add_page(&mut doc, pages_id, resources_id, page_ops, None);
        finish_doc(&mut doc, pages_id, vec![page_id]);
        let temp = save_temp(&mut doc, "artifact-form");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "artifact")
            .expect("artifact watermark candidate");
        assert!(
            candidate.label.contains(text),
            "label should show decoded watermark text, got: {}",
            candidate.label
        );
        assert!(
            candidate.detail.contains("水印文字"),
            "detail should describe extracted text, got: {}",
            candidate.detail
        );
        let id = candidate.id.clone();

        let outcome = remove_watermarks_in_place(&temp.0, &[id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);

        let reloaded = Document::load(&temp.0).expect("reload after removal");
        let reloaded_page = *reloaded.get_pages().get(&1).expect("page 1");
        assert!(!page_has_do_operator(&reloaded, reloaded_page, "Fm0"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != id));
    }

    #[test]
    fn decode_gbk_euc_h_watermark_text() {
        let mut resources = ParsedResources::empty();
        resources
            .font_encoding_names
            .insert(b"KSPF1".to_vec(), "GBK-EUC-H".to_string());
        let (bytes, _, had_errors) = encoding_rs::GBK.encode("仅供测试使用");
        assert!(!had_errors);
        let decoded = decode_show_bytes(bytes.as_ref(), b"KSPF1", &resources);
        assert_eq!(decoded, "仅供测试使用");
    }

    #[test]
    fn save_rewritten_pdf_clears_stale_incremental_trailer() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));
        let resources_id = make_resource_dict(&mut doc, font_id, vec![]);
        let page_id = add_page(&mut doc, pages_id, resources_id, body_ops("KEEP ME"), None);
        finish_doc(&mut doc, pages_id, vec![page_id]);

        // 模拟增量更新文件 trailer 中残留的旧偏移与 xref 流参数
        doc.trailer.set(b"Prev".to_vec(), obj_int(123456));
        doc.trailer.set(b"XRefStm".to_vec(), obj_int(654321));
        doc.trailer.set(
            b"DecodeParms".to_vec(),
            Object::Dictionary(dict(vec![("Predictor", obj_int(12))])),
        );

        let suffix = Uuid::new_v4();
        let raw_path = std::env::temp_dir().join(format!(
            "pdf-manager-watermark-test-raw-prev-{}.pdf",
            suffix
        ));
        let clean_path = std::env::temp_dir().join(format!(
            "pdf-manager-watermark-test-clean-prev-{}.pdf",
            suffix
        ));

        // 保留旧字段直接保存会复现线上失败
        let raw_file = doc.save(&raw_path).expect("raw save");
        drop(raw_file);
        assert!(
            Document::load(&raw_path).is_err(),
            "stale /Prev should make saved PDF unreadable"
        );

        save_rewritten_pdf(&mut doc, &clean_path).expect("sanitized save");
        let reloaded = Document::load(&clean_path).expect("reload sanitized PDF");
        assert_eq!(reloaded.get_pages().len(), 1);
        assert!(reloaded.trailer.get(b"Prev").is_err());
        assert!(reloaded.trailer.get(b"XRefStm").is_err());
        assert!(reloaded.trailer.get(b"DecodeParms").is_err());

        let _ = std::fs::remove_file(&raw_path);
        let _ = std::fs::remove_file(&clean_path);
    }

    #[test]
    fn detect_and_remove_form_xobject_watermark() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));

        let mut form_font_map = Dictionary::new();
        form_font_map.set("F1".as_bytes().to_vec(), Object::Reference(font_id));
        let form_ops = watermark_ops("DRAFT COPY", 36.0, 0.85, true);
        let form_id = doc.add_object(Object::Stream(Stream::new(
            dict(vec![
                ("Type", obj_name("XObject")),
                ("Subtype", obj_name("Form")),
                (
                    "BBox",
                    Object::Array(vec![obj_int(0), obj_int(0), obj_int(400), obj_int(120)]),
                ),
                ("Resources", Object::Dictionary(dict(vec![("Font", Object::Dictionary(form_font_map))]))),
            ]),
            content_ops(form_ops),
        )));

        let resources_id = make_resource_dict(&mut doc, font_id, vec![("XWm", form_id)]);
        let mut page_ops = vec![
            op("q", vec![]),
            op("cm", vec![obj_real(1.0), obj_real(0.0), obj_real(0.0), obj_real(1.0), obj_real(80.0), obj_real(400.0)]),
            op("Do", vec![obj_name("XWm")]),
            op("Q", vec![]),
        ];
        page_ops.extend(body_ops("BODY TEXT KEEP"));
        let page_id = add_page(&mut doc, pages_id, resources_id, page_ops, None);
        finish_doc(&mut doc, pages_id, vec![page_id]);
        let temp = save_temp(&mut doc, "form");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "xobject")
            .expect("form xobject watermark candidate");
        let expected_id = xobject_candidate_id(form_id);
        assert_eq!(candidate.id, expected_id);
        assert!(candidate.label.to_lowercase().contains("draft"));

        let outcome = remove_watermarks_in_place(&temp.0, &[expected_id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);
        assert!(outcome.removed_occurrences >= 1);
        assert_eq!(outcome.affected_pages, vec![1]);

        let reloaded = Document::load(&temp.0).expect("reload");
        let reloaded_page = *reloaded.get_pages().get(&1).expect("page 1");
        assert!(!page_has_do_operator(&reloaded, reloaded_page, "XWm"));
        assert!(page_contains_text(&reloaded, reloaded_page, "BODY TEXT KEEP"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != expected_id));
    }

    #[test]
    fn detect_and_remove_repeated_image_watermark() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));
        let image_id = doc.add_object(Object::Stream(Stream::new(
            dict(vec![
                ("Type", obj_name("XObject")),
                ("Subtype", obj_name("Image")),
                ("Width", obj_int(1)),
                ("Height", obj_int(1)),
                ("ColorSpace", obj_name("DeviceGray")),
                ("BitsPerComponent", obj_int(8)),
            ]),
            vec![128u8],
        )));
        let resources_id = make_resource_dict(&mut doc, font_id, vec![("ImLogo", image_id)]);
        let mut page_ops = Vec::new();
        for x in [80.0f32, 180.0, 280.0] {
            page_ops.push(op("q", vec![]));
            page_ops.push(op(
                "cm",
                vec![obj_real(24.0), obj_real(0.0), obj_real(0.0), obj_real(24.0), obj_real(x), obj_real(100.0)],
            ));
            page_ops.push(op("Do", vec![obj_name("ImLogo")]));
            page_ops.push(op("Q", vec![]));
        }
        page_ops.extend(body_ops("BODY TEXT KEEP"));
        let page_id = add_page(&mut doc, pages_id, resources_id, page_ops, None);
        finish_doc(&mut doc, pages_id, vec![page_id]);
        let temp = save_temp(&mut doc, "image");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "image")
            .expect("repeated image watermark candidate");
        let expected_id = xobject_candidate_id(image_id);
        assert_eq!(candidate.id, expected_id);
        assert_eq!(candidate.occurrences, 3);
        assert_eq!(candidate.pages, vec![1]);

        let outcome = remove_watermarks_in_place(&temp.0, &[expected_id.clone()]).expect("remove");
        assert_eq!(outcome.removed_candidates, 1);
        assert_eq!(outcome.removed_occurrences, 3);

        let reloaded = Document::load(&temp.0).expect("reload");
        let reloaded_page = *reloaded.get_pages().get(&1).expect("page 1");
        assert!(!page_has_do_operator(&reloaded, reloaded_page, "ImLogo"));
        assert!(page_contains_text(&reloaded, reloaded_page, "BODY TEXT KEEP"));

        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != expected_id));
    }

    #[test]
    fn multipage_watermark_groups_and_removes_across_pages() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(Object::Dictionary(dict(vec![
            ("Type", obj_name("Font")),
            ("Subtype", obj_name("Type1")),
            ("BaseFont", obj_name("Helvetica")),
            ("Encoding", obj_name("WinAnsiEncoding")),
        ])));
        let resources_id = make_resource_dict(&mut doc, font_id, vec![]);
        let mut page_ids = Vec::new();
        for _ in 0..2 {
            let mut ops = watermark_ops("SECRET", 48.0, 0.8, true);
            ops.extend(body_ops("BODY TEXT KEEP"));
            page_ids.push(add_page(&mut doc, pages_id, resources_id, ops, None));
        }
        finish_doc(&mut doc, pages_id, page_ids.clone());
        let temp = save_temp(&mut doc, "multipage");

        let analysis = detect_watermarks(&temp.0).expect("detect");
        let candidate = analysis
            .candidates
            .iter()
            .find(|c| c.kind == "text")
            .expect("multipage text watermark candidate");
        assert_eq!(candidate.pages, vec![1, 2]);
        assert_eq!(candidate.occurrences, 2);
        assert!(candidate.detail.contains("覆盖 2/2 页"));
        let id = candidate.id.clone();

        let outcome = remove_watermarks_in_place(&temp.0, &[id.clone()]).expect("remove");
        assert_eq!(outcome.modified_pages, 2);
        assert_eq!(outcome.affected_pages, vec![1, 2]);
        assert_eq!(outcome.removed_occurrences, 2);

        let reloaded = Document::load(&temp.0).expect("reload");
        for page_no in [1u32, 2u32] {
            let pid = *reloaded.get_pages().get(&page_no).expect("page exists");
            assert!(!page_contains_text(&reloaded, pid, "SECRET"));
            assert!(page_contains_text(&reloaded, pid, "BODY TEXT KEEP"));
        }
        let after = detect_watermarks(&temp.0).expect("detect after");
        assert!(after.candidates.iter().all(|c| c.id != id));
    }

    #[test]
    fn unknown_candidate_id_is_rejected_without_touching_file() {
        let mut ops = watermark_ops("CONFIDENTIAL", 48.0, 0.8, true);
        ops.extend(body_ops("BODY TEXT KEEP"));
        let (mut doc, _page_id) = one_page_doc(ops, None);
        let temp = save_temp(&mut doc, "invalid-id");
        let original = std::fs::read(&temp.0).expect("read original");

        let err = remove_watermarks_in_place(&temp.0, &["txt:0000000000000000".to_string()])
            .expect_err("unknown candidate must be rejected");
        assert!(err.contains("失效") || err.contains("未找到"));
        let current = std::fs::read(&temp.0).expect("read after");
        assert_eq!(original, current, "original file must remain untouched");

        let still = detect_watermarks(&temp.0).expect("detect still");
        assert!(still.candidates.iter().any(|c| c.kind == "text"));
    }
}
