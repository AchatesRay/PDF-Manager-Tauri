//! 采购内容锚点词典与段界判断（纯函数，无 IO）。
//!
//! 采购内容在真实合同扫描件里主要是两类连续页段：
//! - 报价/清单/配置表（合同标的表、产品清单、分项报价表、投标报价表、报价明细、软件功能清单…）
//! - 技术规范/需求/服务内容文本（技术规范书、发包人要求、服务内容和要求、项目需求书、点对点应答…）
//!
//! 本模块只负责“从探针文本里认出段起点 / 段终点”，不负责 OCR 与分段展开。

use std::collections::HashSet;

/// 采购段类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcurementKind {
    QuoteTable,
    #[default]
    TechSpec,
    Mixed,
}

impl ProcurementKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProcurementKind::QuoteTable => "quote_table",
            ProcurementKind::TechSpec => "tech_spec",
            ProcurementKind::Mixed => "mixed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProcurementKind::QuoteTable => "报价/清单表",
            ProcurementKind::TechSpec => "技术规范",
            ProcurementKind::Mixed => "采购内容",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "quote_table" | "报价/清单表" | "报价表" => ProcurementKind::QuoteTable,
            "tech_spec" | "技术规范" => ProcurementKind::TechSpec,
            _ => ProcurementKind::Mixed,
        }
    }
}

/// 一次锚点命中结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorHit {
    pub kind: ProcurementKind,
    /// 用作展示的标题（尽量取命中的原始行）。
    pub title: String,
    /// 命中的关键词。
    pub matched: String,
    /// S1/S2 为强命中；S3（编号标题 + 弱词）为弱命中。
    pub strong: bool,
}

/// 技术规范/需求类强锚点（即使不在行首也接受，但整行不能太长）。
const TECH_ANCHORS: &[&str] = &[
    "技术规范书",
    "技术规范",
    "技术规格书",
    "技术规格",
    "技术需求书",
    "技术需求",
    "项目需求书",
    "需求规格说明书",
    "需求说明书",
    "发包人要求",
    "采购需求",
    "供货要求",
    "招标内容",
    "采购内容",
    "项目内容",
    "建设内容",
    "工作内容",
    "服务内容和要求",
    "服务内容及要求",
    "服务内容与要求",
    "服务要求",
    "功能要求",
    "性能要求",
    "功能清单",
    "软件功能清单",
    "点对点应答",
    "技术响应",
    "技术偏离表",
];

/// 报价/清单/配置表类强锚点。
const QUOTE_ANCHORS: &[&str] = &[
    "合同标的",
    "标的物",
    "标的清单",
    "产品清单",
    "货物清单",
    "设备清单",
    "配置清单",
    "配置单",
    "采购清单",
    "报价明细",
    "报价清单",
    "报价表",
    "分项报价",
    "投标报价",
    "价格清单",
    "开标一览表",
    "采购订单",
    "订单",
    "交付物清单",
    "技术文件清单",
];

/// 这些词单独出现时太泛，只有“像标题”的行（有编号/很短/分隔页）才算锚点。
const GENERIC_ANCHORS: &[&str] = &[
    "技术规范",
    "技术要求",
    "技术需求",
    "服务要求",
    "功能要求",
    "性能要求",
    "采购内容",
    "项目内容",
    "建设内容",
    "工作内容",
    "技术响应",
    "技术规格",
];

/// 非采购段界（只在页顶一级标题或独立分隔页上生效）。
const STOP_ANCHORS: &[&str] = &[
    "拟委任的主要人员",
    "拟派项目人员",
    "拟委任人员",
    "项目人员一览表",
    "项目人员名单",
    "人员名单",
    "资格审查",
    "资质证明",
    "资信证明",
    "投标人须知",
    "评标办法",
    "评分标准",
    "授权委托书",
    "承诺书",
    "廉洁协议",
    "到货验收报告",
    "验收报告模板",
    "合同条款",
    "通用条款",
    "专用条款",
    "违约责任",
    "争议解决",
];

/// S3 弱命中词：必须与编号标题同页出现。
const WEAK_WORDS: &[&str] = &[
    "安全服务",
    "网络安全",
    "等保",
    "测评",
    "态势感知",
    "防火墙",
    "定制开发",
    "软件开发",
    "运维",
    "驻场",
    "集成",
    "硬件",
    "设备",
    "平台",
    "系统",
    "模块",
    "功能",
    "参数",
    "服务",
];

/// 表头共现词（S2）。
const TABLE_HEADER_TOKENS: &[&str] = &[
    "序号",
    "项号",
    "项次",
    "编号",
    "货物名称",
    "产品名称",
    "服务名称",
    "设备名称",
    "系统名称",
    "项目名称",
    "名称",
    "型号",
    "规格",
    "品牌",
    "参数",
    "数量",
    "单位",
    "单价",
    "合价",
    "金额",
    "税率",
    "不含税",
    "人月",
    "工作量",
    "功能描述",
    "功能点",
    "功能模块",
    "技术指标",
    "备注",
    "描述",
];

/// 去掉空白后的紧凑文本，用于关键词包含判断（避免 OCR 在汉字间插空格导致漏判）。
pub fn compact_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 用于页眉去重与展示的标准化行：去掉全部空白。
pub fn normalize_line(s: &str) -> String {
    compact_text(s)
}

/// 有效中文字符数（用于旋转探测时在 0°/90°/270° 之间择优）。
pub fn cjk_char_count(s: &str) -> usize {
    s.chars()
        .filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c))
        .count()
}

fn is_pure_page_number(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    t.chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '-' | '－' | '—' | '第' | '页' | '共' | '/' | '·' | '.'))
}

fn has_heading_prefix(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let chars: Vec<char> = t.chars().collect();
    // 第X部分 / 第X章 / 第X节
    if chars.first() == Some(&'第') {
        let head: String = chars.iter().take(8).collect();
        if head.contains("部分") || head.contains('章') || head.contains('节') {
            return true;
        }
    }
    // 附件X / 附录X
    if t.starts_with("附件") || t.starts_with("附录") {
        return true;
    }
    // 一、 二、 ...
    if chars.len() >= 2 && "一二三四五六七八九十".contains(chars[0]) {
        if matches!(chars[1], '、' | '.' | '．' | ' ') {
            return true;
        }
    }
    // （一） / (1) / 1. / 1.1 / 1)
    if t.starts_with('（') || t.starts_with('(') {
        return true;
    }
    if chars[0].is_ascii_digit() {
        // 纯页码不算标题
        if is_pure_page_number(t) {
            return false;
        }
        if chars.len() >= 2
            && (chars[1] == '.' || chars[1] == '．' || chars[1] == ')' || chars[1] == '）' || chars[1] == '、')
        {
            return true;
        }
    }
    false
}

fn looks_like_heading(line: &str, is_divider: bool) -> bool {
    let t = line.trim();
    if t.is_empty() || is_pure_page_number(t) {
        return false;
    }
    let n = t.chars().count();
    if n > 44 {
        return false;
    }
    is_divider || has_heading_prefix(t) || n <= 16
}

fn is_probable_running_header(line: &str) -> bool {
    let c = compact_text(line);
    if c.chars().count() < 8 {
        return false;
    }
    (c.contains("投标文件") && c.chars().count() >= 10)
        || (c.contains("合同") && c.contains("编号") && c.chars().count() >= 12)
}

/// 段起点识别：优先匹配具体锚点，再匹配表头共现，最后用“编号标题 + 弱词”。
pub fn detect_anchor(top_text: &str, is_divider: bool) -> Option<AnchorHit> {
    let lines: Vec<&str> = top_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_pure_page_number(l))
        .collect();
    if lines.is_empty() {
        return None;
    }

    // 1) 具体强锚点
    for line in &lines {
        if is_probable_running_header(line) {
            continue;
        }
        let compact = compact_text(line);
        let char_count = line.chars().count();
        if char_count > 60 {
            continue;
        }
        for key in QUOTE_ANCHORS {
            if compact.contains(key) {
                // “订单”等短词避免误中长句
                if *key == "订单" && !is_divider && !looks_like_heading(line, is_divider) {
                    continue;
                }
                return Some(AnchorHit {
                    kind: ProcurementKind::QuoteTable,
                    title: (*line).to_string(),
                    matched: (*key).to_string(),
                    strong: true,
                });
            }
        }
        for key in TECH_ANCHORS {
            if compact.contains(key) {
                if char_count <= 44 || is_divider {
                    return Some(AnchorHit {
                        kind: ProcurementKind::TechSpec,
                        title: (*line).to_string(),
                        matched: (*key).to_string(),
                        strong: true,
                    });
                }
            }
        }
    }

    // 2) 泛词锚点：必须像标题
    for line in &lines {
        if is_probable_running_header(line) {
            continue;
        }
        let compact = compact_text(line);
        if !looks_like_heading(line, is_divider) {
            continue;
        }
        for key in GENERIC_ANCHORS {
            if compact.contains(key) {
                return Some(AnchorHit {
                    kind: ProcurementKind::TechSpec,
                    title: (*line).to_string(),
                    matched: (*key).to_string(),
                    strong: true,
                });
            }
        }
    }

    // 3) 表头共现（报价/清单表的表头行）
    let all_compact = compact_text(top_text);
    let token_hits: Vec<&str> = TABLE_HEADER_TOKENS
        .iter()
        .copied()
        .filter(|k| all_compact.contains(k))
        .collect();
    let has_anchor_col = ["序号", "项号", "项次", "编号", "名称", "功能点", "功能模块"]
        .iter()
        .any(|k| all_compact.contains(k));
    let has_value_col = [
        "型号", "规格", "数量", "单价", "合价", "金额", "税率", "参数", "描述", "技术指标", "人月", "工作量",
    ]
    .iter()
    .any(|k| all_compact.contains(k));
    if token_hits.len() >= 4 && has_anchor_col && has_value_col {
        let title = find_table_title_line(&lines).unwrap_or_else(|| "表头识别".to_string());
        let kind = if all_compact.contains("功能模块")
            || all_compact.contains("功能描述")
            || all_compact.contains("功能点")
        {
            ProcurementKind::TechSpec
        } else {
            ProcurementKind::QuoteTable
        };
        return Some(AnchorHit {
            kind,
            title,
            matched: "table_header".to_string(),
            strong: true,
        });
    }
    if all_compact.contains("功能模块")
        && (all_compact.contains("功能描述") || all_compact.contains("功能点"))
    {
        let title = find_table_title_line(&lines).unwrap_or_else(|| "功能清单".to_string());
        return Some(AnchorHit {
            kind: ProcurementKind::TechSpec,
            title,
            matched: "功能清单表头".to_string(),
            strong: true,
        });
    }

    // 4) S3：编号标题 + 弱词
    for line in &lines {
        if is_probable_running_header(line) || !has_heading_prefix(line) {
            continue;
        }
        let compact = compact_text(line);
        if compact.chars().count() > 36 {
            continue;
        }
        if let Some(w) = WEAK_WORDS.iter().find(|w| compact.contains(**w)) {
            let kind = if compact.contains("报价") || compact.contains("清单") || compact.contains("配置") {
                ProcurementKind::QuoteTable
            } else {
                ProcurementKind::TechSpec
            };
            return Some(AnchorHit {
                kind,
                title: (*line).to_string(),
                matched: (*w).to_string(),
                strong: false,
            });
        }
    }

    None
}

fn find_table_title_line(lines: &[&str]) -> Option<String> {
    lines
        .iter()
        .find(|l| {
            let c = compact_text(l);
            c.chars().count() <= 30
                && (c.contains("清单") || c.contains("报价") || c.contains("配置") || c.contains("明细") || c.contains("功能"))
        })
        .map(|l| (*l).to_string())
}

/// 判断一次锚点命中是否来自“像章节标题的行”（而非正文里的顺带提及）。
/// 用于采购段内部遇到另一类采购内容时的切段：只有真正的标题才切段，
/// 避免技术规范正文里出现“报价明细表”字样就被误切。
pub fn anchor_line_is_heading(top_text: &str, hit: &AnchorHit) -> bool {
    for raw in top_text.lines() {
        let line = raw.trim();
        if line.is_empty() || is_pure_page_number(line) {
            continue;
        }
        let compact = compact_text(line);
        let matched_here = if hit.matched == "table_header" {
            !hit.title.is_empty() && compact == compact_text(&hit.title)
        } else {
            compact.contains(&hit.matched)
        };
        if !matched_here {
            continue;
        }
        if has_heading_prefix(line) {
            return true;
        }
        // 无编号的短标题（如单独一行的“技术规范书”“报价明细”）
        if compact.chars().count() <= 14
            && (hit.matched == "table_header" || compact.starts_with(&hit.matched))
        {
            return true;
        }
    }
    false
}

/// 段界判断：页顶（或分隔页）出现非采购一级标题。
pub fn is_stop_boundary(top_text: &str, is_divider: bool) -> bool {
    for raw in top_text.lines() {
        let line = raw.trim();
        if line.is_empty() || is_pure_page_number(line) {
            continue;
        }
        if is_probable_running_header(line) {
            continue;
        }
        let compact = compact_text(line);
        if compact.chars().count() > 30 {
            continue;
        }
        if let Some(hit) = STOP_ANCHORS.iter().find(|k| compact.contains(**k)) {
            // 只认像标题的行：分隔页或带编号/短标题；避免正文句子里的“违约责任”等误停
            if is_divider || looks_like_heading(line, is_divider) || compact.chars().count() <= 12 {
                let _ = hit;
                return true;
            }
        }
    }
    false
}

/// 去掉跨页重复出现的页眉行（探针文本前已按行拆分）。
pub fn strip_repeated_header_lines(text: &str, repeated_headers: &HashSet<String>) -> String {
    if repeated_headers.is_empty() {
        return text.to_string();
    }
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| !repeated_headers.contains(&normalize_line(l)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 取探针文本第一条有效行（标准化后），用于统计跨页重复页眉。
pub fn first_content_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !is_pure_page_number(l))
        .map(normalize_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_quote_and_tech_anchors_from_samples() {
        let a = detect_anchor("第六部分  服务内容和要求\n一、项目背景", false).unwrap();
        assert_eq!(a.kind, ProcurementKind::TechSpec);
        assert!(a.strong);

        let b = detect_anchor("二、投标报价表\n2.1 投标报价汇总表", false).unwrap();
        assert_eq!(b.kind, ProcurementKind::QuoteTable);

        let c = detect_anchor("附件五：【软件功能清单】\n功能模块 功能项 功能点 功能描述", false).unwrap();
        assert_eq!(c.kind, ProcurementKind::TechSpec);

        let d = detect_anchor("合同附件5 工程技术规范书点对点应答", true).unwrap();
        assert_eq!(d.kind, ProcurementKind::TechSpec);

        let e = detect_anchor("二、产品清单\n序号 货物名称 规格 参数 数量 品牌及产地 单位", false).unwrap();
        assert_eq!(e.kind, ProcurementKind::QuoteTable);
    }

    #[test]
    fn detects_table_header_without_title() {
        let text = "序号 项目名称 型号 数量 单位 单价 合价 税率\n1 态势感知平台 台 1";
        let hit = detect_anchor(text, false).unwrap();
        assert_eq!(hit.kind, ProcurementKind::QuoteTable);
        assert_eq!(hit.matched, "table_header");
    }

    #[test]
    fn stops_at_personnel_divider_but_not_inner_subheading() {
        assert!(is_stop_boundary("拟委任的主要人员", true));
        assert!(is_stop_boundary("五、拟委任的主要人员", false));
        assert!(!is_stop_boundary("人员要求", false));
        assert!(!is_stop_boundary("安全考核表", false));
        assert!(!is_stop_boundary("1.1.1 网络安全运营服务（长效）分项报价明细表", false));
    }

    #[test]
    fn strips_repeated_headers() {
        let mut set = HashSet::new();
        set.insert(normalize_line("首都机场集团有限公司网络安全态势感知平台建设项目 投标文件"));
        let cleaned = strip_repeated_header_lines(
            "首都机场集团有限公司网络安全态势感知平台建设项目 投标文件\n二、投标报价表\n2.1 投标报价汇总表",
            &set,
        );
        assert!(cleaned.contains("二、投标报价表"));
        assert!(!cleaned.contains("投标文件"));
    }

    #[test]
    fn cjk_score_prefers_chinese_page() {
        assert!(cjk_char_count("报价明细 序号 项目名称") > cjk_char_count("¥18,550.00"));
    }
}
