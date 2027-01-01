//! 关键页优先索引管线与新命令（Phase 1 / Phase 2）。
//!
//! 设计约束：
//! - 所有重活（文档分析、OCR、Tantivy 写入）都在独立工作线程中执行，
//!   同步 Tauri 命令只做参数校验与入队（避免 IPC 冻结，见 MEMORY m12）；
//! - 原生文本/书签/视觉体检统一走 `PdfService` 的唯一 pdfium 线程（m13）；
//! - 跳过的页绝不写 `ocr_status='done'`，覆盖度由 `coverage_state` 如实表达（m3）；
//! - 索引写入使用 `replace_pages` 幂等覆盖，避免重复命中。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Condvar, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use tauri::{Emitter, Manager, State};
use tracing::{debug, error, info, warn};

use crate::commands::settings::DEFAULT_OCR_MAX_IMAGE_DIMENSION;
use crate::db::{
    get_setting, Db, SETTING_OCR_MAX_IMAGE_DIMENSION, SETTING_OCR_PREPROCESS_MODE,
    SETTING_PROCUREMENT_MAX_PAGES,
};
use crate::models::{
    CoverageState, DocNodeInfo, ExpandedSearchResponse, IndexCoverage, IndexMode, IndexProgress,
    IndexState, KeyPageInfo, KeyPageMap, ProcurementSegmentInfo, SupplementPage, TextSource,
};
use crate::services::chunk_service::{build_chunks, content_hash};
use crate::services::contract_roles::looks_like_toc;
use crate::services::index_job::IndexRuntime;
use crate::services::memory_monitor::{can_start_task, estimate_task_memory, is_low_memory};
use crate::services::model_manager::ModelType;
use crate::services::native_text::{clean_native_text, extract_printed_page_number};
use crate::services::ocr_service::{
    high_res_retry_dimension, is_suspect_page, measure_page_visual, ocr_text_score, OcrService,
    PreprocessMode,
};
use crate::services::page_selector::{
    plan_pages, PageSignal, SelectionInput, SelectionPlan, VisualSignal, SHORT_DOC_PAGE_LIMIT,
};
use crate::services::pdf_service::{classify_pdf_type, DocumentAnalysis, PdfService};
use crate::services::procurement_locator::{
    detect_rotation_suspect, plan_procurement_pages, probe_image_with_rotation, ProbeText,
    ProcurementPageInput, ProcurementPlan, DEFAULT_PROCUREMENT_MAX_PAGES,
    PROBE_RENDER_DIMENSION, REASON_BUDGET_CAP, REASON_PENDING, REASON_SKIPPED,
};
use crate::services::query_expander::{
    detect_query_intents, expand_query, retrieval_terms, suggested_page_roles,
};
use crate::services::search_service::{PageIndexEntry, SearchResult, SearchService};
use crate::services::structure_builder::{build_structure, BookmarkEntry, StructurePage};
use crate::services::toc_parser::{
    estimate_page_offset, parse_toc_pages, parse_toc_text, resolve_toc, ResolvedTocEntry,
};

/// 当前索引管线版本（对应 schema v7）。
pub const PIPELINE_VERSION: i32 = 7;

// ============================================================================
// 公共命令
// ============================================================================

/// 启动关键页优先索引（异步：命令立即返回，进度通过 `index-progress` 事件推送）。
///
/// - `mode`: `auto`（默认）/ `key_page` / `full` / `procurement`
///   （`auto`：≤12 页 full；>12 页扫描型 procurement；其余 key_page）
/// - `force`: 清空既有页结果与搜索索引后重跑；`false` 时采购模式可断点续跑
#[tauri::command]
pub fn start_index(
    pdf_id: i64,
    mode: Option<String>,
    force: Option<bool>,
    db: State<'_, Db>,
    search_service: State<'_, Mutex<SearchService>>,
    index_runtime: State<'_, IndexRuntime>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let requested_mode = parse_requested_mode(mode.as_deref())?;

    // 先占用运行槽，再做任何清理：避免 force 把正在执行任务的页结果删掉后
    // 才因 try_begin 失败返回，造成数据库半清空、搜索索引失配。
    if !index_runtime.try_begin(pdf_id) {
        return Err("该 PDF 正在建立索引或补扫单页，请等待当前任务完成".to_string());
    }

    let prepared = (|| -> Result<(), String> {
        {
            let conn = db.lock().map_err(|e| {
                error!("获取数据库锁失败: {}", e);
                format!("数据库锁定失败: {}", e)
            })?;
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pdfs WHERE id = ?1",
                    params![pdf_id],
                    |r| r.get(0),
                )
                .map_err(|e| format!("查询 PDF 失败: {}", e))?;
            if exists == 0 {
                return Err(format!("PDF 不存在: {}", pdf_id));
            }
        }

        if force.unwrap_or(false) {
            let mut conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
            // 清理与状态重置必须原子提交：否则中途失败会留下“页已删、状态未重置”的半清空库。
            let tx = conn
                .transaction()
                .map_err(|e| format!("开启 force 清理事务失败: {}", e))?;
            tx.execute("DELETE FROM pdf_pages WHERE pdf_id = ?1", params![pdf_id])
                .map_err(|e| format!("清除旧页面结果失败: {}", e))?;
            tx.execute("DELETE FROM doc_chunks WHERE pdf_id = ?1", params![pdf_id])
                .map_err(|e| format!("清除旧分块失败: {}", e))?;
            tx.execute("DELETE FROM doc_nodes WHERE pdf_id = ?1", params![pdf_id])
                .map_err(|e| format!("清除旧节点失败: {}", e))?;
            tx.execute(
                "UPDATE pdfs SET status = 'pending', index_state = 'not_started',
                     indexed_pages = 0, key_pages = 0, analysis_version = 0,
                     error_message = NULL, updated_at = datetime('now')
                 WHERE id = ?1",
                params![pdf_id],
            )
            .map_err(|e| format!("重置索引状态失败: {}", e))?;
            tx.commit()
                .map_err(|e| format!("提交 force 清理事务失败: {}", e))?;
            drop(conn);
            if let Ok(mut ss) = search_service.lock() {
                if let Err(e) = ss.delete_pdf(pdf_id as u64) {
                    warn!("force 重新索引时删除搜索索引失败: pdf_id={}, {}", pdf_id, e);
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = prepared {
        index_runtime.finish(pdf_id);
        return Err(e);
    }

    spawn_index_worker(app_handle, pdf_id, requested_mode);
    Ok(())
}

/// 查询单个 PDF 的覆盖度汇总。
#[tauri::command]
pub fn get_index_coverage(pdf_id: i64, db: State<'_, Db>) -> Result<IndexCoverage, String> {
    let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
    compute_index_coverage(&conn, pdf_id)
}

/// 查询关键页地图：覆盖度 + 逐页关键性/角色 + 章节结构树。
#[tauri::command]
pub fn get_key_page_map(pdf_id: i64, db: State<'_, Db>) -> Result<KeyPageMap, String> {
    let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
    let coverage = compute_index_coverage(&conn, pdf_id)?;

    let mut stmt = conn
        .prepare(
            "SELECT page_number,
                    COALESCE(page_role, 'unknown'),
                    COALESCE(key_score, 0),
                    COALESCE(key_reasons, '[]'),
                    COALESCE(is_key, 0),
                    COALESCE(coverage_state, 'unindexed'),
                    COALESCE(text_source, 'none'),
                    section_path,
                    printed_page,
                    LENGTH(COALESCE(ocr_text, '')),
                    CASE WHEN TRIM(COALESCE(ocr_text, '')) = '' THEN NULL
                         ELSE SUBSTR(ocr_text, 1, 120) END
             FROM pdf_pages
             WHERE pdf_id = ?1
             ORDER BY page_number ASC",
        )
        .map_err(|e| format!("准备关键页查询失败: {}", e))?;

    let rows = stmt
        .query_map(params![pdf_id], |row| {
            let reasons_raw: String = row.get(3)?;
            let reasons: Vec<String> = serde_json::from_str(&reasons_raw).unwrap_or_default();
            let is_key: i32 = row.get(4)?;
            let preview: Option<String> = row.get(10)?;
            Ok(KeyPageInfo {
                page_number: row.get(0)?,
                role: row.get(1)?,
                key_score: row.get(2)?,
                reasons,
                is_key: is_key != 0,
                coverage_state: row.get(5)?,
                text_source: row.get(6)?,
                section_path: row.get(7)?,
                printed_page: row.get(8)?,
                char_count: row.get(9)?,
                preview,
            })
        })
        .map_err(|e| format!("执行关键页查询失败: {}", e))?;

    let mut by_page: HashMap<i32, KeyPageInfo> = HashMap::new();
    for row in rows {
        let info = row.map_err(|e| format!("解析关键页数据失败: {}", e))?;
        by_page.insert(info.page_number, info);
    }

    let page_count = coverage.page_count.max(0);
    let mut pages: Vec<KeyPageInfo> = Vec::with_capacity(page_count as usize);
    for page_number in 1..=page_count {
        if let Some(info) = by_page.remove(&page_number) {
            pages.push(info);
        } else {
            pages.push(KeyPageInfo {
                page_number,
                role: "unknown".to_string(),
                key_score: 0.0,
                reasons: Vec::new(),
                is_key: false,
                coverage_state: "unindexed".to_string(),
                text_source: "none".to_string(),
                section_path: None,
                printed_page: None,
                char_count: 0,
                preview: None,
            });
        }
    }

    let mut node_stmt = conn
        .prepare(
            "SELECT id, parent_id, node_type, title, COALESCE(level, 0),
                    page_start, page_end, printed_page_start
             FROM doc_nodes
             WHERE pdf_id = ?1
             ORDER BY order_index ASC, id ASC",
        )
        .map_err(|e| format!("准备章节树查询失败: {}", e))?;
    let nodes: Vec<DocNodeInfo> = node_stmt
        .query_map(params![pdf_id], |row| {
            Ok(DocNodeInfo {
                id: row.get(0)?,
                parent_id: row.get(1)?,
                node_type: row.get(2)?,
                title: row.get(3)?,
                level: row.get(4)?,
                page_start: row.get(5)?,
                page_end: row.get(6)?,
                printed_page_start: row.get(7)?,
            })
        })
        .map_err(|e| format!("执行章节树查询失败: {}", e))?
        .filter_map(|r| r.ok())
        .collect();

    let (
        procurement_located,
        procurement_budget_limited,
        procurement_max_pages,
        procurement_segments,
    ) = load_procurement_map_fields(&conn, pdf_id, &coverage)?;

    Ok(KeyPageMap {
        pdf_id,
        filename: coverage.filename.clone(),
        page_count,
        index_mode: coverage.index_mode.clone(),
        index_state: coverage.index_state.clone(),
        coverage,
        pages,
        nodes,
        procurement_located,
        procurement_budget_limited,
        procurement_max_pages,
        procurement_segments,
    })
}

/// 用户手动标记/取消关键页。标记的关键页在下次索引时必选 OCR，且不占预算。
#[tauri::command]
pub fn set_page_key(
    pdf_id: i64,
    page_number: i32,
    is_key: bool,
    db: State<'_, Db>,
) -> Result<(), String> {
    let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
    apply_page_key(&conn, pdf_id, page_number, is_key)
}

/// 取消索引任务：
/// - 仍在队列中：直接出队并立即结算为 cancelled（无需等前序任务跑完）；
/// - 正在运行：写入协作式取消标记，在当前页边界生效。
#[tauri::command]
pub fn cancel_index_job(
    pdf_id: i64,
    index_runtime: State<'_, IndexRuntime>,
    scheduler: State<'_, IndexScheduler>,
    app_handle: tauri::AppHandle,
) -> Result<bool, String> {
    if scheduler.cancel_queued(pdf_id) {
        mark_queued_task_cancelled(&app_handle, pdf_id);
        index_runtime.finish(pdf_id);
        return Ok(true);
    }
    Ok(index_runtime.cancel(pdf_id))
}

/// 单页按需 OCR（后台执行，完成后写入搜索索引并推送 `index-progress`）。
#[tauri::command]
pub fn ocr_page(
    pdf_id: i64,
    page_number: i32,
    db: State<'_, Db>,
    index_runtime: State<'_, IndexRuntime>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let page_count: i32 = conn
            .query_row(
                "SELECT page_count FROM pdfs WHERE id = ?1",
                params![pdf_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("查询 PDF 失败: {}", e))?
            .ok_or_else(|| format!("PDF 不存在: {}", pdf_id))?;
        if page_number < 1 || page_number > page_count {
            return Err(format!(
                "页码超出范围: {}（共 {} 页）",
                page_number, page_count
            ));
        }
    }

    if index_runtime.is_active(pdf_id) {
        return Err("该 PDF 正在建立索引，请等待当前任务完成".to_string());
    }

    if spawn_supplement_page(app_handle, pdf_id, page_number) {
        Ok(())
    } else {
        Err("该页正在识别中，请稍候".to_string())
    }
}

/// 带查询扩展与覆盖度提示的搜索。
///
/// 当结果不足且存在 `pending_scan` 页时，后台自动补扫最相关的前几页，
/// 并在响应中标记 `scan_started`，避免“搜不到”被误判为“文档里没有”。
#[tauri::command]
pub fn search_with_expansion(
    query: String,
    folder_id: Option<i64>,
    pdf_id: Option<i64>,
    db: State<'_, Db>,
    search_service: State<'_, Mutex<SearchService>>,
    index_runtime: State<'_, IndexRuntime>,
    app_handle: tauri::AppHandle,
) -> Result<ExpandedSearchResponse, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(ExpandedSearchResponse {
            results: Vec::new(),
            pending_scan_pages: Vec::new(),
            scan_started: false,
            expanded_terms: Vec::new(),
            coverage_notice: None,
        });
    }

    let expanded_terms = expand_query(trimmed);

    // 1) 原查询 + 扩展词搜索（结果不足时才扩展，控制延迟）。
    let mut results: Vec<SearchResult> = {
        let svc = search_service
            .lock()
            .map_err(|e| format!("搜索服务锁定失败: {}", e))?;
        let base = svc
            .search(trimmed, folder_id, 50)
            .map_err(|e| format!("搜索失败: {}", e))?;
        let mut merged: HashMap<u64, SearchResult> =
            base.into_iter().map(|r| (r.page_id, r)).collect();
        if merged.len() < 5 {
            for term in expanded_terms.iter().take(6) {
                if let Ok(extra) = svc.search(term, folder_id, 20) {
                    for r in extra {
                        merged.entry(r.page_id).or_insert(r);
                    }
                }
            }
        }
        merged.into_values().collect()
    };
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(50);

    // 2) 汇总未扫描候选页与总数。
    let (pending_total, pending_candidates) = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        collect_pending_candidates(&conn, folder_id, pdf_id, trimmed)?
    };

    let pending_scan_pages: Vec<SupplementPage> = pending_candidates
        .iter()
        .take(8)
        .map(|c| SupplementPage {
            pdf_id: c.pdf_id,
            page_number: c.page_number,
        })
        .collect();

    // 3) 结果不足时按需补扫（最多 3 页，跳过正在全量索引的 PDF）。
    let mut scan_started = false;
    if results.len() < 3 && !pending_candidates.is_empty() {
        for c in pending_candidates.iter().take(3) {
            if index_runtime.is_active(c.pdf_id) {
                continue;
            }
            if spawn_supplement_page(app_handle.clone(), c.pdf_id, c.page_number) {
                scan_started = true;
            }
        }
    }

    let coverage_notice = if pending_total > 0 {
        if results.is_empty() {
            Some(format!(
                "未找到匹配内容，但仍有 {} 个高价值页面尚未 OCR 扫描{}。",
                pending_total,
                if scan_started {
                    "，已自动开始补扫，完成后可重试搜索"
                } else {
                    "，可在关键页地图中手动补扫"
                }
            ))
        } else if scan_started {
            Some(format!(
                "结果可能不完整：仍有 {} 个高价值页面尚未扫描，已自动开始补扫。",
                pending_total
            ))
        } else {
            Some(format!(
                "结果可能不完整：仍有 {} 个高价值页面尚未扫描。",
                pending_total
            ))
        }
    } else {
        None
    };

    Ok(ExpandedSearchResponse {
        results,
        pending_scan_pages,
        scan_started,
        expanded_terms,
        coverage_notice,
    })
}

fn apply_page_key(
    conn: &Connection,
    pdf_id: i64,
    page_number: i32,
    is_key: bool,
) -> Result<(), String> {
    let page_count: i32 = conn
        .query_row(
            "SELECT page_count FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("查询 PDF 失败: {}", e))?
        .ok_or_else(|| format!("PDF 不存在: {}", pdf_id))?;
    if page_number < 1 || page_number > page_count {
        return Err(format!(
            "页码超出范围: {}（共 {} 页）",
            page_number, page_count
        ));
    }

    let existing_reasons: Option<String> = conn
        .query_row(
            "SELECT key_reasons FROM pdf_pages WHERE pdf_id = ?1 AND page_number = ?2",
            params![pdf_id, page_number],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("查询页面失败: {}", e))?;

    let mut reasons: Vec<String> = existing_reasons
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    if is_key {
        if !reasons.iter().any(|r| r == "manual") {
            reasons.push("manual".to_string());
        }
    } else {
        reasons.retain(|r| r != "manual");
    }
    let reasons_json = serde_json::to_string(&reasons).unwrap_or_else(|_| "[]".to_string());
    let key_flag = if is_key { 1i32 } else { 0i32 };

    let affected = conn
        .execute(
            "UPDATE pdf_pages
             SET is_key = ?1,
                 key_reasons = ?2,
                 key_score = CASE WHEN ?1 = 1 THEN MAX(COALESCE(key_score, 0), 60.0) ELSE key_score END,
                 pipeline_version = ?3
             WHERE pdf_id = ?4 AND page_number = ?5",
            params![
                key_flag,
                reasons_json.as_str(),
                PIPELINE_VERSION,
                pdf_id,
                page_number
            ],
        )
        .map_err(|e| format!("更新关键页标记失败: {}", e))?;

    if affected == 0 {
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_status, text_source, is_key, key_score, key_reasons,
                  coverage_state, pipeline_version)
             VALUES (?1, ?2, 'pending', 'none', ?3, ?4, ?5, 'unindexed', ?6)",
            params![
                pdf_id,
                page_number,
                key_flag,
                if is_key { 60.0f32 } else { 0.0f32 },
                reasons_json.as_str(),
                PIPELINE_VERSION
            ],
        )
        .map_err(|e| format!("写入关键页标记失败: {}", e))?;
    }

    conn.execute(
        "UPDATE pdfs
         SET key_pages = (SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = ?1 AND is_key = 1),
             updated_at = datetime('now')
         WHERE id = ?1",
        params![pdf_id],
    )
    .map_err(|e| format!("更新 PDF 关键页计数失败: {}", e))?;

    Ok(())
}

// ============================================================================
// 覆盖度统计
// ============================================================================

fn parse_requested_mode(mode: Option<&str>) -> Result<Option<IndexMode>, String> {
    match mode.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("auto") => Ok(None),
        Some("full") => Ok(Some(IndexMode::Full)),
        Some("key_page") | Some("keypage") => Ok(Some(IndexMode::KeyPage)),
        Some("procurement") | Some("procure") => Ok(Some(IndexMode::Procurement)),
        Some(other) => Err(format!(
            "未知索引模式: {}（可选 auto / key_page / full / procurement）",
            other
        )),
    }
}

fn compute_index_coverage(conn: &Connection, pdf_id: i64) -> Result<IndexCoverage, String> {
    let (filename, page_count, index_mode, index_state, analysis_version, key_pages_col): (
        String,
        i32,
        String,
        String,
        i32,
        i32,
    ) = conn
        .query_row(
            "SELECT filename, COALESCE(page_count, 0), COALESCE(index_mode, 'full'),
                    COALESCE(index_state, 'not_started'), COALESCE(analysis_version, 0),
                    COALESCE(key_pages, 0)
             FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("查询 PDF 覆盖度失败: {}", e))?
        .ok_or_else(|| format!("PDF 不存在: {}", pdf_id))?;

    let mut counts: HashMap<String, i32> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(coverage_state, 'unindexed'), COUNT(*)
                 FROM pdf_pages WHERE pdf_id = ?1 GROUP BY COALESCE(coverage_state, 'unindexed')",
            )
            .map_err(|e| format!("准备覆盖度查询失败: {}", e))?;
        let rows = stmt
            .query_map(params![pdf_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
            })
            .map_err(|e| format!("执行覆盖度查询失败: {}", e))?;
        for row in rows {
            let (state, count) = row.map_err(|e| format!("解析覆盖度失败: {}", e))?;
            counts.insert(state, count);
        }
    }

    let native_pages = *counts.get("native").unwrap_or(&0);
    let ocr_pages = *counts.get("ocr").unwrap_or(&0);
    let skipped_pages = *counts.get("skipped").unwrap_or(&0);
    let pending_scan_pages = *counts.get("pending_scan").unwrap_or(&0);
    let needs_review_pages = *counts.get("needs_review").unwrap_or(&0);
    let counted_total: i32 = counts.values().sum();
    let unindexed_pages =
        *counts.get("unindexed").unwrap_or(&0) + (page_count - counted_total).max(0);

    // 真正可搜索的页：覆盖度 native/ocr 且文本非空。
    let searchable_pages: i32 = conn
        .query_row(
            "SELECT COUNT(*) FROM pdf_pages
             WHERE pdf_id = ?1
               AND ocr_text IS NOT NULL AND TRIM(ocr_text) <> ''
               AND COALESCE(coverage_state, 'unindexed') IN ('native', 'ocr')",
            params![pdf_id],
            |r| r.get(0),
        )
        .unwrap_or(native_pages + ocr_pages);

    let key_pages: i32 = conn
        .query_row(
            "SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = ?1 AND COALESCE(is_key, 0) = 1",
            params![pdf_id],
            |r| r.get(0),
        )
        .unwrap_or(key_pages_col);

    let searchable_percent = if page_count > 0 {
        searchable_pages as f32 * 100.0 / page_count as f32
    } else {
        0.0
    };

    let ocr_denominator = ocr_pages + pending_scan_pages + needs_review_pages;
    let ocr_coverage_percent = if ocr_denominator > 0 {
        ocr_pages as f32 * 100.0 / ocr_denominator as f32
    } else {
        100.0
    };

    let is_procurement_mode = index_mode == IndexMode::Procurement.to_string()
        || index_state.starts_with("procurement_");
    let (procurement_segments, procurement_budget_limited_raw) = if is_procurement_mode {
        load_procurement_summary(conn, pdf_id)?
    } else {
        (Vec::new(), false)
    };
    let procurement_located = if is_procurement_mode {
        if index_state == IndexState::ProcurementUnlocated.as_str() {
            Some(false)
        } else if !procurement_segments.is_empty() {
            Some(true)
        } else if index_state == IndexState::ProcurementReady.as_str() {
            // 没有写入任何采购段，却也不是 unlocated（例如全部采购页 OCR 失败前未写回）：
            // 按“未定位/无采购段”渲染，避免前端误以为已定位。
            Some(false)
        } else {
            None
        }
    } else {
        None
    };
    let procurement_budget_limited = if is_procurement_mode {
        Some(procurement_budget_limited_raw)
    } else {
        None
    };
    let procurement_max_pages = if is_procurement_mode {
        Some(load_procurement_max_pages(conn))
    } else {
        None
    };

    let notice = if is_procurement_mode && index_state == IndexState::ProcurementUnlocated.as_str() {
        Some(format!(
            "未在文档中定位到采购内容段（报价/清单表或技术规范），{} 个扫描页尚未 OCR；可全量 OCR 或在关键页地图中手动选页补扫。",
            pending_scan_pages
        ))
    } else if is_procurement_mode && pending_scan_pages > 0 && procurement_budget_limited_raw {
        Some(format!(
            "已按采购模式识别采购段；受每份最多 {} 页预算限制，仍有 {} 个扫描页待补扫，可在关键页地图中一键继续。",
            load_procurement_max_pages(conn),
            pending_scan_pages
        ))
    } else if pending_scan_pages > 0 {
        if is_procurement_mode {
            Some(format!(
                "采购模式仍有 {} 个扫描页尚未 OCR（可一键继续补扫）。",
                pending_scan_pages
            ))
        } else {
            Some(format!(
                "{} 个高价值页面尚未 OCR 扫描，搜索可能漏检，可按需补扫。",
                pending_scan_pages
            ))
        }
    } else if index_state == IndexState::PartialError.as_str() {
        Some("部分页面处理失败，可在关键页地图中重试补扫。".to_string())
    } else if skipped_pages > 0 {
        if is_procurement_mode {
            Some(format!(
                "采购模式已跳过 {} 个非采购页（可随时手动补扫）。",
                skipped_pages
            ))
        } else {
            Some(format!(
                "按关键页策略跳过了 {} 个低价值页面（可随时手动补扫）。",
                skipped_pages
            ))
        }
    } else {
        None
    };

    Ok(IndexCoverage {
        pdf_id,
        filename,
        page_count,
        index_mode,
        index_state,
        analysis_version,
        total_pages: page_count,
        indexed_pages: searchable_pages,
        native_pages,
        ocr_pages,
        skipped_pages,
        pending_scan_pages,
        needs_review_pages,
        unindexed_pages,
        key_pages,
        searchable_percent,
        ocr_coverage_percent,
        notice,
        procurement_located,
        procurement_budget_limited,
        procurement_max_pages,
    })
}

fn procurement_kind_code(kind_label: &str) -> &'static str {
    match kind_label {
        "报价/清单表" => "quote_table",
        "技术规范" => "tech_spec",
        _ => "mixed",
    }
}

/// 从已落库的页元数据重建采购段摘要（按连续页 + 相同锚点合并）。
/// 返回 `(segments, budget_limited)`；非采购模式数据返回空 + false。
fn load_procurement_summary(
    conn: &Connection,
    pdf_id: i64,
) -> Result<(Vec<ProcurementSegmentInfo>, bool), String> {
    let mut stmt = conn
        .prepare(
            "SELECT page_number, COALESCE(coverage_state, 'unindexed'),
                    COALESCE(key_reasons, '[]')
             FROM pdf_pages WHERE pdf_id = ?1 ORDER BY page_number ASC",
        )
        .map_err(|e| format!("准备采购段查询失败: {}", e))?;
    let rows = stmt
        .query_map(params![pdf_id], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("执行采购段查询失败: {}", e))?;

    let mut segments: Vec<ProcurementSegmentInfo> = Vec::new();
    let mut budget_limited = false;
    for row in rows {
        let (pn, cov, reasons_raw) = row.map_err(|e| format!("解析采购段数据失败: {}", e))?;
        let reasons: Vec<String> = serde_json::from_str(&reasons_raw).unwrap_or_default();
        if reasons.iter().any(|r| r == crate::services::procurement_locator::REASON_BUDGET_CAP) {
            budget_limited = true;
        }
        let seg_label = reasons
            .iter()
            .find_map(|r| r.strip_prefix("采购段:"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(kind_label) = seg_label else {
            continue;
        };
        let anchor_title = reasons
            .iter()
            .find_map(|r| r.strip_prefix("锚点:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(kind_label)
            .to_string();
        let is_ocr = cov == CoverageState::Ocr.as_str();

        let merge_with_last = segments.last().map(|last| {
            last.end_page + 1 == pn
                && last.kind_label == kind_label
                && last.anchor_title == anchor_title
        });
        if merge_with_last == Some(true) {
            if let Some(last) = segments.last_mut() {
                last.end_page = pn;
                if is_ocr {
                    last.ocr_pages += 1;
                }
            }
        } else {
            segments.push(ProcurementSegmentInfo {
                start_page: pn,
                end_page: pn,
                kind: procurement_kind_code(kind_label).to_string(),
                kind_label: kind_label.to_string(),
                anchor_title,
                ocr_pages: if is_ocr { 1 } else { 0 },
            });
        }
    }
    Ok((segments, budget_limited))
}

fn load_procurement_map_fields(
    conn: &Connection,
    pdf_id: i64,
    coverage: &IndexCoverage,
) -> Result<
    (
        Option<bool>,
        Option<bool>,
        Option<u32>,
        Vec<ProcurementSegmentInfo>,
    ),
    String,
> {
    let is_procurement_mode = coverage.index_mode == IndexMode::Procurement.to_string()
        || coverage.index_state.starts_with("procurement_");
    if !is_procurement_mode {
        return Ok((None, None, None, Vec::new()));
    }
    let (segments, budget_limited) = load_procurement_summary(conn, pdf_id)?;
    let located = if coverage.index_state == IndexState::ProcurementUnlocated.as_str() {
        Some(false)
    } else if !segments.is_empty() {
        Some(true)
    } else if coverage.index_state == IndexState::ProcurementReady.as_str() {
        Some(false)
    } else {
        None
    };
    Ok((
        located,
        Some(budget_limited),
        Some(load_procurement_max_pages(conn)),
        segments,
    ))
}

// ============================================================================
// 查询时补扫候选
// ============================================================================

struct PendingCandidate {
    pdf_id: i64,
    page_number: i32,
    rank: f32,
}

fn collect_pending_candidates(
    conn: &Connection,
    folder_id: Option<i64>,
    pdf_id: Option<i64>,
    query: &str,
) -> Result<(i32, Vec<PendingCandidate>), String> {
    let total: i32 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM pdf_pages pp JOIN pdfs ON pdfs.id = pp.pdf_id
             WHERE pp.coverage_state = 'pending_scan'
               AND (?1 IS NULL OR pdfs.folder_id = ?1)
               AND (?2 IS NULL OR pp.pdf_id = ?2)",
            params![folder_id, pdf_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("统计待补扫页失败: {}", e))?;

    if total == 0 {
        return Ok((0, Vec::new()));
    }

    let mut stmt = conn
        .prepare(
            "SELECT pp.pdf_id, pp.page_number, COALESCE(pp.page_role, 'unknown'),
                    COALESCE(pp.key_score, 0), COALESCE(pp.key_reasons, '[]'),
                    COALESCE(pp.section_path, ''), pdfs.filename
             FROM pdf_pages pp JOIN pdfs ON pdfs.id = pp.pdf_id
             WHERE pp.coverage_state = 'pending_scan'
               AND (?1 IS NULL OR pdfs.folder_id = ?1)
               AND (?2 IS NULL OR pp.pdf_id = ?2)
             ORDER BY pp.key_score DESC, pp.pdf_id ASC, pp.page_number ASC
             LIMIT 200",
        )
        .map_err(|e| format!("准备待补扫查询失败: {}", e))?;

    let intents = detect_query_intents(query);
    let roles = suggested_page_roles(query);
    let terms = retrieval_terms(query);
    let q_lower = query.trim().to_lowercase();

    let rows = stmt
        .query_map(params![folder_id, pdf_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f32>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| format!("执行待补扫查询失败: {}", e))?;

    let mut candidates: Vec<PendingCandidate> = Vec::new();
    for row in rows {
        let (pid, page_number, role, key_score, reasons_raw, section_path, filename) =
            row.map_err(|e| format!("解析待补扫候选失败: {}", e))?;
        let reasons: Vec<String> = serde_json::from_str(&reasons_raw).unwrap_or_default();
        let mut rank = key_score;

        for intent in &intents {
            let needle = format!("clause:{}", intent);
            if reasons.iter().any(|r| r == &needle) {
                rank += 40.0;
                break;
            }
        }
        if roles.iter().any(|r| r == &role) {
            rank += 20.0;
        }
        let hay = format!("{} {} {}", filename, section_path, reasons.join(" ")).to_lowercase();
        if !q_lower.is_empty() && hay.contains(&q_lower) {
            rank += 15.0;
        } else if terms
            .iter()
            .skip(1)
            .any(|t| !t.is_empty() && hay.contains(&t.to_lowercase()))
        {
            rank += 5.0;
        }

        candidates.push(PendingCandidate {
            pdf_id: pid,
            page_number,
            rank,
        });
    }

    candidates.sort_by(|a, b| {
        b.rank
            .partial_cmp(&a.rank)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pdf_id.cmp(&b.pdf_id))
            .then_with(|| a.page_number.cmp(&b.page_number))
    });

    Ok((total, candidates))
}

// ============================================================================
// 索引工作线程
// ============================================================================

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn emit_index_progress(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
    phase: &str,
    current: u32,
    total: u32,
    processed_pages: u32,
    total_pages: u32,
    status: &str,
    message: Option<String>,
) {
    let _ = app_handle.emit(
        "index-progress",
        IndexProgress {
            pdf_id,
            phase: phase.to_string(),
            current,
            total,
            processed_pages,
            total_pages,
            status: status.to_string(),
            message,
        },
    );
}

// ============================================================================
// 全局索引调度器（P1-1：有界并发，默认 1，可用 PDFM_INDEX_CONCURRENCY=2 调优）
// ============================================================================

#[derive(Debug, Clone)]
struct IndexTask {
    pdf_id: i64,
    requested_mode: Option<IndexMode>,
}

/// 纯队列状态，便于单元测试入队去重 / 取消 / 运行计数。
#[derive(Debug, Default)]
struct SchedulerQueue {
    queue: VecDeque<IndexTask>,
    running: usize,
    workers_started: usize,
}

impl SchedulerQueue {
    fn enqueue(&mut self, task: IndexTask) -> bool {
        if self.queue.iter().any(|t| t.pdf_id == task.pdf_id) {
            return false;
        }
        self.queue.push_back(task);
        true
    }

    fn pop(&mut self) -> Option<IndexTask> {
        let task = self.queue.pop_front()?;
        self.running += 1;
        Some(task)
    }

    fn finish_task(&mut self) {
        self.running = self.running.saturating_sub(1);
    }

    fn cancel_queued(&mut self, pdf_id: i64) -> bool {
        if let Some(pos) = self.queue.iter().position(|t| t.pdf_id == pdf_id) {
            self.queue.remove(pos);
            true
        } else {
            false
        }
    }
}

/// 进程级索引调度器（Tauri managed state）。
///
/// OCR 服务与 pdfium worker 都是单实例，批量索引同时起 N 个线程只会互相争锁并推高内存峰值；
/// 这里用固定数量 worker 线程按 FIFO 消费任务，默认并发 1，可通过环境变量
/// `PDFM_INDEX_CONCURRENCY` 配置为 2 做基准对比。
pub struct IndexScheduler {
    inner: Mutex<SchedulerQueue>,
    cv: Condvar,
    concurrency: usize,
}

impl IndexScheduler {
    pub fn new() -> Self {
        let concurrency = std::env::var("PDFM_INDEX_CONCURRENCY")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 2);
        Self {
            inner: Mutex::new(SchedulerQueue::default()),
            cv: Condvar::new(),
            concurrency,
        }
    }

    /// 入队一个索引任务。返回 false 表示同一 PDF 已在队列中或调度线程启动失败。
    pub fn enqueue(
        &self,
        app_handle: tauri::AppHandle,
        pdf_id: i64,
        requested_mode: Option<IndexMode>,
    ) -> bool {
        let task = IndexTask {
            pdf_id,
            requested_mode,
        };
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !q.enqueue(task) {
            return false;
        }

        while q.workers_started < self.concurrency {
            let worker_handle = app_handle.clone();
            let worker_index = q.workers_started;
            match std::thread::Builder::new()
                .name(format!("index-scheduler-{}", worker_index))
                .spawn(move || index_scheduler_worker_loop(worker_handle))
            {
                Ok(_) => {
                    q.workers_started += 1;
                    info!("索引调度线程已启动: worker={}", worker_index);
                }
                Err(e) => {
                    error!("启动索引调度线程失败: {}", e);
                    if q.workers_started == 0 {
                        // 没有任何消费者：回滚刚入队的任务，调用方会结算为失败
                        if let Some(pos) = q.queue.iter().position(|t| t.pdf_id == pdf_id) {
                            q.queue.remove(pos);
                        }
                        return false;
                    }
                    break;
                }
            }
        }
        drop(q);
        self.cv.notify_one();
        true
    }

    /// 尝试取消仍在队列中（尚未开始）的任务；成功时已从队列移除。
    pub fn cancel_queued(&self, pdf_id: i64) -> bool {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        q.cancel_queued(pdf_id)
    }
}

fn index_scheduler_worker_loop(app_handle: tauri::AppHandle) {
    loop {
        let task = {
            let scheduler = app_handle.state::<IndexScheduler>();
            let mut q = scheduler.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(task) = q.pop() {
                    break task;
                }
                q = scheduler.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        execute_index_task(app_handle.clone(), task);
        // 无论成功、失败还是 panic（已被 execute 捕获），都归还运行计数并继续消费下一个任务
        let scheduler = app_handle.state::<IndexScheduler>();
        {
            let mut q = scheduler.inner.lock().unwrap_or_else(|e| e.into_inner());
            q.finish_task();
        }
    }
}

fn execute_index_task(app_handle: tauri::AppHandle, task: IndexTask) {
    let IndexTask {
        pdf_id,
        requested_mode,
    } = task;
    let runtime = app_handle.state::<IndexRuntime>();
    runtime.mark_running(pdf_id);

    // 排队期间被取消：不启动任务，直接结算为 cancelled
    if runtime.is_cancelled(pdf_id) {
        mark_queued_task_cancelled(&app_handle, pdf_id);
        runtime.finish(pdf_id);
        return;
    }

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_index_job_inner(&app_handle, pdf_id, requested_mode)
    }));
    match outcome {
        Ok(Ok(())) => debug!("索引工作线程正常结束: pdf_id={}", pdf_id),
        Ok(Err(e)) => {
            error!("索引工作线程失败: pdf_id={}, {}", pdf_id, e);
            mark_index_failed(&app_handle, pdf_id, &e);
        }
        Err(payload) => {
            let msg = panic_message(payload.as_ref());
            error!("索引工作线程 PANIC（已捕获）: pdf_id={}, {}", pdf_id, msg);
            mark_index_failed(&app_handle, pdf_id, &format!("内部异常: {}", msg));
        }
    }
    runtime.finish(pdf_id);
}

/// 队列中任务被取消后的统一结算：写 cancelled 状态并发终态事件。
fn mark_queued_task_cancelled(app_handle: &tauri::AppHandle, pdf_id: i64) {
    let db = app_handle.state::<Db>();
    if let Ok(conn) = db.lock() {
        let _ = conn.execute(
            "UPDATE pdfs
             SET status = CASE WHEN status = 'processing' THEN 'pending' ELSE status END,
                 index_state = 'cancelled', error_message = '索引任务已取消',
                 updated_at = datetime('now')
             WHERE id = ?1",
            params![pdf_id],
        );
    }
    emit_index_progress(
        app_handle,
        pdf_id,
        "cancelled",
        0,
        0,
        0,
        0,
        "cancelled",
        Some("索引任务已取消".to_string()),
    );
}

fn spawn_index_worker(
    app_handle: tauri::AppHandle,
    pdf_id: i64,
    requested_mode: Option<IndexMode>,
) {
    let runtime = app_handle.state::<IndexRuntime>();
    runtime.mark_queued(pdf_id);
    // 先发 queued 事件再入队，保证事件顺序一定是 queued → analyzing/processing → 终态
    emit_index_progress(
        &app_handle,
        pdf_id,
        "queued",
        0,
        0,
        0,
        0,
        "queued",
        Some("已进入索引队列".to_string()),
    );

    let scheduler = app_handle.state::<IndexScheduler>();
    if !scheduler.enqueue(app_handle.clone(), pdf_id, requested_mode) {
        runtime.finish(pdf_id);
        error!("索引任务入队失败（调度线程不可用或重复入队）: pdf_id={}", pdf_id);
        emit_index_progress(
            &app_handle,
            pdf_id,
            "error",
            0,
            0,
            0,
            0,
            "error",
            Some("启动索引调度线程失败".to_string()),
        );
        return;
    }
    info!("索引任务已入队: pdf_id={}, mode={:?}", pdf_id, requested_mode);
}

/// 启动时收集上次进程异常退出时仍处于 running 的索引任务。
///
/// 返回 `(pdf_id, mode)` 列表，并把旧任务标记为 cancelled；随后由
/// `resume_interrupted_index_jobs` 在后台重新启动（已落库的页会被复用，
/// 未完成的页面继续处理，实现页级断点续跑）。
pub fn collect_interrupted_index_jobs(conn: &Connection) -> Vec<(i64, Option<String>)> {
    let mut out: Vec<(i64, Option<String>)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT pdf_id, mode FROM analysis_jobs
         WHERE status = 'running' ORDER BY id ASC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for row in rows.flatten() {
                out.push(row);
            }
        }
    }
    let _ = conn.execute(
        "UPDATE analysis_jobs SET status = 'cancelled',
             error_message = '应用重启，任务将自动续跑', updated_at = datetime('now')
         WHERE status = 'running'",
        [],
    );
    out.sort_by_key(|(id, _)| *id);
    out.dedup_by_key(|(id, _)| *id);
    out
}

/// 在独立线程/工作线程中续跑中断的索引任务（由应用启动流程调用）。
pub fn resume_interrupted_index_jobs(
    app_handle: tauri::AppHandle,
    jobs: Vec<(i64, Option<String>)>,
) {
    let runtime = app_handle.state::<IndexRuntime>();
    for (pdf_id, mode) in jobs {
        let requested_mode = parse_requested_mode(mode.as_deref()).unwrap_or(None);
        if !runtime.try_begin(pdf_id) {
            continue;
        }
        info!(
            "恢复中断的关键页索引任务: pdf_id={}, mode={:?}",
            pdf_id, requested_mode
        );
        spawn_index_worker(app_handle.clone(), pdf_id, requested_mode);
    }
}

fn mark_index_failed(app_handle: &tauri::AppHandle, pdf_id: i64, err: &str) {
    let db = app_handle.state::<Db>();
    if let Ok(conn) = db.lock() {
        let _ = conn.execute(
            "UPDATE pdfs SET status = 'error', index_state = 'partial_error',
                 error_message = ?1, updated_at = datetime('now')
             WHERE id = ?2",
            params![err, pdf_id],
        );
        let _ = conn.execute(
            "UPDATE analysis_jobs SET status = 'error', error_message = ?1,
                 updated_at = datetime('now')
             WHERE pdf_id = ?2 AND status = 'running'",
            params![err, pdf_id],
        );
    }
    emit_index_progress(
        app_handle,
        pdf_id,
        "error",
        0,
        0,
        0,
        0,
        "error",
        Some(err.to_string()),
    );
}

fn load_procurement_max_pages(conn: &Connection) -> u32 {
    get_setting(conn, SETTING_PROCUREMENT_MAX_PAGES)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_PROCUREMENT_MAX_PAGES)
}

fn load_max_image_dimension(conn: &Connection) -> u32 {
    get_setting(conn, SETTING_OCR_MAX_IMAGE_DIMENSION)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_OCR_MAX_IMAGE_DIMENSION)
}

/// 读取预处理设置（纯 DB 操作，不持锁去拿 OCR 锁，避免 ABBA 死锁）。
fn load_preprocess_mode(conn: &Connection) -> PreprocessMode {
    get_setting(conn, SETTING_OCR_PREPROCESS_MODE)
        .and_then(|v| PreprocessMode::parse(&v))
        .unwrap_or_default()
}

fn apply_preprocess_mode(ocr_service: &State<'_, Mutex<OcrService>>, mode: PreprocessMode) {
    if let Ok(mut svc) = ocr_service.lock() {
        svc.set_preprocess_mode(mode);
    }
}

fn current_render_dimension(base: u32) -> u32 {
    if crate::services::memory_monitor::is_low_memory() {
        500
    } else {
        base
    }
}

fn ensure_ocr_ready(ocr_service: &State<'_, Mutex<OcrService>>) -> Result<(), String> {
    let mut svc = ocr_service
        .lock()
        .map_err(|e| format!("OCR服务锁定失败: {}", e))?;
    if !svc.is_available() {
        svc.init_ocr()
            .map_err(|e| format!("OCR服务不可用: {}", e))?;
    }
    if !svc.is_available() {
        return Err("OCR服务不可用，请先下载并启用模型文件".to_string());
    }
    Ok(())
}

#[derive(Clone)]
struct ExistingPage {
    text: String,
    text_source: TextSource,
    indexed: bool,
    manual_key: bool,
    coverage_state: CoverageState,
    reasons: Vec<String>,
    coverage_note: Option<String>,
    printed_page: Option<u32>,
}

fn load_existing_pages(conn: &Connection, pdf_id: i64) -> Result<HashMap<i32, ExistingPage>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT page_number, COALESCE(ocr_text, ''), COALESCE(ocr_status, 'pending'),
                    COALESCE(text_source, 'none'), COALESCE(coverage_state, 'unindexed'),
                    COALESCE(is_key, 0), COALESCE(key_reasons, '[]'), printed_page,
                    coverage_note
             FROM pdf_pages WHERE pdf_id = ?1",
        )
        .map_err(|e| format!("准备已有页查询失败: {}", e))?;

    let rows = stmt
        .query_map(params![pdf_id], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i32>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<i32>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })
        .map_err(|e| format!("执行已有页查询失败: {}", e))?;

    let mut out: HashMap<i32, ExistingPage> = HashMap::new();
    for row in rows {
        let (
            pn,
            text,
            ocr_status,
            text_source,
            coverage_state,
            is_key,
            reasons_raw,
            printed,
            coverage_note,
        ) = row.map_err(|e| format!("解析已有页失败: {}", e))?;
        let usable_text = !text.trim().is_empty();
        let src = TextSource::parse(&text_source);
        let cov = CoverageState::parse(&coverage_state);
        let indexed = usable_text
            && (ocr_status == "done" || matches!(cov, CoverageState::Native | CoverageState::Ocr));
        let effective_source = if indexed {
            if matches!(cov, CoverageState::Native) || src == TextSource::Native {
                TextSource::Native
            } else {
                TextSource::Ocr
            }
        } else {
            TextSource::None
        };
        let reasons: Vec<String> = serde_json::from_str(&reasons_raw).unwrap_or_default();
        let manual_key = is_key != 0 && reasons.iter().any(|r| r == "manual");
        out.insert(
            pn,
            ExistingPage {
                text,
                text_source: effective_source,
                indexed,
                manual_key,
                coverage_state: cov,
                reasons,
                coverage_note,
                printed_page: printed.map(|p| p.max(0) as u32),
            },
        );
    }
    Ok(out)
}

/// 单页 OCR：渲染 → 识别 → 写库（保留已有角色/关键页字段）→ 返回索引条目。
fn ocr_page_core(
    pdf_id: i64,
    page_number: i32,
    storage_path: &str,
    filename: &str,
    folder_id: Option<i64>,
    db: &State<'_, Db>,
    ocr_service: &State<'_, Mutex<OcrService>>,
    pdf_service: &State<'_, Mutex<PdfService>>,
    max_dimension: u32,
    // 采购模式探针已判定的页面旋转角（0/90/270）；None/0 时走原有方向探测。
    rotation_hint: Option<u32>,
) -> Result<PageIndexEntry, String> {
    let dim = current_render_dimension(max_dimension);

    let image = {
        let svc = pdf_service
            .lock()
            .map_err(|e| format!("PDF服务锁定失败: {}", e))?;
        svc.render_page_with_limit(Path::new(storage_path), page_number as u32, dim)
            .map_err(|e| format!("渲染页面 {} 失败: {}", page_number, e))?
    };

    // 可疑页兜底：0° 识别；若「文本产量接近 0 且页面有墨迹」，再试 90°/180°/270°，
    // 并在内存允许时以高分辨率（2400~3000px）重识别；任何兜底失败都保留已有最佳结果。
    let (mut outcome, rotation, needs_high_res) = {
        let mut svc = ocr_service
            .lock()
            .map_err(|e| format!("OCR服务锁定失败: {}", e))?;
        match rotation_hint.filter(|d| *d % 360 != 0) {
            Some(deg) => {
                // 探针已经确认该页侧转（如横向报价表），直接按该角度识别，避免方向探测再跑 4 遍。
                let first = svc
                    .recognize_at_rotation(&image, dim, deg)
                    .map_err(|e| format!("OCR识别失败: page={}, {}", page_number, e))?;
                let visual = measure_page_visual(&image);
                let suspect = is_suspect_page(&first.text, visual);
                (first, deg, suspect)
            }
            None => svc
                .recognize_with_orientation_probe(&image, dim)
                .map_err(|e| format!("OCR识别失败: page={}, {}", page_number, e))?,
        }
    };

    if needs_high_res && !is_low_memory() {
        let high_dim = high_res_retry_dimension(dim);
        if high_dim > dim {
            // 先释放 OCR 锁再渲染高分辨率图，保持与其它路径一致的「先 pdf 后 ocr」锁顺序。
            let high_render = {
                let svc = pdf_service
                    .lock()
                    .map_err(|e| format!("PDF服务锁定失败: {}", e))?;
                svc.render_page_with_limit(
                    Path::new(storage_path),
                    page_number as u32,
                    high_dim,
                )
            };
            match high_render {
                Ok(high_image) => {
                    let retry = {
                        let mut svc = ocr_service
                            .lock()
                            .map_err(|e| format!("OCR服务锁定失败: {}", e))?;
                        svc.recognize_at_rotation(&high_image, high_dim, rotation)
                    };
                    match retry {
                        Ok(high_outcome) => {
                            let before = ocr_text_score(&outcome.text);
                            let after = ocr_text_score(&high_outcome.text);
                            if after > before {
                                info!(
                                    "可疑页高分辨率重识别生效: pdf_id={}, page={}, {} -> {}px, rotation={}°, 有效字符 {} -> {}",
                                    pdf_id, page_number, dim, high_dim, rotation, before, after
                                );
                                outcome = high_outcome;
                            } else {
                                debug!(
                                    "可疑页高分辨率重识别未提升: pdf_id={}, page={}, 有效字符 {} -> {}",
                                    pdf_id, page_number, before, after
                                );
                            }
                        }
                        Err(e) => warn!(
                            "可疑页高分辨率重识别失败，保留原结果: pdf_id={}, page={}, {}",
                            pdf_id, page_number, e
                        ),
                    }
                }
                Err(e) => warn!(
                    "可疑页高分辨率渲染失败，保留原结果: pdf_id={}, page={}, {}",
                    pdf_id, page_number, e
                ),
            }
        }
    }
    let (text, regions, low_conf_dropped) = (outcome.text, outcome.regions, outcome.low_conf_dropped);

    if text.trim().is_empty() {
        warn!(
            "OCR 结果为空白文本: pdf_id={}, page={}, dim={}（若非空白页请检查渲染尺寸与预处理）",
            pdf_id, page_number, dim
        );
    }

    let regions_json = serde_json::to_string(&regions).unwrap_or_else(|e| {
        warn!(
            "区域坐标序列化失败，本页仅存文本: page={}, {}",
            page_number, e
        );
        "[]".to_string()
    });
    let hash = content_hash(&text);

    let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;

    let affected = conn
        .execute(
            "UPDATE pdf_pages
             SET ocr_text = ?1,
                 ocr_status = 'done',
                 ocr_regions = ?2,
                 ocr_low_conf = ?3,
                 text_source = 'ocr',
                 coverage_state = 'ocr',
                 coverage_note = NULL,
                 content_hash = ?4,
                 pipeline_version = ?5
             WHERE pdf_id = ?6 AND page_number = ?7",
            params![
                text.as_str(),
                regions_json.as_str(),
                low_conf_dropped as i64,
                hash.as_str(),
                PIPELINE_VERSION,
                pdf_id,
                page_number
            ],
        )
        .map_err(|e| format!("保存OCR结果失败: page={}, {}", page_number, e))?;

    if affected == 0 {
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, ocr_regions, ocr_low_conf,
                  text_source, coverage_state, content_hash, pipeline_version)
             VALUES (?1, ?2, ?3, 'done', ?4, ?5, 'ocr', 'ocr', ?6, ?7)",
            params![
                pdf_id,
                page_number,
                text.as_str(),
                regions_json.as_str(),
                low_conf_dropped as i64,
                hash.as_str(),
                PIPELINE_VERSION
            ],
        )
        .map_err(|e| format!("写入OCR结果失败: page={}, {}", page_number, e))?;
    }

    let page_id: i64 = conn
        .query_row(
            "SELECT id FROM pdf_pages WHERE pdf_id = ?1 AND page_number = ?2",
            params![pdf_id, page_number],
            |r| r.get(0),
        )
        .map_err(|e| format!("读取页面ID失败: page={}, {}", page_number, e))?;

    Ok(PageIndexEntry {
        page_id: page_id as u64,
        pdf_id: pdf_id as u64,
        folder_id,
        page_number: page_number as u32,
        filename: filename.to_string(),
        content: text,
    })
}

/// P2-2：PDF 文件指纹（mtime 纳秒 + 字节数）；读取失败返回 None，缓存自动失效。
fn pdf_visual_fingerprint(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Some((mtime_ns, meta.len() as i64))
}

/// P2-2：仅当 pdfs 中记录的指纹与当前文件一致时，返回缓存的视觉信号。
/// 未命中/部分命中时调用方自动回退到逐页视觉体检，不改变结果正确性。
fn load_visual_cache_if_valid(
    conn: &Connection,
    pdf_id: i64,
    fingerprint: Option<(i64, i64)>,
) -> Option<HashMap<u32, VisualSignal>> {
    let (mtime_ns, size) = fingerprint?;
    let cached_fp: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT visual_cache_mtime_ns, visual_cache_size FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let (cached_mtime, cached_size) = cached_fp?;
    if cached_mtime != Some(mtime_ns) || cached_size != Some(size) {
        return None;
    }

    let mut stmt = conn
        .prepare(
            "SELECT page_number, ink_ratio, red_ratio
             FROM pdf_visual_cache WHERE pdf_id = ?1",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![pdf_id], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, f32>(1)?,
                row.get::<_, f32>(2)?,
            ))
        })
        .ok()?;
    let mut map: HashMap<u32, VisualSignal> = HashMap::new();
    for row in rows.flatten() {
        let (page, ink_ratio, red_ratio) = row;
        if page > 0 {
            map.insert(page as u32, VisualSignal { ink_ratio, red_ratio });
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(map)
    }
}

/// P2-2：将本次分析的视觉信号与文件指纹落库（单事务原子替换）。
fn persist_visual_cache(
    conn: &Connection,
    pdf_id: i64,
    fingerprint: (i64, i64),
    analysis: &DocumentAnalysis,
) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启视觉缓存事务失败: {}", e))?;
    tx.execute(
        "DELETE FROM pdf_visual_cache WHERE pdf_id = ?1",
        params![pdf_id],
    )
    .map_err(|e| format!("清理旧视觉缓存失败: {}", e))?;
    {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO pdf_visual_cache (pdf_id, page_number, ink_ratio, red_ratio)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| format!("准备视觉缓存写入失败: {}", e))?;
        for page in &analysis.pages {
            if page.metrics.usable {
                continue;
            }
            stmt.execute(params![
                pdf_id,
                page.page_number as i32,
                page.visual.ink_ratio,
                page.visual.red_ratio
            ])
            .map_err(|e| format!("写入视觉缓存失败: page={}, {}", page.page_number, e))?;
        }
    }
    tx.execute(
        "UPDATE pdfs SET visual_cache_mtime_ns = ?1, visual_cache_size = ?2 WHERE id = ?3",
        params![fingerprint.0, fingerprint.1, pdf_id],
    )
    .map_err(|e| format!("更新视觉缓存指纹失败: {}", e))?;
    tx.commit()
        .map_err(|e| format!("提交视觉缓存事务失败: {}", e))?;
    Ok(())
}

fn upsert_native_page(
    conn: &Connection,
    pdf_id: i64,
    page_number: i32,
    text: &str,
) -> Result<(), String> {
    let hash = content_hash(text);
    let affected = conn
        .execute(
            "UPDATE pdf_pages
             SET ocr_text = ?1, ocr_status = 'done', text_source = 'native',
                 coverage_state = 'native', coverage_note = NULL,
                 ocr_regions = NULL, ocr_low_conf = 0,
                 content_hash = ?2, pipeline_version = ?3
             WHERE pdf_id = ?4 AND page_number = ?5",
            params![
                text,
                hash.as_str(),
                PIPELINE_VERSION,
                pdf_id,
                page_number
            ],
        )
        .map_err(|e| format!("写入原生文本失败: page={}, {}", page_number, e))?;
    if affected == 0 {
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state,
                  content_hash, pipeline_version)
             VALUES (?1, ?2, ?3, 'done', 'native', 'native', ?4, ?5)",
            params![
                pdf_id,
                page_number,
                text,
                hash.as_str(),
                PIPELINE_VERSION
            ],
        )
        .map_err(|e| format!("插入原生文本失败: page={}, {}", page_number, e))?;
    }
    Ok(())
}

fn update_job_page(
    conn: &Connection,
    job_id: i64,
    page_number: i32,
    status: &str,
    error_message: Option<&str>,
) {
    let _ = conn.execute(
        "INSERT INTO analysis_job_pages (job_id, page_number, status, error_message)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(job_id, page_number) DO UPDATE SET
             status = excluded.status, error_message = excluded.error_message",
        params![job_id, page_number, status, error_message],
    );
}

fn load_search_entries(conn: &Connection, pdf_id: i64) -> Result<Vec<PageIndexEntry>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT pp.id, pp.pdf_id, pdfs.folder_id, pp.page_number, pdfs.filename, pp.ocr_text
             FROM pdf_pages pp
             JOIN pdfs ON pdfs.id = pp.pdf_id
             WHERE pp.pdf_id = ?1
               AND pp.ocr_text IS NOT NULL AND TRIM(pp.ocr_text) <> ''
               AND COALESCE(pp.coverage_state, 'unindexed') IN ('native', 'ocr')
             ORDER BY pp.page_number ASC",
        )
        .map_err(|e| format!("准备索引回写查询失败: {}", e))?;
    let rows = stmt
        .query_map(params![pdf_id], |row| {
            Ok(PageIndexEntry {
                page_id: row.get::<_, i64>(0)? as u64,
                pdf_id: row.get::<_, i64>(1)? as u64,
                folder_id: row.get::<_, Option<i64>>(2)?,
                page_number: row.get::<_, i64>(3)? as u32,
                filename: row.get::<_, String>(4)?,
                content: row.get::<_, String>(5)?,
            })
        })
        .map_err(|e| format!("执行索引回写查询失败: {}", e))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 把采购定位结果叠加到基础 SelectionPlan：
/// - OCR 页 → pending_scan（OCR 成功后由步骤 10 改为 ocr）；
/// - 非采购页 → skipped；
/// - 受预算限制/未定位的扫描页 → pending_scan；
/// - 原生/已有 OCR 页不动（保持可搜索）。
fn apply_procurement_to_plan(
    plan: &mut SelectionPlan,
    pp: &ProcurementPlan,
    inputs: &[ProcurementPageInput],
) {
    plan.mode = IndexMode::Procurement;
    plan.budget = pp.max_pages;
    plan.budget_used = pp.ocr_pages.len() as u32;
    plan.ocr_pages = pp.ocr_pages.clone();
    plan.skipped_pages = pp.skipped_pages.clone();

    let ocr_set: HashSet<i32> = pp.ocr_pages.iter().copied().collect();
    plan.mandatory_pages.retain(|p| ocr_set.contains(p));
    let skipped_set: HashSet<i32> = pp.skipped_pages.iter().copied().collect();
    let pending_set: HashSet<i32> = pp.pending_pages.iter().copied().collect();
    let manual_set: HashSet<i32> = inputs
        .iter()
        .filter(|i| i.manual_key)
        .map(|i| i.page_number)
        .collect();
    let prev_skipped_set: HashSet<i32> = inputs
        .iter()
        .filter(|i| i.previously_skipped && !i.manual_key)
        .map(|i| i.page_number)
        .collect();

    for d in plan.decisions.iter_mut() {
        let pn = d.page_number;
        if ocr_set.contains(&pn) {
            d.ocr_needed = true;
            d.coverage_state = CoverageState::PendingScan;
            d.text_source = TextSource::None;
            let is_manual = manual_set.contains(&pn);
            d.is_key = is_manual;
            d.mandatory = is_manual;
            d.key_score = if is_manual { 80.0 } else { 60.0 };
            d.key_reasons = pp
                .page_reasons
                .get(&pn)
                .cloned()
                .unwrap_or_else(|| vec!["采购内容".to_string()]);
        } else if skipped_set.contains(&pn) || prev_skipped_set.contains(&pn) {
            d.ocr_needed = false;
            d.coverage_state = CoverageState::Skipped;
            d.text_source = TextSource::None;
            d.is_key = false;
            d.mandatory = false;
            d.key_score = 0.0;
            d.key_reasons = pp
                .page_reasons
                .get(&pn)
                .cloned()
                .unwrap_or_else(|| vec![REASON_SKIPPED.to_string()]);
        } else if pending_set.contains(&pn) {
            d.ocr_needed = false;
            d.coverage_state = CoverageState::PendingScan;
            d.text_source = TextSource::None;
            d.is_key = false;
            d.mandatory = false;
            d.key_score = 20.0;
            d.key_reasons = pp
                .page_reasons
                .get(&pn)
                .cloned()
                .unwrap_or_else(|| vec![REASON_PENDING.to_string()]);
        } else if let Some(inp) = inputs.iter().find(|i| i.page_number == pn) {
            // 已有文本页（原生/历史 OCR）：保留既有采购段/锚点/备注原因，
            // 仅清除上一轮的限额续跑标记（新限额页会在上面的 ocr 分支重新写入）。
            if !inp.existing_reasons.is_empty() {
                let mut preserved: Vec<String> = inp
                    .existing_reasons
                    .iter()
                    .filter(|r| pp.budget_limited || r.as_str() != REASON_BUDGET_CAP)
                    .cloned()
                    .collect();
                if preserved.is_empty() {
                    preserved = inp.existing_reasons.clone();
                }
                d.key_reasons = preserved;
                d.is_key = inp.existing_reasons.iter().any(|r| r == "manual");
                d.mandatory = false;
            }
        }
    }
}

fn run_index_job_inner(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
    requested_mode: Option<IndexMode>,
) -> Result<(), String> {
    let db = app_handle.state::<Db>();
    let ocr_service = app_handle.state::<Mutex<OcrService>>();
    let pdf_service = app_handle.state::<Mutex<PdfService>>();
    let search_service = app_handle.state::<Mutex<SearchService>>();
    let index_runtime = app_handle.state::<IndexRuntime>();

    // 1) 读取 PDF 信息，进入 analyzing。
    let (storage_path, filename, folder_id, page_count_db) = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        conn.query_row(
            "SELECT storage_path, filename, folder_id, COALESCE(page_count, 0)
             FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i32>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("查询 PDF 失败: {}", e))?
        .ok_or_else(|| format!("PDF 不存在: {}", pdf_id))?
    };

    let mut max_image_dimension: u32 = DEFAULT_OCR_MAX_IMAGE_DIMENSION;
    let mut preprocess_mode: PreprocessMode = PreprocessMode::default();
    let mut job_id: i64 = 0;
    {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        max_image_dimension = load_max_image_dimension(&conn);
        preprocess_mode = load_preprocess_mode(&conn);
        conn.execute(
            "UPDATE pdfs SET status = 'processing', index_state = 'analyzing',
                 error_message = NULL, updated_at = datetime('now')
             WHERE id = ?1",
            params![pdf_id],
        )
        .map_err(|e| format!("更新分析状态失败: {}", e))?;
        let mode_label = requested_mode
            .map(|m| m.to_string())
            .unwrap_or_else(|| "auto".to_string());
        conn.execute(
            "INSERT INTO analysis_jobs (pdf_id, job_type, status, mode, total_pages)
             VALUES (?1, 'index', 'running', ?2, ?3)",
            params![pdf_id, mode_label, page_count_db],
        )
        .map_err(|e| format!("创建分析任务失败: {}", e))?;
        job_id = conn.last_insert_rowid();
    }
    apply_preprocess_mode(&ocr_service, preprocess_mode);

    emit_index_progress(
        app_handle,
        pdf_id,
        "analyzing",
        0,
        page_count_db.max(0) as u32,
        0,
        page_count_db.max(0) as u32,
        "analyzing",
        None,
    );

    let mut cancelled = index_runtime.is_cancelled(pdf_id);

    // 2) 读取已有页状态（用于增量复用 / 手动关键页）。
    let existing = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        load_existing_pages(&conn, pdf_id)?
    };

    // 2.5) P2-2：文件指纹一致时加载持久化视觉信号缓存，避免扫描件重复 320px 渲染。
    let visual_fingerprint = pdf_visual_fingerprint(Path::new(&storage_path));
    let cached_visuals = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        load_visual_cache_if_valid(&conn, pdf_id, visual_fingerprint)
    };

    // 3) 文档级分析（唯一 pdfium 线程）：原生文本体检 + 书签 + 低分辨率视觉信号。
    let analysis = {
        let svc = pdf_service
            .lock()
            .map_err(|e| format!("PDF服务锁定失败: {}", e))?;
        let path = Path::new(&storage_path);
        match &cached_visuals {
            Some(cache) => svc
                .analyze_document_with_visual_cache(path, cache)
                .map_err(|e| format!("文档分析失败: {}", e))?,
            None => svc
                .analyze_document(path, true)
                .map_err(|e| format!("文档分析失败: {}", e))?,
        }
    };

    let page_count = if analysis.page_count > 0 {
        analysis.page_count as i32
    } else {
        page_count_db
    };
    if page_count <= 0 {
        return Err("PDF 无页面或无法读取页数".to_string());
    }

    // P2-2：分析成功后回填持久化视觉缓存（失败仅告警，不影响索引继续）。
    if let Some(fp) = visual_fingerprint {
        match db.lock() {
            Ok(conn) => {
                if let Err(e) = persist_visual_cache(&conn, pdf_id, fp, &analysis) {
                    warn!(
                        "写入视觉信号缓存失败（不影响索引继续）: pdf_id={}, {}",
                        pdf_id, e
                    );
                }
            }
            Err(e) => warn!(
                "写入视觉信号缓存跳过（数据库锁定失败）: pdf_id={}, {}",
                pdf_id, e
            ),
        }
    }

    let bookmarks: Vec<BookmarkEntry> = analysis
        .bookmarks
        .iter()
        .map(|b| BookmarkEntry {
            title: b.title.clone(),
            page_number: b.page_number as i32,
            level: b.level,
        })
        .collect();

    // 4) 构建页级信号：原生可用文本优先，历史索引文本保留。
    let mut signals: Vec<PageSignal> = Vec::with_capacity(page_count as usize);
    let mut native_usable_count = 0usize;
    for analysis_page in &analysis.pages {
        let pn = analysis_page.page_number as i32;
        if pn < 1 || pn > page_count {
            continue;
        }
        let existed = existing.get(&pn);
        let mut already_indexed = existed.map(|e| e.indexed).unwrap_or(false);

        let mut text: Option<String> = None;
        let mut text_source = TextSource::None;
        let mut native_usable_page = false;

        // 原生文本优先（2026-12-30）：只要本页原生文字层通过体检，就覆盖旧 OCR 文本，
        // 并标记为待写入 native。否则文字型 PDF 会继续复用旧 OCR 结果，
        // 既得不到更好的原生文本，也无法把覆盖度/搜索索引切换为 native。
        if analysis_page.metrics.usable {
            let cleaned = clean_native_text(&analysis_page.text);
            if !cleaned.trim().is_empty() {
                text = Some(cleaned);
                text_source = TextSource::Native;
                native_usable_page = true;
                native_usable_count += 1;
                // 步骤 8 只写 !already_indexed 的原生页；旧 OCR 页也必须重写
                already_indexed = false;
            }
        }
        // 原生不可用才复用历史 OCR 文本（扫描件可跳过重复 OCR）
        if text.is_none() && already_indexed {
            if let Some(e) = existed {
                if !e.text.trim().is_empty() {
                    text = Some(e.text.clone());
                    text_source = e.text_source;
                }
            }
        }

        let label_printed = analysis_page
            .label
            .as_deref()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let printed_page = existed
            .and_then(|e| e.printed_page)
            .filter(|p| *p > 0)
            .or(label_printed)
            .or_else(|| text.as_deref().and_then(extract_printed_page_number));

        let mut sig = PageSignal::new(pn);
        sig.text = text;
        sig.text_source = text_source;
        sig.already_indexed = already_indexed;
        sig.native_usable = native_usable_page;
        sig.visual = analysis_page.visual;
        sig.printed_page = printed_page;
        sig.manual_key = existed.map(|e| e.manual_key).unwrap_or(false);
        signals.push(sig);
    }
    // 以分析结果页数为准补齐（理论上不会发生）。
    for pn in 1..=page_count {
        if !signals.iter().any(|s| s.page_number == pn) {
            signals.push(PageSignal::new(pn));
        }
    }
    signals.sort_by_key(|s| s.page_number);

    // 4.5) 实际索引模式（auto 路由）：
    // - ≤12 页：全量；
    // - >12 页且扫描型（原生可用文本不足一半）：采购内容模式（只识别采购段 + 首页窗口）；
    // - >12 页且文字型：保留关键页优先。
    // 显式 key_page / full / procurement 始终按用户指定执行。
    let effective_mode = match requested_mode {
        Some(m) => m,
        None => {
            if page_count <= SHORT_DOC_PAGE_LIMIT {
                IndexMode::Full
            } else if native_usable_count * 2 < page_count as usize {
                IndexMode::Procurement
            } else {
                IndexMode::KeyPage
            }
        }
    };
    info!(
        "索引模式路由: pdf_id={}, requested={:?}, effective={}, pages={}, native_usable={}",
        pdf_id,
        requested_mode,
        effective_mode,
        page_count,
        native_usable_count
    );

    // 5) 扫描件探测：无书签且几乎无原生可用文本时，先 OCR 封面/目录候选/尾页。
    //    采购模式由步骤 7 的顶部条带探针完成定位，不走这里（避免先全量 OCR 多页）。
    let need_probe = page_count > SHORT_DOC_PAGE_LIMIT
        && bookmarks.len() < 2
        && native_usable_count * 5 < page_count as usize
        && effective_mode != IndexMode::Procurement;

    let mut ocr_ready_checked = false;
    let mut ocr_unavailable: Option<String> = None;
    let mut probe_errors: usize = 0;
    // 采购模式的定位结果；非采购模式保持 None。
    let mut procurement_plan: Option<ProcurementPlan> = None;
    // 本次真正 OCR 成功的页：步骤 10 写回覆盖度时据此标 ocr，
    // 不能只信 plan（plan 在 OCR 前计算，当时这些页还是 pending_scan）。
    let mut ocr_succeeded_pages: HashSet<i32> = HashSet::new();

    if need_probe && !cancelled {
        let mut probe_pages: Vec<i32> = Vec::new();
        for p in [1, 2, 3, 4, page_count] {
            if p < 1 || p > page_count || probe_pages.contains(&p) {
                continue;
            }
            // 原生文本已可用的页不得再进入探测 OCR（否则会把 native 文本覆盖成 OCR）
            let already = signals
                .iter()
                .find(|s| s.page_number == p)
                .map(|s| s.already_indexed || s.native_usable)
                .unwrap_or(false);
            if !already {
                probe_pages.push(p);
            }
        }

        if !probe_pages.is_empty() {
            ocr_ready_checked = true;
            match ensure_ocr_ready(&ocr_service) {
                Ok(()) => {
                    if let Ok(conn) = db.lock() {
                        let _ = conn.execute(
                            "UPDATE pdfs SET index_state = 'key_pages_processing',
                                 updated_at = datetime('now') WHERE id = ?1",
                            params![pdf_id],
                        );
                    }
                    emit_index_progress(
                        app_handle,
                        pdf_id,
                        "key_pages_processing",
                        0,
                        probe_pages.len() as u32,
                        0,
                        page_count as u32,
                        "processing",
                        Some("读取封面/目录/尾页线索".to_string()),
                    );

                    for (idx, pn) in probe_pages.iter().enumerate() {
                        if index_runtime.is_cancelled(pdf_id) {
                            cancelled = true;
                            break;
                        }
                        let dim = current_render_dimension(max_image_dimension);
                        match ocr_page_core(
                            pdf_id,
                            *pn,
                            &storage_path,
                            &filename,
                            folder_id,
                            &db,
                            &ocr_service,
                            &pdf_service,
                            dim,
                            None,
                        ) {
                            Ok(entry) => {
                                ocr_succeeded_pages.insert(*pn);
                                let entry_printed =
                                    extract_printed_page_number(&entry.content);
                                if let Some(sig) =
                                    signals.iter_mut().find(|s| s.page_number == *pn)
                                {
                                    sig.text = Some(entry.content);
                                    sig.text_source = TextSource::Ocr;
                                    sig.already_indexed = true;
                                    sig.printed_page = sig.printed_page.or(entry_printed);
                                }
                                if let Ok(conn) = db.lock() {
                                    update_job_page(&conn, job_id, *pn, "done", None);
                                }
                                emit_index_progress(
                                    app_handle,
                                    pdf_id,
                                    "key_pages_processing",
                                    (idx + 1) as u32,
                                    probe_pages.len() as u32,
                                    (idx + 1) as u32,
                                    page_count as u32,
                                    "processing",
                                    None,
                                );
                            }
                            Err(e) => {
                                probe_errors += 1;
                                error!("探测页 OCR 失败: pdf_id={}, page={}, {}", pdf_id, pn, e);
                                if let Ok(conn) = db.lock() {
                                    update_job_page(&conn, job_id, *pn, "error", Some(&e));
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("探测阶段 OCR 不可用，将只索引原生文本: {}", e);
                    ocr_unavailable = Some(e);
                }
            }
        }
    }

    // 6) 目录/书签解析 → 导航锚点。
    let mut toc_pairs: Vec<(i32, String)> = Vec::new();
    for sig in &signals {
        if sig.page_number > 30 {
            continue;
        }
        if let Some(text) = sig.text.as_deref() {
            if !text.trim().is_empty()
                && (looks_like_toc(text) || parse_toc_text(text, Some(sig.page_number)).len() >= 2)
            {
                toc_pairs.push((sig.page_number, text.to_string()));
            }
        }
    }
    let toc_entries = parse_toc_pages(&toc_pairs);
    let toc_last_page = toc_pairs
        .iter()
        .filter(|(p, t)| !parse_toc_pages(&[(*p, t.clone())]).is_empty())
        .map(|(p, _)| *p)
        .max();
    for (p, t) in &toc_pairs {
        if !parse_toc_pages(&[(*p, t.clone())]).is_empty() {
            if let Some(sig) = signals.iter_mut().find(|s| s.page_number == *p) {
                sig.is_toc_page = true;
            }
        }
    }

    let footer_probes: Vec<(i32, u32)> = signals
        .iter()
        .filter_map(|s| s.printed_page.map(|p| (s.page_number, p)))
        .collect();
    let offset = estimate_page_offset(&footer_probes, toc_last_page);
    let resolved_toc: Vec<ResolvedTocEntry> = resolve_toc(&toc_entries, offset, page_count);

    for r in &resolved_toc {
        if let Some(sig) = signals.iter_mut().find(|s| s.page_number == r.physical_page) {
            sig.nav_anchor = true;
            if sig.anchor_title.is_none() {
                sig.anchor_title = Some(r.entry.title.clone());
            }
        }
    }
    for b in &bookmarks {
        if let Some(sig) = signals.iter_mut().find(|s| s.page_number == b.page_number) {
            sig.nav_anchor = true;
            if sig.anchor_title.is_none() {
                sig.anchor_title = Some(b.title.clone());
            }
        }
    }

    // 7) 页面选择：先得到基础路由（角色/分数），采购模式再叠加条带探针定位结果。
    let base_requested = match effective_mode {
        IndexMode::Procurement => {
            if page_count <= SHORT_DOC_PAGE_LIMIT {
                Some(IndexMode::Full)
            } else {
                Some(IndexMode::KeyPage)
            }
        }
        other => Some(other),
    };
    let mut plan = plan_pages(&SelectionInput {
        filename: filename.clone(),
        page_count,
        requested_mode: base_requested,
        pages: signals.clone(),
    });

    if effective_mode == IndexMode::Procurement && !cancelled {
        ocr_ready_checked = true;
        ensure_ocr_ready(&ocr_service)
            .map_err(|e| format!("采购内容模式需要 OCR 服务来定位采购段: {}", e))?;
        if let Ok(conn) = db.lock() {
            let _ = conn.execute(
                "UPDATE pdfs SET index_state = 'procurement_processing', updated_at = datetime('now') WHERE id = ?1",
                params![pdf_id],
            );
        }
        emit_index_progress(
            app_handle,
            pdf_id,
            "procurement_processing",
            0,
            page_count.max(0) as u32,
            0,
            page_count.max(0) as u32,
            "processing",
            Some("定位采购内容：正在对扫描页做顶部条带探针".to_string()),
        );

        let max_pages = {
            let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
            load_procurement_max_pages(&conn)
        };

        let mut inputs: Vec<ProcurementPageInput> = Vec::with_capacity(page_count as usize);
        for pn in 1..=page_count {
            let sig = signals.iter().find(|s| s.page_number == pn);
            let existed = existing.get(&pn);
            let native_usable = sig.map(|s| s.native_usable).unwrap_or(false);
            let already_indexed = sig.map(|s| s.already_indexed).unwrap_or(false);
            let manual_key = sig.map(|s| s.manual_key).unwrap_or(false);
            let previously_skipped = existed
                .map(|e| {
                    e.coverage_state == CoverageState::Skipped
                        && e.reasons.iter().any(|r| r == REASON_SKIPPED)
                })
                .unwrap_or(false);
            let mut inp = ProcurementPageInput::new(pn);
            inp.scanned = !native_usable && !already_indexed;
            inp.already_indexed = native_usable || already_indexed;
            inp.previously_skipped = previously_skipped;
            inp.manual_key = manual_key;
            inp.existing_reasons = existed.map(|e| e.reasons.clone()).unwrap_or_default();
            inputs.push(inp);
        }

        const PROBE_CANCELLED: &str = "__procurement_probe_cancelled__";
        let mut probe_failed_pages: Vec<i32> = Vec::new();
        let mut probed_counter: u32 = 0;
        let plan_result = {
            let mut probe_closure = |pn: i32| -> Result<ProbeText, String> {
                if index_runtime.is_cancelled(pdf_id) {
                    return Err(PROBE_CANCELLED.to_string());
                }
                let image = {
                    let svc = pdf_service
                        .lock()
                        .map_err(|e| format!("PDF服务锁定失败: {}", e))?;
                    svc.render_page_with_limit(
                        Path::new(&storage_path),
                        pn as u32,
                        PROBE_RENDER_DIMENSION,
                    )
                };
                let image = match image {
                    Ok(img) => img,
                    Err(e) => {
                        warn!("采购探针渲染失败: pdf_id={}, page={}, {}", pdf_id, pn, e);
                        probe_failed_pages.push(pn);
                        probed_counter += 1;
                        return Ok(ProbeText::default());
                    }
                };
                let suspect = detect_rotation_suspect(&image);
                let result = {
                    let mut osvc = ocr_service
                        .lock()
                        .map_err(|e| format!("OCR服务锁定失败: {}", e))?;
                    probe_image_with_rotation(&mut osvc, &image, suspect)
                };
                probed_counter += 1;
                emit_index_progress(
                    app_handle,
                    pdf_id,
                    "procurement_processing",
                    probed_counter,
                    page_count.max(0) as u32,
                    0,
                    page_count.max(0) as u32,
                    "processing",
                    Some(format!("采购内容定位：已探测 {} 页", probed_counter)),
                );
                match result {
                    Ok(p) => Ok(p),
                    Err(e) => {
                        warn!("采购探针 OCR 失败: pdf_id={}, page={}, {}", pdf_id, pn, e);
                        probe_failed_pages.push(pn);
                        Ok(ProbeText::default())
                    }
                }
            };
            plan_procurement_pages(&inputs, page_count, max_pages, &mut probe_closure)
        };

        match plan_result {
            Err(e) if e == PROBE_CANCELLED => {
                cancelled = true;
                // 取消时把全部尚未索引的扫描页如实标为待补扫，避免写成 skipped。
                let mut fallback = ProcurementPlan {
                    located: true,
                    // 保留上一轮限额续跑标记：探针阶段被取消时不能丢掉采购段延续上下文。
                    budget_limited: true,
                    max_pages,
                    ..Default::default()
                };
                for inp in &inputs {
                    if inp.scanned && !inp.already_indexed && !inp.previously_skipped {
                        fallback.pending_pages.push(inp.page_number);
                        fallback.page_reasons.insert(
                            inp.page_number,
                            vec![REASON_PENDING.to_string()],
                        );
                        fallback.page_notes.insert(
                            inp.page_number,
                            "索引已取消，待补扫".to_string(),
                        );
                    }
                }
                apply_procurement_to_plan(&mut plan, &fallback, &inputs);
                procurement_plan = Some(fallback);
            }
            Err(e) => return Err(format!("采购内容定位失败: {}", e)),
            Ok(mut pp) => {
                // 单页探针失败：不当作非采购页，保留为 pending_scan 待补扫。
                for pn in &probe_failed_pages {
                    if pp.ocr_pages.contains(pn) {
                        continue;
                    }
                    pp.skipped_pages.retain(|p| p != pn);
                    if !pp.pending_pages.contains(pn) {
                        pp.pending_pages.push(*pn);
                    }
                    pp.page_reasons
                        .insert(*pn, vec![REASON_PENDING.to_string()]);
                    pp.page_notes
                        .insert(*pn, "探针识别失败，待补扫".to_string());
                }
                pp.pending_pages.sort_unstable();
                apply_procurement_to_plan(&mut plan, &pp, &inputs);
                procurement_plan = Some(pp);
            }
        }
    }

    info!(
        "路由完成: pdf_id={}, mode={}, budget={}/{}, ocr_pages={}, pending={}, skipped={}, mandatory={}",
        pdf_id,
        plan.mode,
        plan.budget_used,
        plan.budget,
        plan.ocr_pages.len(),
        procurement_plan
            .as_ref()
            .map(|p| p.pending_pages.len())
            .unwrap_or(0),
        plan.skipped_pages.len(),
        plan.mandatory_pages.len()
    );

    // 内存估算按“实际计划 OCR 的页数”而非总页数（关键页模式避免无谓高估/排队）。
    // 低内存时沿用 current_render_dimension 降分辨率策略，不中断任务。
    if !plan.ocr_pages.is_empty() {
        let active_model = ocr_service
            .lock()
            .ok()
            .and_then(|svc| svc.active_model())
            .unwrap_or(ModelType::Mobile);
        let effective_dim = current_render_dimension(max_image_dimension);
        let required_memory =
            estimate_task_memory(plan.ocr_pages.len() as u32, effective_dim, &active_model);
        if !can_start_task(required_memory) {
            warn!(
                "内存紧张，但关键页索引继续执行（selected_pages={}, dim={}）: 需要 {}MB",
                plan.ocr_pages.len(),
                effective_dim,
                required_memory / 1024 / 1024
            );
        }
    }

    // 8) 写入原生可用文本页（不消耗 OCR）。
    // 整批放入单事务：逐页 autocommit 会产生“每页一次 WAL 落盘”，页数多时开销明显。
    let mut native_written: usize = 0;
    {
        let mut conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启原生页写入事务失败: {}", e))?;
        for (sig, decision) in signals.iter().zip(plan.decisions.iter()) {
            if decision.text_source == TextSource::Native
                && decision.coverage_state == CoverageState::Native
                && !sig.already_indexed
            {
                if let Some(text) = sig.text.as_deref() {
                    if !text.trim().is_empty() {
                        upsert_native_page(&tx, pdf_id, sig.page_number, text)?;
                        native_written += 1;
                    }
                }
            }
        }
        // 分析任务登记本次计划 OCR 的页。
        for pn in &plan.ocr_pages {
            update_job_page(&tx, job_id, *pn, "pending", None);
        }
        tx.commit()
            .map_err(|e| format!("提交原生页写入事务失败: {}", e))?;
    }

    // 9) 执行关键页 OCR。
    let phase = match plan.mode {
        IndexMode::Full => "full_processing",
        IndexMode::KeyPage => "key_pages_processing",
        IndexMode::Procurement => "procurement_processing",
    };
    if !cancelled {
        if let Ok(conn) = db.lock() {
            let _ = conn.execute(
                "UPDATE pdfs SET index_state = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![phase, pdf_id],
            );
        }
    }
    emit_index_progress(
        app_handle,
        pdf_id,
        phase,
        0,
        plan.ocr_pages.len() as u32,
        native_written as u32,
        page_count as u32,
        "processing",
        None,
    );

    let mut ocr_done: usize = 0;
    let mut ocr_errors: usize = 0;
    let mut failed_pages: HashMap<i32, String> = HashMap::new();

    for pn in &plan.ocr_pages {
        if cancelled {
            break;
        }
        if index_runtime.is_cancelled(pdf_id) {
            cancelled = true;
            break;
        }

        let already = signals
            .iter()
            .find(|s| s.page_number == *pn)
            .map(|s| s.already_indexed)
            .unwrap_or(false);
        if already {
            ocr_done += 1;
            if let Ok(conn) = db.lock() {
                update_job_page(&conn, job_id, *pn, "done", None);
            }
            continue;
        }

        if !ocr_ready_checked {
            ocr_ready_checked = true;
            if let Err(e) = ensure_ocr_ready(&ocr_service) {
                ocr_unavailable = Some(e);
            }
        }
        if let Some(err) = ocr_unavailable.as_deref() {
            ocr_errors += 1;
            failed_pages.insert(*pn, err.to_string());
            if let Ok(conn) = db.lock() {
                update_job_page(&conn, job_id, *pn, "error", Some(err));
            }
            continue;
        }

        if let Ok(conn) = db.lock() {
            update_job_page(&conn, job_id, *pn, "processing", None);
        }

        let dim = current_render_dimension(max_image_dimension);
        let rotation_hint = procurement_plan
            .as_ref()
            .and_then(|p| p.page_rotations.get(pn).copied());
        match ocr_page_core(
            pdf_id,
            *pn,
            &storage_path,
            &filename,
            folder_id,
            &db,
            &ocr_service,
            &pdf_service,
            dim,
            rotation_hint,
        ) {
            Ok(entry) => {
                ocr_done += 1;
                ocr_succeeded_pages.insert(*pn);
                if let Some(sig) = signals.iter_mut().find(|s| s.page_number == *pn) {
                    sig.text = Some(entry.content);
                    sig.text_source = TextSource::Ocr;
                    sig.already_indexed = true;
                }
                if let Ok(conn) = db.lock() {
                    update_job_page(&conn, job_id, *pn, "done", None);
                }
                emit_index_progress(
                    app_handle,
                    pdf_id,
                    phase,
                    (ocr_done + ocr_errors) as u32,
                    plan.ocr_pages.len() as u32,
                    (native_written + ocr_done) as u32,
                    page_count as u32,
                    "processing",
                    None,
                );
            }
            Err(e) => {
                ocr_errors += 1;
                error!("关键页 OCR 失败: pdf_id={}, page={}, {}", pdf_id, pn, e);
                failed_pages.insert(*pn, e.clone());
                if let Ok(conn) = db.lock() {
                    update_job_page(&conn, job_id, *pn, "error", Some(&e));
                }
                emit_index_progress(
                    app_handle,
                    pdf_id,
                    phase,
                    (ocr_done + ocr_errors) as u32,
                    plan.ocr_pages.len() as u32,
                    (native_written + ocr_done) as u32,
                    page_count as u32,
                    "processing",
                    Some(e),
                );
            }
        }
    }

    // 10) 统一写回页级元数据；跳过的页如实标 Skipped/PendingScan，绝不标 done。
    // 整批单事务写入，避免每页 autocommit。
    {
        let mut conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启页元数据写入事务失败: {}", e))?;
        for (sig, decision) in signals.iter().zip(plan.decisions.iter()) {
            let reasons_json =
                serde_json::to_string(&decision.key_reasons).unwrap_or_else(|_| "[]".to_string());
            let printed = decision
                .printed_page
                .map(|p| p as i32)
                .or_else(|| sig.printed_page.map(|p| p as i32));
            let is_key_flag = if decision.is_key { 1i32 } else { 0i32 };

            let failed_note = failed_pages.get(&sig.page_number);
            let ocr_succeeded = ocr_succeeded_pages.contains(&sig.page_number);
            // 以“本次实际结果”为准写覆盖度：
            // - 失败 → pending_scan（绝不保留旧的 native/ocr 假象）
            // - OCR 成功 → ocr
            // - 其余按 plan 决策（native / skipped / pending_scan 等）
            let desired_coverage = if failed_note.is_some() {
                CoverageState::PendingScan.as_str()
            } else if ocr_succeeded {
                CoverageState::Ocr.as_str()
            } else {
                decision.coverage_state.as_str()
            };
            let desired_source = if ocr_succeeded {
                TextSource::Ocr.as_str()
            } else {
                decision.text_source.as_str()
            };
            let procurement_note = procurement_plan
                .as_ref()
                .and_then(|p| p.page_notes.get(&sig.page_number).cloned());
            let existing_note = existing
                .get(&sig.page_number)
                .and_then(|e| e.coverage_note.clone());
            let coverage_note: Option<String> = if let Some(e) = failed_note {
                Some(e.clone())
            } else if desired_coverage == CoverageState::PendingScan.as_str() {
                match procurement_note {
                    Some(n)
                        if !n.starts_with("采购段:")
                            && n != "首页窗口"
                            && n != "手动标记页" =>
                    {
                        Some(n)
                    }
                    _ => Some("本次未 OCR，可按需补扫".to_string()),
                }
            } else if desired_coverage == CoverageState::Skipped.as_str() {
                let fallback = if procurement_plan.is_some() {
                    "非采购页（采购模式）".to_string()
                } else {
                    "低价值页，已跳过".to_string()
                };
                Some(
                    procurement_note
                        .or(existing_note)
                        .unwrap_or(fallback),
                )
            } else if desired_coverage == CoverageState::Ocr.as_str() {
                // 续跑时已 OCR 的采购段页不在本次探测结果里，保留原采购段备注。
                procurement_note.or_else(|| {
                    if procurement_plan.is_some() {
                        existing_note
                    } else {
                        None
                    }
                })
            } else {
                None
            };

            let affected = tx
                .execute(
                    "UPDATE pdf_pages
                     SET page_role = ?1,
                         key_score = ?2,
                         key_reasons = ?3,
                         is_key = ?4,
                         printed_page = ?5,
                         text_source = ?6,
                         coverage_state = ?7,
                         coverage_note = ?8,
                         pipeline_version = ?9
                     WHERE pdf_id = ?10 AND page_number = ?11",
                    params![
                        decision.role.as_str(),
                        decision.key_score,
                        reasons_json.as_str(),
                        is_key_flag,
                        printed,
                        desired_source,
                        desired_coverage,
                        coverage_note.as_deref(),
                        PIPELINE_VERSION,
                        pdf_id,
                        sig.page_number
                    ],
                )
                .map_err(|e| format!("更新页元数据失败: page={}, {}", sig.page_number, e))?;

            if affected == 0 {
                tx.execute(
                    "INSERT INTO pdf_pages
                         (pdf_id, page_number, ocr_status, text_source, page_role, is_key,
                          key_score, key_reasons, coverage_state, coverage_note, printed_page,
                          pipeline_version)
                     VALUES (?1, ?2, 'pending', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        pdf_id,
                        sig.page_number,
                        desired_source,
                        decision.role.as_str(),
                        is_key_flag,
                        decision.key_score,
                        reasons_json.as_str(),
                        desired_coverage,
                        coverage_note.as_deref(),
                        printed,
                        PIPELINE_VERSION
                    ],
                )
                .map_err(|e| format!("插入页元数据失败: page={}, {}", sig.page_number, e))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交页元数据写入事务失败: {}", e))?;
    }

    // 11) 章节树 + 父子分块落库。
    let structure_pages: Vec<StructurePage> = signals
        .iter()
        .filter_map(|s| {
            let text = s.text.as_ref()?;
            if text.trim().is_empty() {
                return None;
            }
            Some(StructurePage {
                page_number: s.page_number,
                text: text.clone(),
                printed_page: s.printed_page,
            })
        })
        .collect();
    let page_texts: BTreeMap<i32, String> = structure_pages
        .iter()
        .map(|p| (p.page_number, p.text.clone()))
        .collect();
    let page_roles: BTreeMap<i32, String> = plan
        .decisions
        .iter()
        .map(|d| (d.page_number, d.role.as_str().to_string()))
        .collect();
    let structure = build_structure(page_count, &bookmarks, &resolved_toc, &structure_pages);
    let chunks = build_chunks(&structure, &page_texts, &page_roles);

    // 章节树 + 分块整体原子替换：旧数据清理、节点/分块插入、页章节路径更新要么全部生效要么全部回滚。
    {
        let mut conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启结构写入事务失败: {}", e))?;
        tx.execute("DELETE FROM doc_chunks WHERE pdf_id = ?1", params![pdf_id])
            .map_err(|e| format!("清理旧分块失败: {}", e))?;
        tx.execute("DELETE FROM doc_nodes WHERE pdf_id = ?1", params![pdf_id])
            .map_err(|e| format!("清理旧结构失败: {}", e))?;

        let mut node_ids: Vec<i64> = Vec::with_capacity(structure.nodes.len());
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO doc_nodes
                     (pdf_id, parent_id, node_type, title, level, page_start, page_end,
                      printed_page_start, anchor_text, order_index)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )
                .map_err(|e| format!("准备写入章节节点失败: {}", e))?;
            for node in &structure.nodes {
                let parent_id = node.parent_index.and_then(|i| node_ids.get(i).copied());
                stmt.execute(params![
                    pdf_id,
                    parent_id,
                    node.node_type.as_str(),
                    node.title.as_str(),
                    node.level as i32,
                    node.page_start,
                    node.page_end,
                    node.printed_page_start.map(|p| p as i32),
                    node.anchor_text.as_deref(),
                    node.order_index
                ])
                .map_err(|e| format!("写入章节节点失败: {}", e))?;
                node_ids.push(tx.last_insert_rowid());
            }
        }

        let mut chunk_ids: Vec<i64> = Vec::with_capacity(chunks.len());
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO doc_chunks
                     (pdf_id, node_id, parent_chunk_id, chunk_type, page_start, page_end,
                      text, token_count, role, section_path, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )
                .map_err(|e| format!("准备写入分块失败: {}", e))?;
            for chunk in &chunks {
                let node_id = chunk.node_index.and_then(|i| node_ids.get(i).copied());
                let parent_chunk_id = chunk
                    .parent_chunk_index
                    .and_then(|i| chunk_ids.get(i).copied());
                stmt.execute(params![
                    pdf_id,
                    node_id,
                    parent_chunk_id,
                    chunk.chunk_type.as_str(),
                    chunk.page_start,
                    chunk.page_end,
                    chunk.text.as_str(),
                    chunk.token_count,
                    chunk.role.as_deref(),
                    chunk.section_path.as_deref(),
                    chunk.content_hash.as_str()
                ])
                .map_err(|e| format!("写入分块失败: {}", e))?;
                chunk_ids.push(tx.last_insert_rowid());
            }
        }

        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE pdf_pages SET section_path = ?1
                     WHERE pdf_id = ?2 AND page_number = ?3",
                )
                .map_err(|e| format!("准备更新页章节路径失败: {}", e))?;
            for (page, path) in &structure.page_section_paths {
                stmt.execute(params![path.as_str(), pdf_id, *page])
                    .map_err(|e| format!("更新页章节路径失败: {}", e))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交结构写入事务失败: {}", e))?;
    }

    // 12) 幂等回写搜索索引（覆盖本次全部可搜索页）。
    let entries = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        load_search_entries(&conn, pdf_id)?
    };
    {
        let mut svc = search_service
            .lock()
            .map_err(|e| format!("搜索服务锁定失败: {}", e))?;
        svc.replace_pages(&entries)
            .map_err(|e| format!("回写搜索索引失败: {}", e))?;
    }
    info!("搜索索引已回写: pdf_id={}, pages={}", pdf_id, entries.len());

    // 13) 汇总并落最终状态。
    let total_errors = probe_errors + ocr_errors;
    let (indexed_count, key_count, pending_count, final_phase, final_state, pdf_status, error_message) = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("开启最终状态事务失败: {}", e))?;
        let indexed_count: i32 = tx
            .query_row(
                "SELECT COUNT(*) FROM pdf_pages
                 WHERE pdf_id = ?1 AND ocr_text IS NOT NULL AND TRIM(ocr_text) <> ''
                   AND COALESCE(coverage_state, 'unindexed') IN ('native', 'ocr')",
                params![pdf_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let key_count: i32 = tx
            .query_row(
                "SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = ?1 AND is_key = 1",
                params![pdf_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let pending_count: i32 = tx
            .query_row(
                "SELECT COUNT(*) FROM pdf_pages
                 WHERE pdf_id = ?1 AND coverage_state = 'pending_scan'",
                params![pdf_id],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let final_state = if cancelled {
            IndexState::Cancelled.as_str()
        } else if total_errors > 0 {
            IndexState::PartialError.as_str()
        } else if plan.mode == IndexMode::Full {
            IndexState::FullReady.as_str()
        } else if plan.mode == IndexMode::Procurement {
            match procurement_plan.as_ref().map(|p| p.located) {
                Some(false) => IndexState::ProcurementUnlocated.as_str(),
                _ => IndexState::ProcurementReady.as_str(),
            }
        } else {
            IndexState::KeyPagesReady.as_str()
        };
        let pdf_status = if cancelled {
            "pending"
        } else if total_errors > 0 {
            "error"
        } else {
            "done"
        };
        let final_phase = if cancelled {
            "cancelled"
        } else if total_errors > 0 {
            "partial_error"
        } else {
            "done"
        };

        let error_message = if cancelled {
            Some("索引任务已取消".to_string())
        } else if total_errors > 0 {
            let mut msg = format!(
                "{} 个页面 OCR 失败（成功索引 {} 页，待补扫 {} 页）",
                total_errors, indexed_count, pending_count
            );
            if let Some(u) = ocr_unavailable.as_deref() {
                msg.push_str("；");
                msg.push_str(u);
            }
            Some(msg)
        } else {
            None
        };

        // 用本次逐页原生文本体检结果修正 pdf_type（旧版 pdf-extract 曾把 13 个带文字层的
        // 文件误判为 scanned；重索引时顺带纠正）。
        let detected_pdf_type =
            classify_pdf_type(native_usable_count, page_count.max(0) as usize).to_string();

        tx.execute(
            "UPDATE pdfs
             SET status = ?1, index_state = ?2, index_mode = ?3,
                 indexed_pages = ?4, key_pages = ?5, analysis_version = ?6,
                 pdf_type = ?7, error_message = ?8, updated_at = datetime('now')
             WHERE id = ?9",
            params![
                pdf_status,
                final_state,
                plan.mode.to_string(),
                indexed_count,
                key_count,
                PIPELINE_VERSION,
                detected_pdf_type,
                error_message.as_deref(),
                pdf_id
            ],
        )
        .map_err(|e| format!("更新 PDF 最终状态失败: {}", e))?;

        let job_status = if cancelled {
            "cancelled"
        } else if total_errors > 0 {
            "error"
        } else {
            "done"
        };
        let _ = tx.execute(
            "UPDATE analysis_jobs
             SET status = ?1, done_pages = ?2, error_message = ?3,
                 updated_at = datetime('now')
             WHERE id = ?4",
            params![job_status, indexed_count, error_message.as_deref(), job_id],
        );
        tx.commit()
            .map_err(|e| format!("提交最终状态事务失败: {}", e))?;

        (
            indexed_count,
            key_count,
            pending_count,
            final_phase,
            final_state,
            pdf_status,
            error_message,
        )
    };

    let final_status = if cancelled {
        "cancelled"
    } else if total_errors > 0 {
        "error"
    } else {
        "done"
    };
    // 未定位采购段不是错误，但终态事件需要带上提示，让前端自动弹出采购地图的
    // “全量 OCR / 手动选页”选择界面（不自动转全量）。
    let final_message = if final_state == IndexState::ProcurementUnlocated.as_str() {
        Some("未定位到采购内容段：请选择全量 OCR 或手动标记页面后补扫".to_string())
    } else {
        error_message.clone()
    };
    emit_index_progress(
        app_handle,
        pdf_id,
        final_phase,
        page_count as u32,
        page_count as u32,
        indexed_count as u32,
        page_count as u32,
        final_status,
        final_message,
    );

    info!(
        "索引任务完成: pdf_id={}, mode={}, state={}, status={}, indexed={}/{}, key_pages={}, pending_scan={}, errors={}",
        pdf_id,
        plan.mode,
        final_state,
        pdf_status,
        indexed_count,
        page_count,
        key_count,
        pending_count,
        total_errors
    );

    Ok(())
}

// ============================================================================
// 单页补扫
// ============================================================================

fn spawn_supplement_page(app_handle: tauri::AppHandle, pdf_id: i64, page_number: i32) -> bool {
    let runtime = app_handle.state::<IndexRuntime>();
    if runtime.is_active(pdf_id) {
        return false;
    }
    if !runtime.try_begin_supplement(pdf_id, page_number) {
        return false;
    }

    let handle_for_thread = app_handle.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("ocr-supp-{}-{}", pdf_id, page_number))
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_supplement_page(&handle_for_thread, pdf_id, page_number)
            }));
            let err_msg = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(e)) => {
                    error!("补扫失败: pdf_id={}, page={}, {}", pdf_id, page_number, e);
                    Some(e)
                }
                Err(payload) => {
                    let msg = format!("补扫内部异常: {}", panic_message(payload.as_ref()));
                    error!("补扫 PANIC: pdf_id={}, page={}, {}", pdf_id, page_number, msg);
                    Some(msg)
                }
            };
            if let Some(msg) = err_msg {
                emit_index_progress(
                    &handle_for_thread,
                    pdf_id,
                    "supplement",
                    page_number as u32,
                    0,
                    0,
                    0,
                    "error",
                    Some(msg),
                );
            }
            handle_for_thread
                .state::<IndexRuntime>()
                .finish_supplement(pdf_id, page_number);
        });

    if spawned.is_err() {
        runtime.finish_supplement(pdf_id, page_number);
        return false;
    }
    true
}

fn run_supplement_page(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
    page_number: i32,
) -> Result<(), String> {
    let runtime = app_handle.state::<IndexRuntime>();
    if runtime.is_active(pdf_id) {
        return Err("该 PDF 正在建立索引，跳过补扫".to_string());
    }

    let db = app_handle.state::<Db>();
    let ocr_service = app_handle.state::<Mutex<OcrService>>();
    let pdf_service = app_handle.state::<Mutex<PdfService>>();
    let search_service = app_handle.state::<Mutex<SearchService>>();

    let (storage_path, filename, folder_id, page_count, max_dim, preprocess_mode) = {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        let max_dim = load_max_image_dimension(&conn);
        let preprocess_mode = load_preprocess_mode(&conn);
        conn.query_row(
            "SELECT storage_path, filename, folder_id, COALESCE(page_count, 0)
             FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i32>(3)?,
                    max_dim,
                    preprocess_mode,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("查询 PDF 失败: {}", e))?
        .ok_or_else(|| format!("PDF 不存在: {}", pdf_id))?
    };
    apply_preprocess_mode(&ocr_service, preprocess_mode);

    if page_number < 1 || page_number > page_count {
        return Err(format!("页码超出范围: {}", page_number));
    }

    ensure_ocr_ready(&ocr_service)?;

    emit_index_progress(
        app_handle,
        pdf_id,
        "supplement",
        page_number as u32,
        1,
        0,
        page_count as u32,
        "processing",
        None,
    );

    let entry = ocr_page_core(
        pdf_id,
        page_number,
        &storage_path,
        &filename,
        folder_id,
        &db,
        &ocr_service,
        &pdf_service,
        current_render_dimension(max_dim),
        None,
    )?;

    {
        let mut svc = search_service
            .lock()
            .map_err(|e| format!("搜索服务锁定失败: {}", e))?;
        svc.replace_pages(&[entry])
            .map_err(|e| format!("写入补扫搜索索引失败: {}", e))?;
    }

    let processed: i32;
    {
        let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
        conn.execute(
            "UPDATE pdfs
             SET indexed_pages = (
                     SELECT COUNT(*) FROM pdf_pages
                     WHERE pdf_id = ?1 AND ocr_text IS NOT NULL AND TRIM(ocr_text) <> ''
                       AND COALESCE(coverage_state, 'unindexed') IN ('native', 'ocr')
                 ),
                 updated_at = datetime('now')
             WHERE id = ?1",
            params![pdf_id],
        )
        .map_err(|e| format!("刷新索引计数失败: {}", e))?;
        processed = conn
            .query_row(
                "SELECT COUNT(*) FROM pdf_pages
                 WHERE pdf_id = ?1 AND ocr_text IS NOT NULL AND TRIM(ocr_text) <> ''
                   AND COALESCE(coverage_state, 'unindexed') IN ('native', 'ocr')",
                params![pdf_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
    }

    emit_index_progress(
        app_handle,
        pdf_id,
        "supplement",
        page_number as u32,
        1,
        processed as u32,
        page_count as u32,
        "done",
        None,
    );

    info!("单页补扫完成: pdf_id={}, page={}", pdf_id, page_number);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn
    }

    fn insert_pdf(conn: &Connection, id: i64, filename: &str, page_count: i32) {
        conn.execute(
            "INSERT INTO pdfs (id, filename, storage_path, page_count, status)
             VALUES (?1, ?2, '/tmp/x.pdf', ?3, 'pending')",
            params![id, filename, page_count],
        )
        .unwrap();
    }

    #[test]
    fn requested_mode_parsing_is_strict() {
        assert_eq!(parse_requested_mode(None).unwrap(), None);
        assert_eq!(parse_requested_mode(Some("auto")).unwrap(), None);
        assert_eq!(parse_requested_mode(Some("FULL")).unwrap(), Some(IndexMode::Full));
        assert_eq!(
            parse_requested_mode(Some("key_page")).unwrap(),
            Some(IndexMode::KeyPage)
        );
        assert_eq!(
            parse_requested_mode(Some("procurement")).unwrap(),
            Some(IndexMode::Procurement)
        );
        assert_eq!(
            parse_requested_mode(Some("procure")).unwrap(),
            Some(IndexMode::Procurement)
        );
        assert!(parse_requested_mode(Some("bogus")).is_err());
    }

    #[test]
    fn procurement_coverage_reports_segments_and_budget() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 10);
        conn.execute(
            "UPDATE pdfs SET index_mode = 'procurement', index_state = 'procurement_ready',
                 status = 'done' WHERE id = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state,
                  coverage_note, key_reasons)
             VALUES
                 (1, 1, '封面', 'done', 'ocr', 'ocr', '首页窗口',
                  '[\"采购内容\",\"首页窗口\"]'),
                 (1, 2, '技术规范书', 'done', 'ocr', 'ocr', '采购段:技术规范书',
                  '[\"采购内容\",\"采购段:技术规范\",\"锚点:技术规范书\"]'),
                 (1, 3, '参数表', 'done', 'ocr', 'ocr', '采购段:技术规范书',
                  '[\"采购内容\",\"采购段:技术规范\",\"锚点:技术规范书\",\"procurement_budget_cap\"]'),
                 (1, 4, NULL, 'pending', 'none', 'pending_scan', '受采购预算限制',
                  '[\"采购段待补扫\"]'),
                 (1, 5, NULL, 'pending', 'none', 'skipped', '非采购页',
                  '[\"非采购页\"]')",
            [],
        )
        .unwrap();

        let cov = compute_index_coverage(&conn, 1).unwrap();
        assert_eq!(cov.index_mode, "procurement");
        assert_eq!(cov.procurement_located, Some(true));
        assert_eq!(cov.procurement_budget_limited, Some(true));
        assert_eq!(cov.procurement_max_pages, Some(DEFAULT_PROCUREMENT_MAX_PAGES));
        assert!(cov.notice.as_deref().unwrap_or("").contains("预算限制"));

        let (_located, _limited, _max, segments) =
            load_procurement_map_fields(&conn, 1, &cov).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start_page, 2);
        assert_eq!(segments[0].end_page, 3);
        assert_eq!(segments[0].kind, "tech_spec");
        assert_eq!(segments[0].anchor_title, "技术规范书");
        assert_eq!(segments[0].ocr_pages, 2);
    }

    #[test]
    fn procurement_unlocated_coverage_prompts_instead_of_silent_skip() {
        let conn = mem_conn();
        insert_pdf(&conn, 2, "无锚点合同.pdf", 30);
        conn.execute(
            "UPDATE pdfs SET index_mode = 'procurement', index_state = 'procurement_unlocated',
                 status = 'done' WHERE id = 2",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_status, text_source, coverage_state, key_reasons)
             VALUES (2, 1, 'pending', 'none', 'pending_scan', '[\"采购段待补扫\"]')",
            [],
        )
        .unwrap();
        let cov = compute_index_coverage(&conn, 2).unwrap();
        assert_eq!(cov.procurement_located, Some(false));
        assert_eq!(cov.pending_scan_pages, 1);
        assert_eq!(cov.skipped_pages, 0);
        assert!(cov
            .notice
            .as_deref()
            .unwrap_or("")
            .contains("未在文档中定位到采购内容段"));
    }

    #[test]
    fn coverage_counts_are_explicit_and_honest() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 10);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state, is_key)
             VALUES
                 (1, 1, '甲方信息', 'done', 'native', 'native', 1),
                 (1, 2, '付款条款', 'done', 'ocr', 'ocr', 0),
                 (1, 3, NULL, 'pending', 'none', 'pending_scan', 0),
                 (1, 4, NULL, 'pending', 'none', 'skipped', 0),
                 (1, 5, NULL, 'pending', 'none', 'unindexed', 0)",
            [],
        )
        .unwrap();

        let cov = compute_index_coverage(&conn, 1).unwrap();
        assert_eq!(cov.total_pages, 10);
        assert_eq!(cov.indexed_pages, 2);
        assert_eq!(cov.native_pages, 1);
        assert_eq!(cov.ocr_pages, 1);
        assert_eq!(cov.pending_scan_pages, 1);
        assert_eq!(cov.skipped_pages, 1);
        assert_eq!(cov.unindexed_pages, 6, "未建行页也要计入未索引");
        assert_eq!(cov.key_pages, 1);
        assert!((cov.searchable_percent - 20.0).abs() < 0.01);
        assert!(cov.notice.as_deref().unwrap_or("").contains("尚未"));
    }

    #[test]
    fn manual_key_mark_and_unmark_keep_reasons_consistent() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 20);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_status, text_source, coverage_state, key_score, key_reasons)
             VALUES (1, 8, 'pending', 'none', 'skipped', 10.0, '[\"clause:payment\"]')",
            [],
        )
        .unwrap();

        apply_page_key(&conn, 1, 8, true).unwrap();
        let (is_key, score, reasons): (i32, f32, String) = conn
            .query_row(
                "SELECT is_key, key_score, key_reasons FROM pdf_pages
                 WHERE pdf_id = 1 AND page_number = 8",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(is_key, 1);
        assert!(score >= 60.0);
        assert!(reasons.contains("manual"));
        assert!(reasons.contains("clause:payment"), "原有理由必须保留");
        let key_count: i32 = conn
            .query_row("SELECT key_pages FROM pdfs WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(key_count, 1);

        apply_page_key(&conn, 1, 8, false).unwrap();
        let (is_key, reasons): (i32, String) = conn
            .query_row(
                "SELECT is_key, key_reasons FROM pdf_pages
                 WHERE pdf_id = 1 AND page_number = 8",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(is_key, 0);
        assert!(!reasons.contains("manual"));
        assert!(reasons.contains("clause:payment"));

        let bad = apply_page_key(&conn, 1, 99, true);
        assert!(bad.is_err());
    }

    #[test]
    fn existing_pages_recognize_legacy_ocr_as_indexed() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 3);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state, is_key, key_reasons)
             VALUES
                 (1, 1, '原生文字内容', 'done', 'native', 'native', 0, '[]'),
                 (1, 2, '旧版本OCR文字', 'done', 'none', 'unindexed', 0, '[]'),
                 (1, 3, '', 'pending', 'none', 'skipped', 0, '[]')",
            [],
        )
        .unwrap();
        let map = load_existing_pages(&conn, 1).unwrap();
        assert!(map[&1].indexed);
        assert_eq!(map[&1].text_source, TextSource::Native);
        assert!(map[&2].indexed, "旧版 done 页应视为已索引");
        assert_eq!(map[&2].text_source, TextSource::Ocr);
        assert!(!map[&3].indexed);
    }

    #[test]
    fn pending_candidates_rank_query_intent() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 30);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, page_role, key_score, key_reasons, coverage_state)
             VALUES
                 (1, 6, 'body', 60.0, '[\"clause:amount\"]', 'pending_scan'),
                 (1, 5, 'body', 30.0, '[\"clause:payment\"]', 'pending_scan')",
            [],
        )
        .unwrap();
        let (total, candidates) = collect_pending_candidates(&conn, None, Some(1), "付款方式").unwrap();
        assert_eq!(total, 2);
        assert_eq!(candidates[0].page_number, 5, "命中付款意图的页应排前");
    }

    #[test]
    fn search_entries_only_include_indexed_text() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "合同.pdf", 4);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state)
             VALUES
                 (1, 1, '第一页内容', 'done', 'native', 'native'),
                 (1, 2, '第二页内容', 'done', 'ocr', 'ocr'),
                 (1, 3, '待补扫页', 'pending', 'none', 'pending_scan'),
                 (1, 4, '', 'pending', 'none', 'skipped')",
            [],
        )
        .unwrap();
        let entries = load_search_entries(&conn, 1).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].page_number, 1);
        assert_eq!(entries[1].page_number, 2);
    }

    #[test]
    fn interrupted_index_jobs_are_collected_and_marked_cancelled() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "a.pdf", 20);
        insert_pdf(&conn, 2, "b.pdf", 20);
        conn.execute(
            "INSERT INTO analysis_jobs (pdf_id, job_type, status, mode) VALUES
                 (1, 'index', 'running', 'key_page'),
                 (2, 'index', 'done', 'full'),
                 (1, 'index', 'running', 'auto')",
            [],
        )
        .unwrap();

        let jobs = collect_interrupted_index_jobs(&conn);
        assert_eq!(jobs.len(), 1, "同一 PDF 的重复中断记录应去重");
        assert_eq!(jobs[0].0, 1);
        let still_running: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM analysis_jobs WHERE status = 'running'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_running, 0);
    }

    /// P2-2：视觉信号缓存同指纹命中、仅缓存无可用原生文本页、指纹变化即失效。
    #[test]
    fn visual_cache_roundtrips_and_invalidates_on_fingerprint_change() {
        use crate::services::native_text::NativeTextMetrics;
        use crate::services::pdf_service::NativePageAnalysis;

        fn metrics(usable: bool) -> NativeTextMetrics {
            NativeTextMetrics {
                char_count: if usable { 2 } else { 0 },
                non_whitespace_chars: if usable { 2 } else { 0 },
                meaningful_chars: if usable { 2 } else { 0 },
                replacement_chars: 0,
                replacement_ratio: 0.0,
                printable_ratio: 1.0,
                long_token_ratio: 0.0,
                cjk_chars: if usable { 2 } else { 0 },
                alnum_chars: 0,
                usable,
                reasons: Vec::new(),
            }
        }

        let conn = mem_conn();
        insert_pdf(&conn, 1, "扫描件.pdf", 2);
        let analysis = DocumentAnalysis {
            page_count: 2,
            pages: vec![
                NativePageAnalysis {
                    page_number: 1,
                    text: String::new(),
                    metrics: metrics(false),
                    width: 100.0,
                    height: 100.0,
                    visual: VisualSignal {
                        ink_ratio: 0.1,
                        red_ratio: 0.02,
                    },
                    label: None,
                },
                NativePageAnalysis {
                    page_number: 2,
                    text: "正文".to_string(),
                    metrics: metrics(true),
                    width: 100.0,
                    height: 100.0,
                    visual: VisualSignal::default(),
                    label: None,
                },
            ],
            bookmarks: Vec::new(),
        };

        persist_visual_cache(&conn, 1, (111, 222), &analysis).unwrap();
        let loaded = load_visual_cache_if_valid(&conn, 1, Some((111, 222))).unwrap();
        assert_eq!(loaded.len(), 1, "原生可用页不应写入视觉缓存");
        let sig = loaded.get(&1).expect("扫描页视觉缓存应命中");
        assert!((sig.ink_ratio - 0.1).abs() < 1e-6);
        assert!((sig.red_ratio - 0.02).abs() < 1e-6);

        // 文件指纹变化/缺失时缓存失效，回退重新计算。
        assert!(load_visual_cache_if_valid(&conn, 1, Some((111, 223))).is_none());
        assert!(load_visual_cache_if_valid(&conn, 1, None).is_none());
    }

    #[test]
    fn upsert_native_page_replaces_legacy_ocr_and_clears_stale_regions() {
        let conn = mem_conn();
        insert_pdf(&conn, 1, "文字型.pdf", 1);
        conn.execute(
            "INSERT INTO pdf_pages
                 (pdf_id, page_number, ocr_text, ocr_status, text_source, coverage_state, ocr_regions, ocr_low_conf)
             VALUES (1, 1, '旧 OCR 文本', 'done', 'ocr', 'ocr', '[{\"x0\":0.1}]', 5)",
            [],
        )
        .unwrap();

        upsert_native_page(&conn, 1, 1, "原生文字层内容").unwrap();

        let (text, source, coverage, regions, low_conf): (
            String,
            String,
            String,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT ocr_text, text_source, coverage_state, ocr_regions, COALESCE(ocr_low_conf, 0)
                 FROM pdf_pages WHERE pdf_id = 1 AND page_number = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(text, "原生文字层内容");
        assert_eq!(source, "native");
        assert_eq!(coverage, "native");
        assert!(regions.is_none(), "切换为原生文本后必须清除旧 OCR 高亮坐标");
        assert_eq!(low_conf, 0);
    }

    #[test]
    fn scheduler_queue_is_fifo_deduped_and_cancellable() {
        let mut q = SchedulerQueue::default();
        assert!(q.enqueue(IndexTask {
            pdf_id: 1,
            requested_mode: None,
        }));
        assert!(q.enqueue(IndexTask {
            pdf_id: 2,
            requested_mode: Some(IndexMode::Full),
        }));
        assert!(
            !q.enqueue(IndexTask {
                pdf_id: 2,
                requested_mode: None,
            }),
            "同一 PDF 不允许重复排队"
        );
        // 取消队列中的 2 号任务：立即移除且只成功一次
        assert!(q.cancel_queued(2));
        assert!(!q.cancel_queued(2));

        let first = q.pop().expect("应弹出队首任务");
        assert_eq!(first.pdf_id, 1);
        assert_eq!(q.running, 1);
        assert!(q.pop().is_none(), "被取消的任务不应再被取出");
        // 正在运行的 1 号任务不在队列中，cancel_queued 不命中（由 IndexRuntime 协作取消）
        assert!(!q.cancel_queued(1));
        q.finish_task();
        assert_eq!(q.running, 0);
        q.finish_task();
        assert_eq!(q.running, 0, "运行计数不得下溢");
    }
}
