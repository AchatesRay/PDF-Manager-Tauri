//! 父子分块（Phase 2，RAGFlow 式层级分块）。
//!
//! - parent：章节/段落上下文（约 1200~3000 字），用于召回后扩写与审计；
//! - child：可检索的细粒度块（约 450 字，重叠 80 字），每个 child 指向 parent；
//! - 分块只覆盖“已有可检索文本”的页，跳过页不会凭空生成块。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::services::structure_builder::BuiltStructure;

/// parent 块目标上限（字符）。
pub const PARENT_TARGET_CHARS: usize = 3000;
/// child 块目标长度（字符）。
pub const CHILD_TARGET_CHARS: usize = 450;
/// child 块重叠长度（字符）。
pub const CHILD_OVERLAP_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkDraft {
    pub node_index: Option<usize>,
    /// 指向 `chunks` 中 parent 块的索引；parent 自身为 None。
    pub parent_chunk_index: Option<usize>,
    /// "parent" / "child"
    pub chunk_type: String,
    pub page_start: i32,
    pub page_end: i32,
    pub text: String,
    pub token_count: i32,
    pub role: Option<String>,
    pub section_path: Option<String>,
    pub content_hash: String,
}

/// FNV-1a 64 位内容哈希（十六进制），用于幂等与变更检测。
pub fn content_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

fn non_ws_len(text: &str) -> i32 {
    text.chars().filter(|c| !c.is_whitespace()).count() as i32
}

/// 按字符窗口切分文本，优先在换行/句末标点处断开；带 overlap。
fn split_windows(text: &str, target: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= target {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let hard_end = (start + target).min(chars.len());
        let mut end = hard_end;
        if hard_end < chars.len() {
            // 在窗口后 30% 范围内回退到最近的换行/句末标点。
            let search_floor = start + (target * 7 / 10).min(target.saturating_sub(1));
            let mut best: Option<usize> = None;
            for i in (search_floor..hard_end).rev() {
                let c = chars[i];
                if c == '\n' || matches!(c, '。' | '；' | ';' | '！' | '？' | '.' | '!') {
                    best = Some(i + 1);
                    break;
                }
            }
            if let Some(b) = best {
                end = b;
            }
        }
        if end <= start {
            end = hard_end.max(start + 1);
        }
        let piece: String = chars[start..end].iter().collect();
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
        if end >= chars.len() {
            break;
        }
        let next_start = end.saturating_sub(overlap.min(target / 3));
        start = if next_start > start { next_start } else { end };
    }
    out
}

fn node_path(structure: &BuiltStructure, node_index: usize) -> String {
    let mut parts = Vec::new();
    let mut current = Some(node_index);
    let mut guard = 0;
    while let Some(idx) = current {
        if idx >= structure.nodes.len() || guard >= 16 {
            break;
        }
        parts.push(structure.nodes[idx].title.clone());
        current = structure.nodes[idx].parent_index;
        guard += 1;
    }
    parts.reverse();
    parts.join(" > ")
}

fn role_for_range(page_roles: &BTreeMap<i32, String>, start: i32, end: i32) -> Option<String> {
    for p in start..=end {
        if let Some(r) = page_roles.get(&p) {
            if r != "unknown" && r != "body" {
                return Some(r.clone());
            }
        }
    }
    page_roles.get(&start).cloned()
}

fn push_chunks_for_text(
    out: &mut Vec<ChunkDraft>,
    node_index: Option<usize>,
    page_start: i32,
    page_end: i32,
    section_path: Option<String>,
    role: Option<String>,
    text: &str,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    for parent_text in split_windows(trimmed, PARENT_TARGET_CHARS, 0) {
        let parent_idx = out.len();
        out.push(ChunkDraft {
            node_index,
            parent_chunk_index: None,
            chunk_type: "parent".to_string(),
            page_start,
            page_end,
            text: parent_text.clone(),
            token_count: non_ws_len(&parent_text),
            role: role.clone(),
            section_path: section_path.clone(),
            content_hash: content_hash(&parent_text),
        });
        for child_text in split_windows(&parent_text, CHILD_TARGET_CHARS, CHILD_OVERLAP_CHARS) {
            out.push(ChunkDraft {
                node_index,
                parent_chunk_index: Some(parent_idx),
                chunk_type: "child".to_string(),
                page_start,
                page_end,
                text: child_text.clone(),
                token_count: non_ws_len(&child_text),
                role: role.clone(),
                section_path: section_path.clone(),
                content_hash: content_hash(&child_text),
            });
        }
    }
}

/// 构建父子块。`page_texts` 仅包含有文本的页（page_number -> text）。
pub fn build_chunks(
    structure: &BuiltStructure,
    page_texts: &BTreeMap<i32, String>,
    page_roles: &BTreeMap<i32, String>,
) -> Vec<ChunkDraft> {
    let mut out: Vec<ChunkDraft> = Vec::new();
    let mut covered_pages: BTreeMap<i32, bool> = BTreeMap::new();

    for (node_idx, node) in structure.nodes.iter().enumerate() {
        let mut parts: Vec<String> = Vec::new();
        let mut first_page: Option<i32> = None;
        let mut last_page: Option<i32> = None;
        for page in node.page_start..=node.page_end {
            if let Some(text) = page_texts.get(&page) {
                if !text.trim().is_empty() {
                    parts.push(text.trim().to_string());
                    covered_pages.insert(page, true);
                    if first_page.is_none() {
                        first_page = Some(page);
                    }
                    last_page = Some(page);
                }
            }
        }
        let Some(start) = first_page else { continue };
        let end = last_page.unwrap_or(start);
        let joined = parts.join("\n");
        let path = node_path(structure, node_idx);
        let role = role_for_range(page_roles, start, end);
        push_chunks_for_text(
            &mut out,
            Some(node_idx),
            start,
            end,
            Some(path),
            role,
            &joined,
        );
    }

    // 节点页范围之外的散页（如封面/目录早于第一个书签）按连续区段合并。
    let mut leftovers: Vec<i32> = page_texts
        .iter()
        .filter(|(page, text)| !covered_pages.contains_key(page) && !text.trim().is_empty())
        .map(|(page, _)| *page)
        .collect();
    leftovers.sort_unstable();

    let mut i = 0usize;
    while i < leftovers.len() {
        let start = leftovers[i];
        let mut end = start;
        let mut parts = Vec::new();
        while i < leftovers.len() && leftovers[i] == end {
            if let Some(text) = page_texts.get(&leftovers[i]) {
                parts.push(text.trim().to_string());
            }
            if i + 1 < leftovers.len() && leftovers[i + 1] == end + 1 {
                end += 1;
                i += 1;
            } else {
                break;
            }
        }
        let joined = parts.join("\n");
        let role = role_for_range(page_roles, start, end);
        push_chunks_for_text(&mut out, None, start, end, Some("正文".to_string()), role, &joined);
        i += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::structure_builder::{build_structure, BookmarkEntry, StructurePage};

    fn sample_structure() -> BuiltStructure {
        let bookmarks = vec![
            BookmarkEntry { title: "第一章 总则".into(), page_number: 1, level: 0 },
            BookmarkEntry { title: "第二章 付款".into(), page_number: 2, level: 0 },
        ];
        build_structure(2, &bookmarks, &[], &[])
    }

    #[test]
    fn parent_and_child_chunks_are_linked() {
        let structure = sample_structure();
        let mut pages = BTreeMap::new();
        pages.insert(1, "第一章总则内容。".repeat(80));
        pages.insert(2, "第二章付款方式为验收后支付。".repeat(80));
        let mut roles = BTreeMap::new();
        roles.insert(2, "body".to_string());

        let chunks = build_chunks(&structure, &pages, &roles);
        assert!(chunks.iter().any(|c| c.chunk_type == "parent"));
        assert!(chunks.iter().any(|c| c.chunk_type == "child"));
        let parent_indices: Vec<usize> = chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| c.chunk_type == "parent")
            .map(|(i, _)| i)
            .collect();
        for (i, c) in chunks.iter().enumerate() {
            if c.chunk_type == "child" {
                let pid = c.parent_chunk_index.expect("child 必须指向 parent");
                assert!(pid < i, "parent 必须先于 child");
                assert!(parent_indices.contains(&pid));
                assert!(c.text.chars().count() <= CHILD_TARGET_CHARS + CHILD_OVERLAP_CHARS);
            }
        }
    }

    #[test]
    fn leftover_pages_get_chunks() {
        let bookmarks = vec![BookmarkEntry { title: "第二章".into(), page_number: 5, level: 0 }];
        let structure = build_structure(6, &bookmarks, &[], &[]);
        let mut pages = BTreeMap::new();
        pages.insert(1, "封面与目录说明文字".repeat(20));
        pages.insert(5, "正文内容".repeat(40));
        let chunks = build_chunks(&structure, &pages, &BTreeMap::new());
        assert!(chunks.iter().any(|c| c.section_path.as_deref() == Some("正文")));
        assert!(chunks.iter().any(|c| c.section_path.as_deref() == Some("第二章")));
    }

    #[test]
    fn hash_is_stable_and_content_sensitive() {
        assert_eq!(content_hash("abc"), content_hash("abc"));
        assert_ne!(content_hash("abc"), content_hash("abd"));
    }
}
