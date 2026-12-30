//! 目录解析（Phase 2，L2）。
//!
//! 扫描件的关键页路由先读封面/目录/尾页，建立“印刷页码 → PDF 物理页”的映射，
//! 再跳读章节起始页与关键条款页。解析器不依赖正则库，保持纯函数、可测试。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocEntry {
    pub title: String,
    /// 目录中标注的印刷页码（1-based）。
    pub printed_page: u32,
    /// 层级：1 章 / 2 节 / 3 条或小节。
    pub level: u32,
    /// 该目录条目来自哪一物理页（用于说明/调试）。
    pub source_page: Option<i32>,
    pub raw: String,
}

fn trim_leader(s: &str) -> &str {
    s.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '.' | '·' | '…' | '_' | '-' | '—' | '–' | '•' | '。' | '|'
            )
    })
}

/// 解析目录文本中的一行。返回 None 表示不是可识别的目录条目。
pub fn parse_toc_line(line: &str, source_page: Option<i32>) -> Option<TocEntry> {
    let raw = line.trim();
    if raw.chars().count() < 3 || raw.chars().count() > 200 {
        return None;
    }

    // 去掉行尾可能的右括号/“页”等装饰，再取末尾连续数字作为页码。
    let mut end = raw.len();
    let mut working = raw;
    for _ in 0..3 {
        let t = working.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '页' | ')' | '）' | ']' | '】' | '|' | '-' | '—')
        });
        working = t;
    }
    let chars: Vec<(usize, char)> = working.char_indices().collect();
    let mut digit_start: Option<usize> = None;
    for &(byte_idx, ch) in chars.iter().rev() {
        if ch.is_ascii_digit() {
            digit_start = Some(byte_idx);
        } else {
            break;
        }
    }
    let Some(digit_start) = digit_start else {
        return None;
    };
    end = working.len();
    let page_str = &working[digit_start..end];
    if page_str.len() > 4 {
        return None;
    }
    let printed_page: u32 = page_str.parse().ok()?;
    if printed_page == 0 {
        return None;
    }

    // 标题：页码之前的全部文本，去掉引导点/空白。
    let title_part = trim_leader(&working[..digit_start]);
    let title = title_part.trim();
    if title.chars().count() < 2 {
        return None;
    }
    // 纯数字标题（如 "12 34"）不是目录项。
    if title.chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) {
        return None;
    }
    // 明显不是目录行：句子过长、以句号结尾等。
    if title.len() > 160 || title.ends_with('。') {
        return None;
    }

    let level = infer_level(title);
    Some(TocEntry {
        title: title.to_string(),
        printed_page,
        level,
        source_page,
        raw: raw.to_string(),
    })
}

fn infer_level(title: &str) -> u32 {
    let t = title.trim();
    if t.starts_with("附录") || t.starts_with("附件") || t.to_ascii_lowercase().starts_with("appendix")
        || t.to_ascii_lowercase().starts_with("annex")
    {
        return 1;
    }
    if t.contains('章') && t.starts_with('第') {
        return 1;
    }
    if t.contains('节') && t.starts_with('第') {
        return 2;
    }
    if t.contains('条') && t.starts_with('第') {
        return 3;
    }
    // 1 / 1.2 / 1.2.3 型编号
    let prefix: String = t
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let digits = prefix.chars().filter(|c| c.is_ascii_digit()).count();
    let dots = prefix.chars().filter(|c| *c == '.').count();
    if digits > 0 && dots > 0 {
        return ((dots + 1).min(4)) as u32;
    }
    // 一、二、三、
    if t.chars().next().map(|c| matches!(c, '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十')).unwrap_or(false)
        && (t.contains('、') || t.contains('.'))
    {
        return 2;
    }
    2
}

/// 解析一整段目录文本（可能来自多页拼接）。
pub fn parse_toc_text(text: &str, source_page: Option<i32>) -> Vec<TocEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(entry) = parse_toc_line(line, source_page) {
            out.push(entry);
        }
    }
    out
}

/// 解析多页目录（页顺序 = 传入顺序）。
/// 只接受“像目录”的页：出现 2 条以上条目，避免把正文里的编号清单误当目录。
pub fn parse_toc_pages(pages: &[(i32, String)]) -> Vec<TocEntry> {
    let mut out = Vec::new();
    for (page_number, text) in pages {
        let entries = parse_toc_text(text, Some(*page_number));
        if entries.len() >= 2 {
            out.extend(entries);
        }
    }
    dedup_toc(out)
}

fn dedup_toc(entries: Vec<TocEntry>) -> Vec<TocEntry> {
    let mut out: Vec<TocEntry> = Vec::new();
    for e in entries {
        if let Some(last) = out.last() {
            if last.title == e.title && last.printed_page == e.printed_page {
                continue;
            }
        }
        out.push(e);
    }
    out
}

/// 用目录页与已 OCR 页脚中的印刷页码估计物理页偏移：
/// physical_page = printed_page + offset。
///
/// `probes`: (物理页, 从页脚提取到的印刷页码)
/// `toc_last_page`: 最后一个目录页的物理页；无页脚样本时假设印刷第 1 页紧接目录。
pub fn estimate_page_offset(probes: &[(i32, u32)], toc_last_page: Option<i32>) -> i32 {
    if !probes.is_empty() {
        let mut diffs: Vec<i32> = probes
            .iter()
            .map(|(physical, printed)| *physical - *printed as i32)
            .collect();
        diffs.sort_unstable();
        let median = diffs[diffs.len() / 2];
        // 页码偏移通常在 [0, 100] 内；异常值回退到目录后推断。
        if (-5..=200).contains(&median) {
            return median;
        }
    }
    toc_last_page.unwrap_or(0).max(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTocEntry {
    pub entry: TocEntry,
    /// 映射后的 PDF 物理页（1-based）。
    pub physical_page: i32,
}

/// 把印刷页码映射到物理页；越界条目丢弃。
pub fn resolve_toc(entries: &[TocEntry], offset: i32, page_count: i32) -> Vec<ResolvedTocEntry> {
    let mut out = Vec::new();
    for e in entries {
        let physical = e.printed_page as i32 + offset;
        if physical >= 1 && physical <= page_count {
            out.push(ResolvedTocEntry {
                entry: e.clone(),
                physical_page: physical,
            });
        }
    }
    out.sort_by_key(|r| r.physical_page);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chinese_toc_with_dot_leaders() {
        let text = "目 录\n第一章 总则 ............ 1\n第二章 付款方式 ............ 5\n2.1 预付款 ........ 6\n2.2 尾款支付 ........ 7\n第三章 违约责任 ........ 12";
        let entries = parse_toc_text(text, Some(2));
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].title, "第一章 总则");
        assert_eq!(entries[0].printed_page, 1);
        assert_eq!(entries[0].level, 1);
        assert_eq!(entries[2].title, "2.1 预付款");
        assert_eq!(entries[2].printed_page, 6);
        assert_eq!(entries[2].level, 2);
    }

    #[test]
    fn ignores_non_toc_lines() {
        let entries = parse_toc_text("合同总金额为100万元。\n第 3 页\n1", None);
        assert!(entries.is_empty(), "不应误解析正文: {:?}", entries);
    }

    #[test]
    fn multi_page_toc_requires_two_entries_per_page() {
        let pages = vec![
            (2, "目 录\n第一章 总则 ........ 1".to_string()),
            (3, "1.1 定义 ........ 2\n1.2 解释 ........ 3".to_string()),
        ];
        let entries = parse_toc_pages(&pages);
        assert_eq!(entries.len(), 2, "单条页不视作目录页");
        assert_eq!(entries[0].source_page, Some(3));
    }

    #[test]
    fn offset_from_footer_probes_and_toc_end() {
        assert_eq!(estimate_page_offset(&[(5, 1), (6, 2)], Some(4)), 4);
        assert_eq!(estimate_page_offset(&[], Some(6)), 6);
        // 异常偏移回退
        assert_eq!(estimate_page_offset(&[(5, 999)], Some(3)), 3);
    }

    #[test]
    fn resolves_physical_pages_and_clamps() {
        let entries = vec![
            TocEntry { title: "第一章".into(), printed_page: 1, level: 1, source_page: Some(2), raw: "".into() },
            TocEntry { title: "第九章".into(), printed_page: 900, level: 1, source_page: Some(2), raw: "".into() },
        ];
        let resolved = resolve_toc(&entries, 6, 100);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].physical_page, 7);
    }
}
