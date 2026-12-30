//! 原生文本体检（Phase 1，L1）。
//!
//! 目标：在进入 OCR 之前，逐页判断 PDF 自带文字层是否“可信可检索”。
//! 阈值来自方案 §6.2，需在 Phase 3 用真实中文合同基准集校准；
//! 这里保持纯函数、无 I/O，便于单元测试与基准复现。

use serde::{Deserialize, Serialize};

/// 原生文字层可用性的最低非空白字符数。
pub const MIN_NATIVE_CHARS: usize = 40;
/// 替换字符（U+FFFD）占比上限。
pub const MAX_REPLACEMENT_RATIO: f32 = 0.02;
/// 可打印字符占比下限。
pub const MIN_PRINTABLE_RATIO: f32 = 0.95;
/// 超长 ASCII 垃圾 token 占比上限（防止乱码/字体映射错误被当作文本）。
pub const MAX_LONG_TOKEN_RATIO: f32 = 0.10;
/// 至少需要多少个“有意义的字”（CJK 或字母数字）。
pub const MIN_MEANINGFUL_CHARS: usize = 10;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeTextMetrics {
    pub char_count: usize,
    pub non_whitespace_chars: usize,
    pub meaningful_chars: usize,
    pub replacement_chars: usize,
    pub replacement_ratio: f32,
    pub printable_ratio: f32,
    pub long_token_ratio: f32,
    pub cjk_chars: usize,
    pub alnum_chars: usize,
    pub usable: bool,
    /// 体检失败的原因（用于 key_reasons / 日志）。
    pub reasons: Vec<String>,
}

fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
    )
}

fn is_meaningful(c: char) -> bool {
    is_cjk(c) || c.is_ascii_alphanumeric()
}

/// 对 pdfium 提取出的单页原生文本做质量体检。
pub fn analyze_native_text(text: &str) -> NativeTextMetrics {
    let total = text.chars().count();
    let non_ws_chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let non_whitespace_chars = non_ws_chars.len();
    let replacement_chars = text.chars().filter(|&c| c == '\u{FFFD}').count();

    let cjk_chars = text.chars().filter(|&c| is_cjk(c)).count();
    let alnum_chars = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    let meaningful_chars = cjk_chars + alnum_chars;

    let printable_chars = text
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\r' || c == '\t')
        .count();

    let replacement_ratio = if non_whitespace_chars > 0 {
        replacement_chars as f32 / non_whitespace_chars as f32
    } else {
        0.0
    };
    let printable_ratio = if total > 0 {
        printable_chars as f32 / total as f32
    } else {
        0.0
    };

    // 只把“不含 CJK、连续 >= 40 个 ASCII 可见字符、且无常见标点分隔”的片段
    // 视作可疑长 token；中文长段落没有空格，不属于此类。
    let mut long_token_chars = 0usize;
    let mut all_token_chars = 0usize;
    for token in text.split_whitespace() {
        let len = token.chars().count();
        all_token_chars += len;
        let suspicious = len >= 40
            && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+');
        if suspicious {
            long_token_chars += len;
        }
    }
    let long_token_ratio = if all_token_chars > 0 {
        long_token_chars as f32 / all_token_chars as f32
    } else {
        0.0
    };

    let mut reasons = Vec::new();
    if non_whitespace_chars < MIN_NATIVE_CHARS {
        reasons.push(format!(
            "native_chars_below_min({}<{})",
            non_whitespace_chars, MIN_NATIVE_CHARS
        ));
    }
    if meaningful_chars < MIN_MEANINGFUL_CHARS {
        reasons.push(format!(
            "native_meaningful_below_min({}<{})",
            meaningful_chars, MIN_MEANINGFUL_CHARS
        ));
    }
    if replacement_ratio >= MAX_REPLACEMENT_RATIO {
        reasons.push(format!(
            "native_replacement_ratio_high({:.3}>={:.3})",
            replacement_ratio, MAX_REPLACEMENT_RATIO
        ));
    }
    if printable_ratio < MIN_PRINTABLE_RATIO {
        reasons.push(format!(
            "native_printable_ratio_low({:.3}<{:.3})",
            printable_ratio, MIN_PRINTABLE_RATIO
        ));
    }
    if long_token_ratio >= MAX_LONG_TOKEN_RATIO {
        reasons.push(format!(
            "native_long_token_ratio_high({:.3}>={:.3})",
            long_token_ratio, MAX_LONG_TOKEN_RATIO
        ));
    }

    let usable = reasons.is_empty();
    NativeTextMetrics {
        char_count: total,
        non_whitespace_chars,
        meaningful_chars,
        replacement_chars,
        replacement_ratio,
        printable_ratio,
        long_token_ratio,
        cjk_chars,
        alnum_chars,
        usable,
        reasons,
    }
}

/// 原生文本清洗：保留段落，去掉控制字符；中文之间的多余空格压缩。
pub fn clean_native_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out_lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;

    for raw_line in normalized.split('\n') {
        let line: String = raw_line
            .chars()
            .filter(|&c| c == '\t' || !c.is_control())
            .collect();
        let collapsed = collapse_spaces(&line);
        let trimmed = collapsed.trim().to_string();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out_lines.is_empty() {
                out_lines.push(String::new());
            }
        } else {
            blank_run = 0;
            out_lines.push(trimmed);
        }
    }

    while matches!(out_lines.last(), Some(s) if s.is_empty()) {
        out_lines.pop();
    }
    out_lines.join("\n")
}

fn collapse_spaces(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' || c == '\u{3000}' {
            // 连续空白视为一段，向前看到下一个非空白字符后再判断是否为中文之间。
            let mut j = i;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\u{3000}') {
                j += 1;
            }
            let prev_is_cjk = i > 0 && is_cjk(chars[i - 1]);
            let next_is_cjk = j < chars.len() && is_cjk(chars[j]);
            if !(prev_is_cjk && next_is_cjk) {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn extract_numbers(s: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            if let Ok(n) = current.parse::<u32>() {
                out.push(n);
            }
            current.clear();
        }
    }
    if !current.is_empty() {
        if let Ok(n) = current.parse::<u32>() {
            out.push(n);
        }
    }
    out
}

/// 从页面末尾几行提取印刷页码。返回 None 表示无法判断（调用方不应乱猜）。
///
/// 支持：`第 12 页`、`第12页 共30页`、`- 12 -`、`Page 12`、`P12`、`12 / 30`、纯数字行。
pub fn extract_printed_page_number(text: &str) -> Option<u32> {
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    // 页脚通常在最后 3 行；从后往前找，优先带“页 / Page / /”的格式。
    let tail = &lines[lines.len().saturating_sub(3)..];
    let mut standalone_candidate: Option<u32> = None;

    for &line in tail.iter().rev() {
        let lower = line.to_ascii_lowercase();

        // 第 N 页 / 第N页 共M页
        if let Some(pos) = line.find('第') {
            let after = &line[pos + '第'.len_utf8()..];
            if let Some(end) = after.find('页') {
                let nums = extract_numbers(&after[..end]);
                if let Some(&n) = nums.first() {
                    if n > 0 {
                        return Some(n);
                    }
                }
            }
        }

        // Page N / P N
        if lower.starts_with("page") || lower.starts_with("p ") || lower.starts_with("p.") {
            if let Some(&n) = extract_numbers(&lower).first() {
                if n > 0 {
                    return Some(n);
                }
            }
        }

        // - N - / — N — / N / M / 第N页共M页（上一分支已覆盖）
        if line.contains('/') {
            if let Some(&n) = extract_numbers(line).first() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
        let stripped = line
            .trim_matches(|c: char| c == '-' || c == '—' || c == '_' || c == '·' || c == '|' || c == ' ')
            .trim();
        if !stripped.is_empty() && stripped.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = stripped.parse::<u32>() {
                if n > 0 && n < 10000 && standalone_candidate.is_none() {
                    standalone_candidate = Some(n);
                }
            }
            continue;
        }

        // 形如 "- 12 -" 的装饰页码
        let nums = extract_numbers(line);
        if nums.len() == 1 {
            let n = nums[0];
            let has_decoration = line.contains('-') || line.contains('—') || line.contains('页');
            if has_decoration && n > 0 && n < 10000 && standalone_candidate.is_none() {
                standalone_candidate = Some(n);
            }
        }
    }

    // 单独数字行容易把日期/金额误判：只在 1..=4 位且不是 19xx/20xx 年份时接受。
    standalone_candidate.filter(|&n| !(1900..=2100).contains(&n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_contract_text_is_usable_native() {
        let text = "甲方（采购人）：某某单位\n乙方（供应商）：某某科技有限公司\n第一条 合同标的\n \
                    本合同项下采购内容为网络安全设备及配套服务，合同总金额为人民币壹佰万元整。\n\
                    第二条 付款方式\n合同签订后三十日内支付百分之三十预付款，验收合格后支付尾款。";
        let m = analyze_native_text(text);
        assert!(m.usable, "中文合同原生文本应可用: {:?}", m.reasons);
        assert!(m.cjk_chars > 40);
    }

    #[test]
    fn empty_or_too_short_text_needs_ocr() {
        let m = analyze_native_text("第 3 页");
        assert!(!m.usable);
        assert!(m.reasons.iter().any(|r| r.contains("native_chars_below_min")));
    }

    #[test]
    fn garbled_replacement_chars_need_ocr() {
        let text = "甲方乙方合同".repeat(10) + "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}";
        let m = analyze_native_text(&text);
        assert!(m.replacement_ratio > MAX_REPLACEMENT_RATIO);
        assert!(!m.usable);
    }

    #[test]
    fn long_ascii_gibberish_is_rejected() {
        let garbage = "A".repeat(120);
        let text = format!("{}\n{}\n{}", garbage, garbage, garbage);
        let m = analyze_native_text(&text);
        assert!(m.long_token_ratio > 0.9);
        assert!(!m.usable);
    }

    #[test]
    fn clean_native_text_preserves_paragraphs_and_cjk() {
        let cleaned = clean_native_text("  第一条  合同标的\r\n\r\n\r\n  甲 方 乙 方  ");
        assert_eq!(cleaned, "第一条合同标的\n\n甲方乙方");
    }

    #[test]
    fn printed_page_extract_variants() {
        assert_eq!(extract_printed_page_number("正文内容\n第 12 页 共 30 页"), Some(12));
        assert_eq!(extract_printed_page_number("正文内容\n- 7 -"), Some(7));
        assert_eq!(extract_printed_page_number("正文内容\nPage 9"), Some(9));
        assert_eq!(extract_printed_page_number("正文内容\n13 / 40"), Some(13));
        assert_eq!(extract_printed_page_number("正文内容\n2026-12-30"), None);
    }
}
