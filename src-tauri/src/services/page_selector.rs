//! 页面价值路由与预算选择（Phase 1，L3）。
//!
//! 契约：
//! - ≤12 页或显式 full：全量模式；
//! - >12 页 key_page：必选硬规则页不占预算；
//! - 预算 = max(6, min(ceil(8% * N), 24))，只裁剪“非必选 OCR 候选”；
//! - 原生文本可用页不进入 OCR 候选；
//! - 被裁剪的页必须标 Skipped / PendingScan，绝不能标 Ocr。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::models::{CoverageState, IndexMode, PageRole, TextSource};
use crate::services::contract_roles::{
    clause_anchors, has_hard_clause_anchor, is_mandatory_role, role_prior, ClauseHit,
};

/// 短文档阈值：≤12 页默认全量。
pub const SHORT_DOC_PAGE_LIMIT: i32 = 12;
/// 关键页预算上限。
pub const MAX_KEY_PAGE_BUDGET: u32 = 24;
/// 预算下限。
pub const MIN_KEY_PAGE_BUDGET: u32 = 6;
/// 预算比例（8%）。
pub const KEY_PAGE_BUDGET_RATIO: f32 = 0.08;
/// 计入“关键页”的最低分。
pub const KEY_SCORE_THRESHOLD: f32 = 35.0;
/// 计入“待补扫”的最低分。
pub const PENDING_SCAN_SCORE_THRESHOLD: f32 = 20.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct VisualSignal {
    /// 页面红色像素占比（印章/红头信号）。
    pub red_ratio: f32,
    /// 深色像素占比（墨迹密度）。
    pub ink_ratio: f32,
}

impl VisualSignal {
    pub fn has_red_seal(&self) -> bool {
        self.red_ratio >= 0.0015
    }

    pub fn has_dense_ink(&self) -> bool {
        self.ink_ratio >= 0.06
    }
}

/// 单页路由信号（由原生文本体检 + 书签/目录 + 低分辨率视觉体检汇总）。
#[derive(Debug, Clone)]
pub struct PageSignal {
    pub page_number: i32,
    /// 可用文本（原生可用文本或历史 OCR 文本）。
    pub text: Option<String>,
    pub text_source: TextSource,
    pub already_indexed: bool,
    pub native_usable: bool,
    pub visual: VisualSignal,
    pub printed_page: Option<u32>,
    /// 书签目标页或目录映射到的章节起始页。
    pub nav_anchor: bool,
    /// 书签/目录标题（用于在无正文时做条款锚点匹配）。
    pub anchor_title: Option<String>,
    /// 目录页 / 目录探测页。
    pub is_toc_page: bool,
    /// 用户手动标记关键页。
    pub manual_key: bool,
    /// 上一页条款未闭合，本页作为延续页。
    pub continuation: bool,
}

impl PageSignal {
    pub fn new(page_number: i32) -> Self {
        Self {
            page_number,
            text: None,
            text_source: TextSource::None,
            already_indexed: false,
            native_usable: false,
            visual: VisualSignal::default(),
            printed_page: None,
            nav_anchor: false,
            anchor_title: None,
            is_toc_page: false,
            manual_key: false,
            continuation: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SelectionInput {
    pub filename: String,
    pub page_count: i32,
    /// None = auto；Some(Full) 强制全量。
    pub requested_mode: Option<IndexMode>,
    pub pages: Vec<PageSignal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageDecision {
    pub page_number: i32,
    pub role: PageRole,
    pub key_score: f32,
    pub key_reasons: Vec<String>,
    pub is_key: bool,
    pub mandatory: bool,
    /// 本次需要执行 OCR（已索引 / 原生可用页为 false）。
    pub ocr_needed: bool,
    pub coverage_state: CoverageState,
    pub text_source: TextSource,
    pub printed_page: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct SelectionPlan {
    pub mode: IndexMode,
    pub budget: u32,
    pub budget_used: u32,
    pub mandatory_pages: Vec<i32>,
    /// 按“必选优先、预算内分数降序”排序的 OCR 执行顺序。
    pub ocr_pages: Vec<i32>,
    pub skipped_pages: Vec<i32>,
    pub decisions: Vec<PageDecision>,
}

/// 计算标准模式预算：max(6, min(ceil(8%*N), 24))。
pub fn standard_budget(page_count: i32) -> u32 {
    let n = page_count.max(0) as u32;
    let ceil_8pct = (n * 8 + 99) / 100;
    MIN_KEY_PAGE_BUDGET.max(ceil_8pct.min(MAX_KEY_PAGE_BUDGET))
}

/// 条款是否可能跨页：文本足够长且最后一行不以句末标点/收括号结束。
pub fn needs_continuation(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().count() < 200 {
        return false;
    }
    let last = trimmed.chars().last().unwrap_or('\0');
    !matches!(
        last,
        '。' | '！' | '？' | '；' | ';' | '.' | '!' | '?' | '）' | ')' | '】' | ']' | '”'
            | '"' | '…' | ':'
    )
}

fn title_role(title: &str, page_number: i32, page_count: i32) -> Option<PageRole> {
    let c: String = title.chars().filter(|c| !c.is_whitespace()).collect();
    if page_number == 1 {
        return Some(PageRole::Cover);
    }
    if c.contains("目录") || c.to_lowercase().contains("contents") {
        return Some(PageRole::Toc);
    }
    if c.contains("签署") || c.contains("签章") || c.contains("盖章") {
        return Some(PageRole::Signature);
    }
    if c.contains("附录") || c.to_lowercase().contains("appendix") {
        return Some(PageRole::Appendix);
    }
    if c.contains("附件") || c.to_lowercase().contains("attachment") {
        return Some(PageRole::Attachment);
    }
    if page_number == page_count && c.contains("合同") {
        return Some(PageRole::Signature);
    }
    None
}

fn push_reason(reasons: &mut Vec<String>, reason: String) {
    if !reasons.iter().any(|r| r == &reason) && reasons.len() < 10 {
        reasons.push(reason);
    }
}

/// 主选择算法（纯函数）。
pub fn plan_pages(input: &SelectionInput) -> SelectionPlan {
    let n = input.page_count.max(0);
    let explicit_full = input.requested_mode == Some(IndexMode::Full);
    let force_full = n <= SHORT_DOC_PAGE_LIMIT || explicit_full;
    let mode = if force_full {
        IndexMode::Full
    } else {
        IndexMode::KeyPage
    };
    let budget = if force_full {
        n.max(0) as u32
    } else {
        standard_budget(n)
    };

    let mut signals: Vec<PageSignal> = input.pages.clone();
    signals.sort_by_key(|p| p.page_number);

    // 第一遍：角色、锚点、分数、必选规则。
    struct Draft {
        decision: PageDecision,
        ocr_candidate: bool,
    }
    let mut drafts: Vec<Draft> = Vec::with_capacity(signals.len());

    let mut mandatory_set: HashSet<i32> = HashSet::new();

    for sig in &signals {
        let text = sig.text.as_deref().unwrap_or("");
        let title = sig.anchor_title.as_deref().unwrap_or("");

        // 角色：有正文用正文；无正文时用标题/结构；最后看视觉印章信号。
        let mut role = if !text.trim().is_empty() {
            crate::services::contract_roles::classify_page_text(
                text,
                sig.page_number,
                n,
                &input.filename,
            )
        } else if let Some(r) = title_role(title, sig.page_number, n) {
            r
        } else if sig.is_toc_page {
            PageRole::Toc
        } else if sig.page_number == 1 {
            PageRole::Cover
        } else if sig.visual.has_red_seal() {
            PageRole::Signature
        } else if !title.trim().is_empty() {
            PageRole::Body
        } else {
            PageRole::Unknown
        };
        if sig.visual.has_red_seal() && matches!(role, PageRole::Body | PageRole::Unknown) {
            role = PageRole::Signature;
        }

        let mut hits: Vec<ClauseHit> = if !text.trim().is_empty() {
            clause_anchors(text)
        } else {
            Vec::new()
        };
        if !title.trim().is_empty() {
            for h in clause_anchors(title) {
                if !hits.iter().any(|x| x.clause_type == h.clause_type) {
                    hits.push(h);
                }
            }
        }

        let mut reasons: Vec<String> = Vec::new();
        if let Some(h) = hits.iter().max_by(|a, b| a.weight.partial_cmp(&b.weight).unwrap()) {
            push_reason(&mut reasons, format!("clause:{}", h.clause_type));
        }
        if sig.nav_anchor {
            push_reason(&mut reasons, "nav_anchor".to_string());
        }
        if sig.manual_key {
            push_reason(&mut reasons, "manual".to_string());
        }
        if sig.visual.has_red_seal() {
            push_reason(&mut reasons, "visual_red_seal".to_string());
        }
        if sig.is_toc_page {
            push_reason(&mut reasons, "toc_page".to_string());
        }

        // 页面价值分（方案 §6.2）。
        let role_score = role_prior(role);
        let nav_score = if sig.nav_anchor { 1.0 } else { 0.0 };
        let structure_score = if sig.page_number == 1
            || sig.page_number == n
            || sig.page_number == n - 1
            || sig.is_toc_page
        {
            1.0
        } else {
            0.0
        };
        let visual_score = if sig.visual.has_red_seal() {
            1.0
        } else if sig.visual.has_dense_ink() {
            0.3
        } else {
            0.0
        };
        let continuity_score = if sig.continuation { 1.0 } else { 0.0 };
        let key_score = 40.0 * role_score
            + 25.0 * nav_score
            + 15.0 * structure_score
            + 10.0 * visual_score
            + 10.0 * continuity_score;

        // 必选硬规则（不占预算）。
        let mut mandatory = false;
        if sig.page_number == 1 {
            mandatory = true;
            push_reason(&mut reasons, "cover_first_page".to_string());
        }
        if sig.manual_key {
            mandatory = true;
        }
        if is_mandatory_role(role) {
            mandatory = true;
            push_reason(&mut reasons, format!("role:{}", role.as_str()));
        }
        if has_hard_clause_anchor(&hits) {
            mandatory = true;
        }
        if sig.continuation {
            mandatory = true;
            push_reason(&mut reasons, "section_continuation".to_string());
        }
        // 无文本的最后一页作为签章保护（扫描件无法先读正文）。
        if text.trim().is_empty() && n > 1 && sig.page_number == n {
            mandatory = true;
            push_reason(&mut reasons, "tail_signature_guard".to_string());
        }

        let is_key = mandatory || key_score >= KEY_SCORE_THRESHOLD;
        if is_key && reasons.is_empty() {
            push_reason(&mut reasons, "key_score".to_string());
        }

        // 已有文本不再 OCR；原生可用与历史 OCR 都直接可搜。
        let has_usable_text = sig.already_indexed && !text.trim().is_empty();
        let (text_source, coverage_state, ocr_candidate) = if has_usable_text {
            let src = if sig.text_source == TextSource::None {
                TextSource::Native
            } else {
                sig.text_source
            };
            let cov = if src == TextSource::Native {
                CoverageState::Native
            } else {
                CoverageState::Ocr
            };
            (src, cov, false)
        } else if sig.native_usable && !text.trim().is_empty() {
            (TextSource::Native, CoverageState::Native, false)
        } else {
            (TextSource::None, CoverageState::Unindexed, true)
        };

        if mandatory {
            mandatory_set.insert(sig.page_number);
        }

        drafts.push(Draft {
            decision: PageDecision {
                page_number: sig.page_number,
                role,
                key_score,
                key_reasons: reasons,
                is_key,
                mandatory,
                ocr_needed: false,
                coverage_state,
                text_source,
                printed_page: sig.printed_page,
            },
            ocr_candidate,
        });
    }

    // 跨页条款闭合：已选中/已索引的硬条款页若未以句末标点结束，下一页加入必选。
    let mut continuation_targets: HashSet<i32> = HashSet::new();
    for (idx, sig) in signals.iter().enumerate() {
        let Some(text) = sig.text.as_deref() else { continue };
        if !needs_continuation(text) {
            continue;
        }
        let related_to_key = mandatory_set.contains(&sig.page_number)
            || drafts
                .get(idx)
                .map(|d| {
                    d.decision.is_key
                        || d.decision
                            .key_reasons
                            .iter()
                            .any(|r| r.starts_with("clause:"))
                })
                .unwrap_or(false);
        if related_to_key {
            if let Some(next_sig) = signals.get(idx + 1) {
                if next_sig.page_number == sig.page_number + 1
                    && next_sig.text.as_deref().map(|t| t.trim().is_empty()).unwrap_or(true)
                {
                    continuation_targets.insert(next_sig.page_number);
                }
            }
        }
    }

    for &target in &continuation_targets {
        if let Some(sig) = signals.iter().find(|s| s.page_number == target) {
            if sig.already_indexed && sig.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false) {
                continue;
            }
            mandatory_set.insert(target);
        }
    }

    // 按必选集合更新 decision，并分配预算。
    let mut budget_candidates: Vec<(usize, f32)> = Vec::new();
    for (idx, draft) in drafts.iter_mut().enumerate() {
        let sig = &signals[idx];
        if continuation_targets.contains(&sig.page_number) && !sig.already_indexed {
            draft.decision.mandatory = true;
            draft.decision.is_key = true;
            draft.decision.key_score =
                (draft.decision.key_score + 10.0).min(100.0);
            push_reason(&mut draft.decision.key_reasons, "continuation_closure".to_string());
            if draft.ocr_candidate {
                draft.decision.coverage_state = CoverageState::PendingScan;
            }
        }
        if mandatory_set.contains(&sig.page_number) {
            draft.decision.mandatory = true;
            draft.decision.is_key = true;
        }
        if draft.ocr_candidate && !draft.decision.mandatory && !force_full {
            budget_candidates.push((idx, draft.decision.key_score));
        }
    }

    let mut budget_indices: HashSet<usize> = HashSet::new();
    if force_full {
        for (idx, draft) in drafts.iter_mut().enumerate() {
            if draft.ocr_candidate {
                draft.decision.ocr_needed = true;
                draft.decision.coverage_state = CoverageState::PendingScan;
                budget_indices.insert(idx);
            }
        }
    } else {
        budget_candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| signals[a.0].page_number.cmp(&signals[b.0].page_number))
        });
        for (idx, _score) in budget_candidates.iter().take(budget as usize) {
            if let Some(draft) = drafts.get_mut(*idx) {
                draft.decision.ocr_needed = true;
                draft.decision.coverage_state = CoverageState::PendingScan;
                budget_indices.insert(*idx);
            }
        }
    }

    // 必选 OCR 候选也进入执行列表。
    for (idx, draft) in drafts.iter_mut().enumerate() {
        if draft.ocr_candidate && draft.decision.mandatory && !draft.decision.ocr_needed {
            draft.decision.ocr_needed = true;
            draft.decision.coverage_state = CoverageState::PendingScan;
        }
    }

    // 未选中的 OCR 候选：按分数降级为 pending_scan / skipped，绝不伪装 done。
    for (idx, draft) in drafts.iter_mut().enumerate() {
        if draft.ocr_candidate
            && !draft.decision.ocr_needed
            && !budget_indices.contains(&idx)
            && draft.decision.coverage_state == CoverageState::Unindexed
        {
            let sig = &signals[idx];
            if draft.decision.is_key
                || draft.decision.key_score >= PENDING_SCAN_SCORE_THRESHOLD
                || sig.nav_anchor
            {
                draft.decision.coverage_state = CoverageState::PendingScan;
            } else {
                draft.decision.coverage_state = CoverageState::Skipped;
            }
        }
    }

    // 执行顺序：必选页按页码、随后预算页按分数降序。
    let mut ocr_pages: Vec<i32> = Vec::new();
    let mut mandatory_pages: Vec<i32> = Vec::new();
    let mut skipped_pages: Vec<i32> = Vec::new();
    let mut budget_used = 0u32;

    for draft in drafts.iter() {
        if draft.decision.ocr_needed {
            ocr_pages.push(draft.decision.page_number);
            if draft.decision.mandatory {
                mandatory_pages.push(draft.decision.page_number);
            } else {
                budget_used += 1;
            }
        } else if draft.ocr_candidate {
            skipped_pages.push(draft.decision.page_number);
        }
    }
    // 保证必选页先执行，页内按页码升序。
    let mut mandatory_sorted = mandatory_pages.clone();
    mandatory_sorted.sort_unstable();
    let mut rest: Vec<i32> = ocr_pages
        .iter()
        .copied()
        .filter(|p| !mandatory_sorted.contains(p))
        .collect();
    let score_of = |page: i32| -> f32 {
        drafts
            .iter()
            .find(|d| d.decision.page_number == page)
            .map(|d| d.decision.key_score)
            .unwrap_or(0.0)
    };
    rest.sort_by(|a, b| {
        score_of(*b)
            .partial_cmp(&score_of(*a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    let mut ordered_ocr = mandatory_sorted.clone();
    ordered_ocr.extend(rest);
    mandatory_pages = mandatory_sorted;
    skipped_pages.sort_unstable();
    ocr_pages = ordered_ocr;

    let decisions = drafts.into_iter().map(|d| d.decision).collect();

    SelectionPlan {
        mode,
        budget,
        budget_used,
        mandatory_pages,
        ocr_pages,
        skipped_pages,
        decisions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanned_page(n: i32) -> PageSignal {
        let mut s = PageSignal::new(n);
        s.visual.ink_ratio = 0.12;
        s
    }

    #[test]
    fn short_document_is_full_mode() {
        let pages: Vec<PageSignal> = (1..=10).map(scanned_page).collect();
        let plan = plan_pages(&SelectionInput {
            filename: "合同.pdf".into(),
            page_count: 10,
            requested_mode: None,
            pages,
        });
        assert_eq!(plan.mode, IndexMode::Full);
        assert_eq!(plan.ocr_pages.len(), 10);
    }

    #[test]
    fn digitized_contract_needs_zero_ocr() {
        let pages: Vec<PageSignal> = (1..=300)
            .map(|n| {
                let mut s = PageSignal::new(n);
                s.text = Some(format!(
                    "第{}条 本合同项下付款方式为验收合格后支付，合同总金额人民币壹佰万元整。",
                    n
                ));
                s.already_indexed = true;
                s.native_usable = true;
                s.text_source = TextSource::Native;
                s
            })
            .collect();
        let plan = plan_pages(&SelectionInput {
            filename: "合同.pdf".into(),
            page_count: 300,
            requested_mode: None,
            pages,
        });
        assert_eq!(plan.mode, IndexMode::KeyPage);
        assert!(plan.ocr_pages.is_empty(), "原生可用页不应触发 OCR");
    }

    #[test]
    fn scanned_300_pages_budget_is_capped() {
        let pages: Vec<PageSignal> = (1..=300).map(scanned_page).collect();
        let plan = plan_pages(&SelectionInput {
            filename: "扫描合同.pdf".into(),
            page_count: 300,
            requested_mode: None,
            pages,
        });
        // 必选：第 1 页 + 最后一页；预算 24 页。
        assert_eq!(plan.budget, 24);
        assert!(plan.ocr_pages.contains(&1));
        assert!(plan.ocr_pages.contains(&300));
        assert_eq!(plan.budget_used, 24);
        assert_eq!(plan.ocr_pages.len(), 26);
        assert!(plan.skipped_pages.len() >= 270);
    }

    #[test]
    fn mandatory_clause_pages_do_not_consume_budget() {
        let mut pages: Vec<PageSignal> = (1..=300).map(scanned_page).collect();
        pages[149].nav_anchor = true; // 第 150 页
        pages[149].anchor_title = Some("付款方式".to_string());
        let plan = plan_pages(&SelectionInput {
            filename: "合同.pdf".into(),
            page_count: 300,
            requested_mode: None,
            pages,
        });
        assert!(plan.mandatory_pages.contains(&150));
        assert!(plan.ocr_pages.contains(&150));
        assert_eq!(plan.budget_used, 24, "必选页不占预算");
        assert!(plan.ocr_pages.len() <= 27, "必选页 + 24 预算: {}", plan.ocr_pages.len());
    }

    #[test]
    fn manual_key_page_is_mandatory() {
        let mut pages: Vec<PageSignal> = (1..=100).map(scanned_page).collect();
        pages[42].manual_key = true; // 第 43 页
        let plan = plan_pages(&SelectionInput {
            filename: "合同.pdf".into(),
            page_count: 100,
            requested_mode: None,
            pages,
        });
        assert!(plan.ocr_pages.contains(&43));
        assert!(plan.mandatory_pages.contains(&43));
    }

    #[test]
    fn continuation_closure_adds_next_page() {
        let mut pages: Vec<PageSignal> = (1..=300).map(scanned_page).collect();
        pages[9].nav_anchor = true;
        pages[9].anchor_title = Some("付款方式".to_string());
        // 模拟第 10 页正文很长且末尾没有句号
        pages[9].text = Some(format!(
            "{}付款方式为分三期支付，首期预付款在合同签订后支付",
            "甲方应按约定支付合同价款，".repeat(30)
        ));
        pages[9].already_indexed = true;
        pages[9].text_source = TextSource::Native;
        // 第 11 页无文本，应被续页闭合拉入必选
        let plan = plan_pages(&SelectionInput {
            filename: "合同.pdf".into(),
            page_count: 300,
            requested_mode: None,
            pages,
        });
        assert!(
            plan.ocr_pages.contains(&11),
            "跨页条款下一页应被闭合: {:?}",
            plan.mandatory_pages
        );
    }
}
