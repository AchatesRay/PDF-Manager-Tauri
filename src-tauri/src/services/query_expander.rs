//! 查询扩展与意图识别（Phase 2，检索增强的第一层）。
//!
//! 不依赖嵌入模型/外部服务：用合同领域同义词表做可解释扩展，
//! 让“付款”能召回“支付/预付款/尾款/结算”，并识别五类硬条款意图，
//! 供查询时补扫挑选目录/章节候选页。

use std::collections::HashSet;

#[derive(Debug, Clone, Copy)]
struct ConceptGroup {
    /// 与 contract_roles 的 clause_type 对齐（无对应条款的用展示名）。
    clause_type: &'static str,
    keywords: &'static [&'static str],
}

const GROUPS: &[ConceptGroup] = &[
    ConceptGroup {
        clause_type: "amount",
        keywords: &["金额", "价款", "总价", "合同价", "人民币", "报酬", "总金额"],
    },
    ConceptGroup {
        clause_type: "payment",
        keywords: &["付款", "支付", "预付款", "进度款", "尾款", "结算", "发票", "收款"],
    },
    ConceptGroup {
        clause_type: "delivery",
        keywords: &["交付", "交货", "供货", "工期", "验收", "到货", "服务期限", "履行期限"],
    },
    ConceptGroup {
        clause_type: "breach",
        keywords: &["违约", "违约金", "赔偿", "逾期", "滞纳金", "损失"],
    },
    ConceptGroup {
        clause_type: "termination",
        keywords: &["解除", "终止", "撤销", "解约", "退换货"],
    },
    ConceptGroup {
        clause_type: "dispute",
        keywords: &["争议", "仲裁", "诉讼", "管辖", "法院"],
    },
    ConceptGroup {
        clause_type: "signature",
        keywords: &["签章", "盖章", "签字", "签署", "公章", "合同专用章"],
    },
    ConceptGroup {
        clause_type: "confidentiality",
        keywords: &["保密", "商业秘密", "保密义务"],
    },
    ConceptGroup {
        clause_type: "warranty",
        keywords: &["质保", "保修", "售后", "质量保证"],
    },
    ConceptGroup {
        clause_type: "force_majeure",
        keywords: &["不可抗力", "免责"],
    },
];

/// 返回查询的同义扩展词（不包含原查询自身，去重，最多 12 个）。
pub fn expand_query(query: &str) -> Vec<String> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(q.to_string());

    for group in GROUPS {
        let hit = group.keywords.iter().any(|kw| q.contains(kw));
        if !hit {
            continue;
        }
        for &kw in group.keywords {
            if seen.insert(kw.to_string()) {
                out.push(kw.to_string());
            }
            if out.len() >= 12 {
                return out;
            }
        }
    }
    out
}

/// 识别查询命中的条款类型（与 contract_roles 的 clause_type 对齐）。
pub fn detect_query_intents(query: &str) -> Vec<String> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for group in GROUPS {
        if group.clause_type == "signature" {
            continue;
        }
        if group.keywords.iter().any(|kw| q.contains(kw)) {
            out.push(group.clause_type.to_string());
        }
    }
    out
}

/// 查询可能对应的页面角色（用于补扫候选页的目录/角色匹配）。
pub fn suggested_page_roles(query: &str) -> Vec<String> {
    let q = query.trim();
    let mut roles = Vec::new();
    if q.is_empty() {
        return roles;
    }
    if q.contains("签章") || q.contains("盖章") || q.contains("签字") || q.contains("签署") {
        roles.push("signature".to_string());
    }
    if q.contains("目录") {
        roles.push("toc".to_string());
    }
    if q.contains("附件") || q.contains("附表") {
        roles.push("attachment".to_string());
    }
    if q.contains("附录") {
        roles.push("appendix".to_string());
    }
    if q.contains("金额")
        || q.contains("付款")
        || q.contains("支付")
        || q.contains("交付")
        || q.contains("违约")
        || q.contains("解除")
        || q.contains("争议")
        || q.contains("质保")
        || q.contains("保密")
    {
        roles.push("body".to_string());
    }
    roles
}

/// 用于 SQL LIKE 的扩展查询词（原查询 + 同义词），去重。
pub fn retrieval_terms(query: &str) -> Vec<String> {
    let mut terms = vec![query.trim().to_string()];
    terms.extend(expand_query(query));
    terms.retain(|t| !t.is_empty());
    let mut seen = HashSet::new();
    terms.into_iter().filter(|t| seen.insert(t.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_payment_synonyms() {
        let terms = expand_query("付款方式");
        assert!(terms.contains(&"支付".to_string()));
        assert!(terms.contains(&"预付款".to_string()));
        assert!(terms.contains(&"尾款".to_string()));
        assert!(!terms.contains(&"付款方式".to_string()));
    }

    #[test]
    fn detects_hard_intents() {
        let intents = detect_query_intents("逾期付款违约金和争议管辖");
        assert!(intents.contains(&"payment".to_string()));
        assert!(intents.contains(&"breach".to_string()));
        assert!(intents.contains(&"dispute".to_string()));
    }

    #[test]
    fn retrieval_terms_dedup_and_include_original() {
        let terms = retrieval_terms("付款");
        assert_eq!(terms[0], "付款");
        let unique: HashSet<_> = terms.iter().collect();
        assert_eq!(unique.len(), terms.len());
    }
}
