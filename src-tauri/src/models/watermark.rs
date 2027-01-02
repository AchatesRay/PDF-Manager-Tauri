use serde::{Deserialize, Serialize};

/// 「忽略整个 PDF」在 ignored_watermarks 表中的候选 ID 哨兵值。
/// kind 固定为 `pdf`；一个 PDF 只有这一条记录，恢复时连同该 PDF 的候选忽略记录一起清除。
pub const PDF_IGNORE_CANDIDATE_ID: &str = "__pdf__";

/// 一处可确认删除的水印候选（同一候选可能跨多页出现多次）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkCandidate {
    /// 稳定候选 ID；删除时按此 ID 复检并移除
    pub id: String,
    /// 类型：text / artifact / annotation / xobject / image
    pub kind: String,
    /// 简短标题（水印文字或对象说明）
    pub label: String,
    /// 识别依据与样式说明
    pub detail: String,
    /// 涉及页码（从 1 开始）
    pub pages: Vec<u32>,
    /// 总出现次数
    pub occurrences: u32,
    /// 置信度 0~1
    pub confidence: f32,
    /// 默认是否勾选
    pub auto_selected: bool,
    /// 是否支持无损删除
    pub removable: bool,
}

/// 单个 PDF 的水印检测报告
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkReport {
    pub pdf_id: i64,
    pub filename: String,
    pub page_count: u32,
    /// 过滤掉已忽略候选之后的待处理水印
    pub candidates: Vec<WatermarkCandidate>,
    /// 本次检测到但已被用户忽略的数量（不再提示）
    pub ignored_count: u32,
    pub notes: Vec<String>,
}

/// 用户忽略的水印候选（持久化记录，后续扫描不再提示）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IgnoredWatermark {
    pub pdf_id: i64,
    pub candidate_id: String,
    pub kind: String,
    pub label: String,
    pub filename: String,
    pub created_at: String,
}

/// 原地删除水印的返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkRemovalResult {
    pub pdf_id: i64,
    pub removed_candidates: usize,
    pub removed_occurrences: u32,
    pub modified_pages: u32,
    pub cleared_index_pages: u32,
    pub warnings: Vec<String>,
}
