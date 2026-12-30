//! 文档结构树构建（Phase 2）。
//!
//! 输入优先级：PDF 书签 > 目录映射 > 正文标题启发式 > 单一“全文”节点。
//! 输出扁平节点数组（含 parent 索引与页范围）以及每页的 section_path，
//! 供 doc_nodes / pdf_pages.section_path / 前端关键页地图使用。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::services::toc_parser::ResolvedTocEntry;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub title: String,
    /// 1-based PDF 物理页。
    pub page_number: i32,
    /// 0-based 书签深度。
    pub level: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructurePage {
    pub page_number: i32,
    pub text: String,
    pub printed_page: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltNode {
    /// 父节点在 `nodes` 中的索引。
    pub parent_index: Option<usize>,
    pub node_type: String,
    pub title: String,
    pub level: u32,
    pub page_start: i32,
    pub page_end: i32,
    pub printed_page_start: Option<u32>,
    pub anchor_text: Option<String>,
    pub order_index: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltStructure {
    pub nodes: Vec<BuiltNode>,
    /// page_number -> "第一章 总则 > 1.1 定义"
    pub page_section_paths: BTreeMap<i32, String>,
}

struct RawNode {
    title: String,
    page_start: i32,
    level: u32,
    node_type: String,
    printed_page_start: Option<u32>,
    anchor_text: Option<String>,
}

fn node_type_for_level(level: u32) -> &'static str {
    match level {
        0 => "chapter",
        1 => "section",
        2 => "subsection",
        _ => "clause",
    }
}

/// 从正文中识别标题行（每页最多一个），作为无书签/无目录时的兜底。
fn heading_from_page(text: &str) -> Option<(String, u32)> {
    for raw_line in text.lines().take(12) {
        let line = raw_line.trim();
        let count = line.chars().count();
        if count < 2 || count > 48 {
            continue;
        }
        if line.starts_with("第") && (line.contains('章') || line.contains('节') || line.contains('条'))
        {
            let level = if line.contains('章') {
                0
            } else if line.contains('节') {
                1
            } else {
                2
            };
            return Some((line.to_string(), level));
        }
        if line.starts_with("附录") || line.starts_with("附件") {
            return Some((line.to_string(), 0));
        }
        // "1.2 标题" / "1、标题"（避免把含句号的长正文判成标题）
        let prefix_end = line
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_digit() || *c == '.' || *c == '、' || *c == ' ')
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if prefix_end > 0 && prefix_end < line.len() {
            let prefix = &line[..prefix_end];
            let digits = prefix.chars().filter(|c| c.is_ascii_digit()).count();
            let dots = prefix.chars().filter(|c| *c == '.').count();
            if digits > 0 && (dots > 0 || prefix.contains('、')) && !line.ends_with('。') {
                let level = (dots.max(1)) as u32;
                return Some((line.to_string(), level));
            }
        }
    }
    None
}

/// 构建章节树。`bookmarks` 与 `toc` 至少传一个；两者都有时书签优先。
pub fn build_structure(
    page_count: i32,
    bookmarks: &[BookmarkEntry],
    toc: &[ResolvedTocEntry],
    pages: &[StructurePage],
) -> BuiltStructure {
    let n = page_count.max(1);
    let mut raw: Vec<RawNode> = Vec::new();

    let valid_bookmarks: Vec<&BookmarkEntry> = bookmarks
        .iter()
        .filter(|b| b.page_number >= 1 && b.page_number <= n && !b.title.trim().is_empty())
        .collect();

    if !valid_bookmarks.is_empty() {
        for b in valid_bookmarks {
            raw.push(RawNode {
                title: b.title.trim().to_string(),
                page_start: b.page_number,
                level: b.level,
                node_type: node_type_for_level(b.level).to_string(),
                printed_page_start: None,
                anchor_text: None,
            });
        }
    } else if toc.len() >= 2 {
        for t in toc {
            if t.physical_page < 1 || t.physical_page > n || t.entry.title.trim().is_empty() {
                continue;
            }
            raw.push(RawNode {
                title: t.entry.title.trim().to_string(),
                page_start: t.physical_page,
                level: t.entry.level.saturating_sub(1),
                node_type: node_type_for_level(t.entry.level.saturating_sub(1)).to_string(),
                printed_page_start: Some(t.entry.printed_page),
                anchor_text: None,
            });
        }
    } else {
        for p in pages {
            if p.page_number < 1 || p.page_number > n {
                continue;
            }
            if let Some((title, level)) = heading_from_page(&p.text) {
                raw.push(RawNode {
                    title,
                    page_start: p.page_number,
                    level,
                    node_type: node_type_for_level(level).to_string(),
                    printed_page_start: p.printed_page,
                    anchor_text: None,
                });
            }
        }
        if raw.len() < 2 {
            raw.clear();
            raw.push(RawNode {
                title: "全文".to_string(),
                page_start: 1,
                level: 0,
                node_type: "document".to_string(),
                printed_page_start: None,
                anchor_text: None,
            });
        }
    }

    // 稳定排序：页升序，页内保持原始顺序（书签/目录顺序）。
    let mut indexed: Vec<(usize, RawNode)> = raw.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| {
        a.1.page_start
            .cmp(&b.1.page_start)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut nodes: Vec<BuiltNode> = Vec::with_capacity(indexed.len());
    let mut stack: Vec<usize> = Vec::new();

    for (_, r) in indexed.into_iter() {
        // 同级或更浅的新节点关闭之前的节点页范围。
        while let Some(&top_idx) = stack.last() {
            if nodes[top_idx].level >= r.level {
                let end = (r.page_start - 1).max(nodes[top_idx].page_start);
                nodes[top_idx].page_end = end;
                stack.pop();
            } else {
                break;
            }
        }
        let parent_index = stack.last().copied();
        let idx = nodes.len();
        nodes.push(BuiltNode {
            parent_index,
            node_type: r.node_type,
            title: r.title,
            level: r.level,
            page_start: r.page_start,
            page_end: n,
            printed_page_start: r.printed_page_start,
            anchor_text: r.anchor_text,
            order_index: idx as i32,
        });
        stack.push(idx);
    }
    while let Some(idx) = stack.pop() {
        nodes[idx].page_end = n;
    }

    // 修正同页节点的 page_end >= page_start。
    for node in nodes.iter_mut() {
        if node.page_end < node.page_start {
            node.page_end = node.page_start;
        }
    }

    // 每页取“包含该页的最深节点”的完整路径。
    let mut page_section_paths: BTreeMap<i32, String> = BTreeMap::new();
    for page in 1..=n {
        let mut best: Option<usize> = None;
        for (idx, node) in nodes.iter().enumerate() {
            if page >= node.page_start && page <= node.page_end {
                let better = match best {
                    None => true,
                    Some(b) => node.level > nodes[b].level || (node.level == nodes[b].level && idx > b),
                };
                if better {
                    best = Some(idx);
                }
            }
        }
        if let Some(mut idx) = best {
            let mut parts: Vec<String> = Vec::new();
            let mut guard = 0;
            loop {
                parts.push(nodes[idx].title.clone());
                match nodes[idx].parent_index {
                    Some(p) if guard < 16 => {
                        idx = p;
                        guard += 1;
                    }
                    _ => break,
                }
            }
            parts.reverse();
            page_section_paths.insert(page, parts.join(" > "));
        } else {
            page_section_paths.insert(page, "正文".to_string());
        }
    }

    BuiltStructure {
        nodes,
        page_section_paths,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::toc_parser::TocEntry;

    fn resolved(title: &str, printed: u32, physical: i32, level: u32) -> ResolvedTocEntry {
        ResolvedTocEntry {
            entry: TocEntry {
                title: title.to_string(),
                printed_page: printed,
                level,
                source_page: Some(2),
                raw: String::new(),
            },
            physical_page: physical,
        }
    }

    #[test]
    fn bookmark_tree_nests_and_closes_ranges() {
        let bookmarks = vec![
            BookmarkEntry { title: "第一章 总则".into(), page_number: 3, level: 0 },
            BookmarkEntry { title: "1.1 定义".into(), page_number: 3, level: 1 },
            BookmarkEntry { title: "1.2 解释".into(), page_number: 5, level: 1 },
            BookmarkEntry { title: "第二章 付款".into(), page_number: 10, level: 0 },
        ];
        let built = build_structure(30, &bookmarks, &[], &[]);
        assert_eq!(built.nodes.len(), 4);
        assert_eq!(built.nodes[0].parent_index, None);
        assert_eq!(built.nodes[1].parent_index, Some(0));
        assert_eq!(built.nodes[0].page_end, 9);
        assert_eq!(built.nodes[1].page_end, 4);
        assert_eq!(built.nodes[3].page_end, 30);
        assert!(built.page_section_paths[&4].contains("第一章 总则 > 1.1 定义"));
        assert_eq!(built.page_section_paths[&10], "第二章 付款");
    }

    #[test]
    fn toc_used_when_bookmarks_missing() {
        let toc = vec![
            resolved("第一章 总则", 1, 5, 1),
            resolved("第二章 付款方式", 6, 10, 1),
        ];
        let built = build_structure(20, &[], &toc, &[]);
        assert_eq!(built.nodes.len(), 2);
        assert_eq!(built.nodes[0].page_start, 5);
        assert_eq!(built.nodes[0].page_end, 9);
        assert_eq!(built.page_section_paths[&12], "第二章 付款方式");
    }

    #[test]
    fn heading_fallback_and_single_document_fallback() {
        let pages = vec![
            StructurePage { page_number: 1, text: "第一章 总则\n正文".into(), printed_page: None },
            StructurePage { page_number: 2, text: "第二章 付款\n正文".into(), printed_page: None },
        ];
        let built = build_structure(2, &[], &[], &pages);
        assert_eq!(built.nodes.len(), 2);
        assert_eq!(built.nodes[0].title, "第一章 总则");

        let built = build_structure(2, &[], &[], &[]);
        assert_eq!(built.nodes.len(), 1);
        assert_eq!(built.nodes[0].title, "全文");
        assert_eq!(built.page_section_paths[&2], "全文");
    }
}
