use serde::{Deserialize, Serialize};

use crate::services::search_service::SearchResult;

/// 索引模式（已解析，不含 auto）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexMode {
    Full,
    KeyPage,
    /// 采购内容模式：先定位采购段（报价/清单表 + 技术规范/需求），只 OCR 采购页与首页窗口。
    Procurement,
}

impl std::fmt::Display for IndexMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexMode::Full => write!(f, "full"),
            IndexMode::KeyPage => write!(f, "key_page"),
            IndexMode::Procurement => write!(f, "procurement"),
        }
    }
}

impl std::str::FromStr for IndexMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(IndexMode::Full),
            "key_page" | "keypage" => Ok(IndexMode::KeyPage),
            "procurement" | "procure" => Ok(IndexMode::Procurement),
            other => Err(format!("未知索引模式: {}", other)),
        }
    }
}

/// 文档级索引状态。与旧的 `pdfs.status` 并存：
/// `status` 继续满足旧 UI / schema（pending/processing/done/error），
/// `index_state` 表达“关键页就绪但非全量”等真实语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    #[default]
    NotStarted,
    Analyzing,
    KeyPagesProcessing,
    KeyPagesReady,
    FullProcessing,
    FullReady,
    /// 采购内容模式定位/OCR 进行中。
    ProcurementProcessing,
    /// 采购内容模式已完成（已定位到采购段，可能仍有受预算限制的 pending_scan 页）。
    ProcurementReady,
    /// 采购内容模式未定位到任何采购段，全部扫描页保持 pending_scan，等待用户全量/手动选页。
    ProcurementUnlocated,
    PartialError,
    Cancelled,
}

impl IndexState {
    pub fn as_str(&self) -> &'static str {
        match self {
            IndexState::NotStarted => "not_started",
            IndexState::Analyzing => "analyzing",
            IndexState::KeyPagesProcessing => "key_pages_processing",
            IndexState::KeyPagesReady => "key_pages_ready",
            IndexState::FullProcessing => "full_processing",
            IndexState::FullReady => "full_ready",
            IndexState::ProcurementProcessing => "procurement_processing",
            IndexState::ProcurementReady => "procurement_ready",
            IndexState::ProcurementUnlocated => "procurement_unlocated",
            IndexState::PartialError => "partial_error",
            IndexState::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "analyzing" => IndexState::Analyzing,
            "key_pages_processing" => IndexState::KeyPagesProcessing,
            "key_pages_ready" => IndexState::KeyPagesReady,
            "full_processing" => IndexState::FullProcessing,
            "full_ready" => IndexState::FullReady,
            "procurement_processing" => IndexState::ProcurementProcessing,
            "procurement_ready" => IndexState::ProcurementReady,
            "procurement_unlocated" => IndexState::ProcurementUnlocated,
            "partial_error" => IndexState::PartialError,
            "cancelled" => IndexState::Cancelled,
            "not_started" => IndexState::NotStarted,
            _ => IndexState::NotStarted,
        }
    }
}

impl std::fmt::Display for IndexState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// 页面覆盖度状态。任何被跳过的页都必须如实落在 `Skipped/PendingScan`，
/// 不允许用 `ocr_status = 'done'` 伪装成已完成。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    #[default]
    Unindexed,
    Native,
    Ocr,
    Skipped,
    PendingScan,
    NeedsReview,
}

impl CoverageState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CoverageState::Unindexed => "unindexed",
            CoverageState::Native => "native",
            CoverageState::Ocr => "ocr",
            CoverageState::Skipped => "skipped",
            CoverageState::PendingScan => "pending_scan",
            CoverageState::NeedsReview => "needs_review",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "native" => CoverageState::Native,
            "ocr" => CoverageState::Ocr,
            "skipped" => CoverageState::Skipped,
            "pending_scan" => CoverageState::PendingScan,
            "needs_review" => CoverageState::NeedsReview,
            _ => CoverageState::Unindexed,
        }
    }
}

impl std::fmt::Display for CoverageState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// 页面文本来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextSource {
    #[default]
    None,
    Native,
    Ocr,
}

impl TextSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            TextSource::None => "none",
            TextSource::Native => "native",
            TextSource::Ocr => "ocr",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "native" => TextSource::Native,
            "ocr" => TextSource::Ocr,
            _ => TextSource::None,
        }
    }
}

impl std::fmt::Display for TextSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// 页面角色（合同/通用文档词典路由结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PageRole {
    Cover,
    Toc,
    Body,
    Signature,
    Attachment,
    Appendix,
    #[default]
    Unknown,
}

impl PageRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            PageRole::Cover => "cover",
            PageRole::Toc => "toc",
            PageRole::Body => "body",
            PageRole::Signature => "signature",
            PageRole::Attachment => "attachment",
            PageRole::Appendix => "appendix",
            PageRole::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "cover" => PageRole::Cover,
            "toc" => PageRole::Toc,
            "body" => PageRole::Body,
            "signature" => PageRole::Signature,
            "attachment" => PageRole::Attachment,
            "appendix" => PageRole::Appendix,
            _ => PageRole::Unknown,
        }
    }
}

impl std::fmt::Display for PageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// 索引工作线程发给前端的事件载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexProgress {
    pub pdf_id: i64,
    /// analyzing / key_pages_processing / procurement_processing / full_processing / done / error / cancelled
    pub phase: String,
    pub current: u32,
    pub total: u32,
    pub processed_pages: u32,
    pub total_pages: u32,
    pub status: String,
    pub message: Option<String>,
}

/// 覆盖度汇总（显式、可审计）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexCoverage {
    pub pdf_id: i64,
    pub filename: String,
    pub page_count: i32,
    pub index_mode: String,
    pub index_state: String,
    pub analysis_version: i32,
    pub total_pages: i32,
    pub indexed_pages: i32,
    pub native_pages: i32,
    pub ocr_pages: i32,
    pub skipped_pages: i32,
    pub pending_scan_pages: i32,
    pub needs_review_pages: i32,
    pub unindexed_pages: i32,
    pub key_pages: i32,
    /// 可搜索页 / 总页数（0~100）。
    pub searchable_percent: f32,
    /// 命中 OCR 的页 / 需要 OCR 的页（原生页不计入分母），0~100。
    pub ocr_coverage_percent: f32,
    pub notice: Option<String>,
    /// 仅采购模式填写：是否定位到至少一个采购段。
    pub procurement_located: Option<bool>,
    /// 仅采购模式填写：是否因预算上限提前停止，剩余扫描页保持 pending_scan。
    pub procurement_budget_limited: Option<bool>,
    /// 仅采购模式填写：本次生效的每份最多 OCR 页数（0 表示不限额）。
    pub procurement_max_pages: Option<u32>,
}

/// 关键页地图中的单页信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyPageInfo {
    pub page_number: i32,
    pub role: String,
    pub key_score: f32,
    pub reasons: Vec<String>,
    pub is_key: bool,
    pub coverage_state: String,
    pub text_source: String,
    pub section_path: Option<String>,
    pub printed_page: Option<i32>,
    pub char_count: i32,
    pub preview: Option<String>,
}

/// 结构树节点（目录/书签/标题解析结果）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocNodeInfo {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub node_type: String,
    pub title: String,
    pub level: i32,
    pub page_start: Option<i32>,
    pub page_end: Option<i32>,
    pub printed_page_start: Option<i32>,
}

/// 采购段摘要（供采购模式弹窗展示：锚点标题、页范围、段类型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcurementSegmentInfo {
    pub start_page: i32,
    pub end_page: i32,
    pub kind: String,
    pub kind_label: String,
    pub anchor_title: String,
    pub ocr_pages: i32,
}

/// 关键页地图响应（Phase 2 前端渲染用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyPageMap {
    pub pdf_id: i64,
    pub filename: String,
    pub page_count: i32,
    pub index_mode: String,
    pub index_state: String,
    pub coverage: IndexCoverage,
    pub pages: Vec<KeyPageInfo>,
    pub nodes: Vec<DocNodeInfo>,
    /// 采购模式专用摘要；非采购模式为 None / 空。
    pub procurement_located: Option<bool>,
    pub procurement_budget_limited: Option<bool>,
    pub procurement_max_pages: Option<u32>,
    pub procurement_segments: Vec<ProcurementSegmentInfo>,
}

/// 查询时按需补扫的单页请求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupplementPage {
    pub pdf_id: i64,
    pub page_number: i32,
}

/// 扩展搜索响应：在旧 SearchResult 之外返回覆盖度、扩展词与补扫状态，
/// 避免“搜索无结果但实际是没扫到”的静默漏页。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedSearchResponse {
    pub results: Vec<SearchResult>,
    /// 与本次查询意图最相关的未索引页（最多 8 页）。
    pub pending_scan_pages: Vec<SupplementPage>,
    pub scan_started: bool,
    pub expanded_terms: Vec<String>,
    /// 聚合覆盖度提示；无风险时为 None。
    pub coverage_notice: Option<String>,
}
