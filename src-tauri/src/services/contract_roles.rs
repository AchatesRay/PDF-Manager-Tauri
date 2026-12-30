//! 合同角色词典与条款锚点（Phase 1，L3 / L4）。
//!
//! 这是“零训练成本、可审计、可扩展”的第一版路由先验：
//! 页面价值分 = 40*role_prior + 25*nav_anchor + 15*structure_signal
//!              + 10*visual_event + 10*section_continuity
//! 角色/锚点只提供先验，不直接决定“是否 OCR”；必须经过 page_selector 的
//! 必选规则 + 预算裁剪，避免方案反模式「用页面分类器替代关键页契约」。

use serde::{Deserialize, Serialize};

use crate::models::PageRole;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleHit {
    pub role: PageRole,
    pub keyword: String,
    pub weight: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClauseHit {
    /// amount / payment / delivery / breach / termination / dispute / ...
    pub clause_type: String,
    pub keyword: String,
    pub weight: f32,
}

/// 五类硬召回条款（方案 §4.2：签章/金额/付款/交付/违约/解除/争议中的关键类型）。
pub const HARD_CLAUSE_TYPES: &[&str] = &[
    "amount",
    "payment",
    "delivery",
    "breach",
    "termination",
    "dispute",
];

fn compact(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 判断是否为目录页（需要出现目录标题 + 至少 2 个条目特征）。
pub fn looks_like_toc(text: &str) -> bool {
    let c = compact(text);
    let has_title = c.contains("目录") || c.contains("contents");
    if !has_title {
        return false;
    }
    let dot_leaders = text.matches("....").count() + text.matches("……").count();
    let numbered_lines = text
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.starts_with("第") && (t.contains("章") || t.contains("节") || t.contains("条"))
                || t.chars().take(4).any(|ch| ch.is_ascii_digit())
        })
        .count();
    dot_leaders >= 2 || numbered_lines >= 3
}

/// 对单页文本做角色分类。page_number 为 1-based。
pub fn classify_page_text(
    text: &str,
    page_number: i32,
    page_count: i32,
    filename: &str,
) -> PageRole {
    let c = compact(text);
    let file_lower = filename.to_lowercase();

    // 第一页默认封面（即使正文从第一页开始，也属于高价值必选页）。
    if page_number == 1 {
        return PageRole::Cover;
    }

    if looks_like_toc(text) {
        return PageRole::Toc;
    }

    let sig_keywords = [
        "签字", "盖章", "签章", "公章", "合同专用章", "法定代表人", "授权代表", "签署日期",
        "甲方（盖章）", "乙方（盖章）", "signature", "seal",
    ];
    let sig_hits = sig_keywords.iter().filter(|kw| c.contains(*kw)).count();
    // 最后一页出现签署要素，或同页出现 >=2 个签署要素 → 签章页
    if sig_hits >= 2 || (sig_hits >= 1 && page_number == page_count) {
        return PageRole::Signature;
    }

    let appendix_keywords = ["附录", "appendix", "annex"];
    if appendix_keywords.iter().any(|kw| c.contains(*kw)) {
        return PageRole::Appendix;
    }
    let attachment_keywords = ["附件", "附表", "附件一", "附件二", "attachment"];
    if attachment_keywords.iter().any(|kw| c.contains(*kw)) {
        return PageRole::Attachment;
    }

    // 文件名含合同/协议时，非特殊页视为正文；其它文档也给正文（body）先验，
    // 避免 unknown 让所有页都拿不到结构分。
    if file_lower.contains("合同")
        || file_lower.contains("协议")
        || file_lower.contains("contract")
        || file_lower.contains("agreement")
    {
        return PageRole::Body;
    }

    if !c.is_empty() {
        PageRole::Body
    } else {
        PageRole::Unknown
    }
}

/// 角色先验权重（0~1），供 page_selector 计算 40*role_prior。
pub fn role_prior(role: PageRole) -> f32 {
    match role {
        PageRole::Cover => 1.0,
        PageRole::Toc => 1.0,
        PageRole::Signature => 1.0,
        PageRole::Attachment => 0.9,
        PageRole::Appendix => 0.85,
        PageRole::Body => 0.25,
        PageRole::Unknown => 0.0,
    }
}

/// 角色是否属于“必选硬规则”（不占预算）。
pub fn is_mandatory_role(role: PageRole) -> bool {
    matches!(
        role,
        PageRole::Cover | PageRole::Toc | PageRole::Signature | PageRole::Attachment | PageRole::Appendix
    )
}

/// 提取单页命中的条款锚点。最多每类返回一个权重最高的命中，便于审计。
pub fn clause_anchors(text: &str) -> Vec<ClauseHit> {
    let c = compact(text);
    let groups: &[(&str, &[&str])] = &[
        (
            "amount",
            &[
                "合同金额", "合同总价", "总金额", "总价", "价款", "人民币", "大写", "小写",
                "元整", "金额", "¥", "￥",
            ],
        ),
        (
            "payment",
            &[
                "付款方式", "付款", "支付", "预付款", "进度款", "尾款", "结算", "发票",
                "银行账号", "开户行", "收款账户",
            ],
        ),
        (
            "delivery",
            &[
                "交付", "交货", "供货", "工期", "履行期限", "验收", "到货", "安装调试",
                "交付地点", "服务期限",
            ],
        ),
        (
            "breach",
            &["违约责任", "违约", "违约金", "赔偿责任", "逾期", "滞纳金", "损失"],
        ),
        (
            "termination",
            &["合同解除", "解除合同", "解除", "终止", "撤销", "解约", "退换货"],
        ),
        (
            "dispute",
            &["争议解决", "争议", "仲裁", "诉讼", "管辖", "人民法院", "法院"],
        ),
        (
            "confidentiality",
            &["保密", "商业秘密", "保密义务", "confidential"],
        ),
        (
            "force_majeure",
            &["不可抗力", "force majeure"],
        ),
        (
            "warranty",
            &["质保", "保修", "质量保证", "售后服务"],
        ),
    ];

    let mut hits = Vec::new();
    for (clause_type, kws) in groups {
        let mut best: Option<(&str, f32)> = None;
        for &kw in kws.iter() {
            if c.contains(kw) {
                let weight = if kw.chars().count() >= 4 { 1.0 } else { 0.7 };
                if best.map(|(_, w)| weight > w).unwrap_or(true) {
                    best = Some((kw, weight));
                }
            }
        }
        if let Some((kw, weight)) = best {
            hits.push(ClauseHit {
                clause_type: (*clause_type).to_string(),
                keyword: kw.to_string(),
                weight,
            });
        }
    }
    hits
}

/// 是否命中五类硬召回条款（金额/付款/交付/违约/解除/争议）。
pub fn has_hard_clause_anchor(hits: &[ClauseHit]) -> bool {
    hits.iter()
        .any(|h| HARD_CLAUSE_TYPES.contains(&h.clause_type.as_str()))
}

/// 给页面打一个“角色 + 锚点”先验分（0~1）。
pub fn page_prior(text: &str) -> (PageRole, Vec<ClauseHit>, f32) {
    let role = classify_page_text(text, 2, 3, "");
    let hits = clause_anchors(text);
    let mut prior = role_prior(role);
    if let Some(h) = hits.iter().max_by(|a, b| a.weight.partial_cmp(&b.weight).unwrap()) {
        prior = prior.max(0.9 * h.weight);
    }
    (role, hits, prior)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_clause_anchors_cover_required_types() {
        let text = "合同总金额为人民币壹佰万元整；付款方式为验收后支付；\
                    乙方应于三十日内交付并完成验收；逾期交付应承担违约责任；\
                    甲方有权解除合同；争议提交仲裁委员会仲裁。";
        let hits = clause_anchors(text);
        for t in HARD_CLAUSE_TYPES {
            assert!(
                hits.iter().any(|h| h.clause_type == *t),
                "缺少硬召回类型 {}: {:?}",
                t,
                hits
            );
        }
        assert!(has_hard_clause_anchor(&hits));
    }

    #[test]
    fn toc_role_requires_entries() {
        let toc = "目 录\n第一章 总则 ........ 1\n第二章 付款方式 ........ 5\n第三章 违约责任 ........ 9";
        assert!(looks_like_toc(toc));
        assert_eq!(classify_page_text(toc, 2, 30, "合同.pdf"), PageRole::Toc);
        assert!(!looks_like_toc("目录中只有一个文件"));
    }

    #[test]
    fn signature_and_attachment_roles() {
        let sig = "甲方（盖章）：\n法定代表人：张三\n签署日期：2026年1月1日";
        assert_eq!(classify_page_text(sig, 20, 20, "合同.pdf"), PageRole::Signature);
        let att = "附件一：设备清单\n序号 名称 数量";
        assert_eq!(classify_page_text(att, 12, 20, "合同.pdf"), PageRole::Attachment);
        let app = "附录 A 技术参数";
        assert_eq!(classify_page_text(app, 18, 20, "合同.pdf"), PageRole::Appendix);
    }

    #[test]
    fn first_page_is_cover() {
        assert_eq!(classify_page_text("正文", 1, 10, "x.pdf"), PageRole::Cover);
    }
}
