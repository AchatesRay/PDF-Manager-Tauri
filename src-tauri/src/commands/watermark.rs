//! 水印识别 / 原地删除的 Tauri 命令层。
//!
//! 设计约定：
//! - 重活（解析 PDF、写临时文件、校验替换、Tantivy 重建）都放在
//!   `tauri::async_runtime::spawn_blocking` 中，避免冻结 IPC / UI。
//! - 锁纪律：先释放数据库 Mutex，再获取搜索服务 Mutex，防止锁序交叉。
//! - 删除成功后同步更新 `pdfs.file_size`、清理受影响页旧索引内容，
//!   并重建该 PDF 的 Tantivy 条目，避免继续搜索到已删除的水印文字。

use crate::db::Db;
use crate::models::watermark::{WatermarkRemovalResult, WatermarkReport};
use crate::services::search_service::{PageIndexEntry, SearchService};
use crate::services::watermark_service::{
    detect_watermarks as detect_watermarks_in_file, remove_watermarks_in_place,
};
use rusqlite::params;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::Manager;
use tracing::{info, warn};

/// 检测单个 PDF 中的水印候选（仅识别，不修改文件）。
#[tauri::command]
pub async fn detect_watermarks(
    pdf_id: i64,
    app_handle: tauri::AppHandle,
) -> Result<WatermarkReport, String> {
    tauri::async_runtime::spawn_blocking(move || detect_watermarks_blocking(&app_handle, pdf_id))
        .await
        .map_err(|e| format!("水印检测任务执行失败: {}", e))?
}

fn detect_watermarks_blocking(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
) -> Result<WatermarkReport, String> {
    let db = app_handle.state::<Db>();
    let (storage_path, filename) = {
        let conn = db
            .lock()
            .map_err(|e| format!("数据库锁定失败: {}", e))?;
        conn.query_row(
            "SELECT storage_path, filename FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(|e| format!("PDF 不存在或读取失败 (id={}): {}", pdf_id, e))?
    };

    let path = PathBuf::from(&storage_path);
    let analysis = detect_watermarks_in_file(&path)?;
    Ok(WatermarkReport {
        pdf_id,
        filename,
        page_count: analysis.page_count,
        candidates: analysis.candidates,
        notes: analysis.notes,
    })
}

/// 按勾选结果原地删除水印。
///
/// 文件替换成功后同步更新数据库与搜索索引；若数据库/索引清理失败，
/// 返回成功结果并在 warnings 中说明，避免用户误以为文件没改而重复删除。
#[tauri::command]
pub async fn remove_watermarks(
    pdf_id: i64,
    candidate_ids: Vec<String>,
    app_handle: tauri::AppHandle,
) -> Result<WatermarkRemovalResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        remove_watermarks_blocking(&app_handle, pdf_id, &candidate_ids)
    })
    .await
    .map_err(|e| format!("水印删除任务执行失败: {}", e))?
}

fn remove_watermarks_blocking(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
    candidate_ids: &[String],
) -> Result<WatermarkRemovalResult, String> {
    if candidate_ids.is_empty() {
        return Err("未选择要删除的水印".to_string());
    }
    let db = app_handle.state::<Db>();
    let storage_path: String = {
        let conn = db
            .lock()
            .map_err(|e| format!("数据库锁定失败: {}", e))?;
        conn.query_row(
            "SELECT storage_path FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("PDF 不存在或读取失败 (id={}): {}", pdf_id, e))?
    };

    let path = PathBuf::from(&storage_path);
    let outcome = remove_watermarks_in_place(&path, candidate_ids)?;
    let new_file_size = std::fs::metadata(&path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);

    let mut warnings = outcome.warnings.clone();
    let cleared_index_pages = finalize_after_removal(
        app_handle,
        pdf_id,
        &outcome.affected_pages,
        new_file_size,
        &mut warnings,
    );

    info!(
        "水印删除完成: pdf_id={}, candidates={}, occurrences={}, modified_pages={}, cleared_index_pages={}, warnings={}",
        pdf_id,
        outcome.removed_candidates,
        outcome.removed_occurrences,
        outcome.modified_pages,
        cleared_index_pages,
        warnings.len()
    );

    Ok(WatermarkRemovalResult {
        pdf_id,
        removed_candidates: outcome.removed_candidates,
        removed_occurrences: outcome.removed_occurrences,
        modified_pages: outcome.modified_pages,
        cleared_index_pages,
        warnings,
    })
}

/// 文件已原地替换后，清理受影响页的旧文本/索引内容，并重建该 PDF 的搜索索引。
///
/// 返回实际被重置的 `pdf_pages` 行数（对应 `WatermarkRemovalResult.cleared_index_pages`）。
fn finalize_after_removal(
    app_handle: &tauri::AppHandle,
    pdf_id: i64,
    affected_pages: &[u32],
    new_file_size: i64,
    warnings: &mut Vec<String>,
) -> u32 {
    let db = app_handle.state::<Db>();
    let search_service = app_handle.state::<Mutex<SearchService>>();

    let mut cleared_pages: u32 = 0;
    let mut entries: Option<Vec<PageIndexEntry>> = None;

    {
        let conn = match db.lock() {
            Ok(c) => c,
            Err(e) => {
                warnings.push(format!("数据库锁定失败，索引清理未完成: {}", e));
                return 0;
            }
        };
        let tx = match conn.unchecked_transaction() {
            Ok(t) => t,
            Err(e) => {
                warnings.push(format!("开启索引清理事务失败: {}", e));
                return 0;
            }
        };

        for page_number in affected_pages {
            match tx.execute(
                "UPDATE pdf_pages
                 SET ocr_text = NULL,
                     ocr_regions = NULL,
                     ocr_low_conf = 0,
                     ocr_status = 'pending',
                     text_source = 'none',
                     coverage_state = 'unindexed',
                     coverage_note = ?1,
                     content_hash = NULL
                 WHERE pdf_id = ?2 AND page_number = ?3",
                params!["水印已删除，待重新索引", pdf_id, *page_number as i64],
            ) {
                Ok(rows) => cleared_pages += rows as u32,
                Err(e) => {
                    warnings.push(format!("清理第 {} 页索引状态失败: {}", page_number, e));
                }
            }
        }

        // 结构树/分块/视觉缓存均可能引用旧页面文本，统一失效，等待重新索引重建
        if let Err(e) = tx.execute("DELETE FROM doc_chunks WHERE pdf_id = ?1", params![pdf_id]) {
            warnings.push(format!("清理旧分块失败: {}", e));
        }
        if let Err(e) = tx.execute("DELETE FROM doc_nodes WHERE pdf_id = ?1", params![pdf_id]) {
            warnings.push(format!("清理旧结构节点失败: {}", e));
        }
        if let Err(e) = tx.execute(
            "DELETE FROM pdf_visual_cache WHERE pdf_id = ?1",
            params![pdf_id],
        ) {
            warnings.push(format!("清理旧视觉缓存失败: {}", e));
        }
        if let Err(e) = tx.execute(
            "UPDATE pdfs
             SET file_size = ?1,
                 visual_cache_mtime_ns = NULL,
                 visual_cache_size = NULL,
                 updated_at = datetime('now')
             WHERE id = ?2",
            params![new_file_size, pdf_id],
        ) {
            warnings.push(format!("更新 PDF 文件大小失败: {}", e));
        }

        let remaining: i64 = match tx.query_row(
            "SELECT COUNT(*) FROM pdf_pages
             WHERE pdf_id = ?1
               AND ocr_text IS NOT NULL
               AND TRIM(ocr_text) <> ''
               AND COALESCE(coverage_state, 'unindexed') IN ('native', 'ocr')",
            params![pdf_id],
            |row| row.get(0),
        ) {
            Ok(n) => n,
            Err(e) => {
                warnings.push(format!("统计剩余可搜索页失败: {}", e));
                0
            }
        };

        if remaining == 0 {
            if let Err(e) = tx.execute(
                "UPDATE pdfs
                 SET status = 'pending',
                     index_state = 'not_started',
                     indexed_pages = 0,
                     key_pages = 0,
                     error_message = NULL
                 WHERE id = ?1",
                params![pdf_id],
            ) {
                warnings.push(format!("更新 PDF 索引状态失败: {}", e));
            }
        } else if let Err(e) = tx.execute(
            "UPDATE pdfs
             SET indexed_pages = ?1,
                 index_state = 'partial_error',
                 error_message = ?2
             WHERE id = ?3",
            params![remaining, "水印已删除，部分页面待重新索引", pdf_id],
        ) {
            warnings.push(format!("更新 PDF 部分索引状态失败: {}", e));
        }

        if let Err(e) = tx.commit() {
            warnings.push(format!(
                "提交水印清理事务失败，搜索索引未重建: {}",
                e
            ));
            return cleared_pages;
        }

        // 事务已提交：读取剩余可搜索页用于重建 Tantivy 条目（读完立即放数据库锁）
        let mut collected: Vec<PageIndexEntry> = Vec::new();
        match conn.prepare(
            "SELECT pp.id, pp.pdf_id, pdfs.folder_id, pp.page_number, pdfs.filename, pp.ocr_text
             FROM pdf_pages pp
             JOIN pdfs ON pdfs.id = pp.pdf_id
             WHERE pp.pdf_id = ?1
               AND pp.ocr_text IS NOT NULL AND TRIM(pp.ocr_text) <> ''
               AND COALESCE(pp.coverage_state, 'unindexed') IN ('native', 'ocr')
             ORDER BY pp.page_number ASC",
        ) {
            Ok(mut stmt) => match stmt.query_map(params![pdf_id], |row| {
                Ok(PageIndexEntry {
                    page_id: row.get::<_, i64>(0)? as u64,
                    pdf_id: row.get::<_, i64>(1)? as u64,
                    folder_id: row.get::<_, Option<i64>>(2)?,
                    page_number: row.get::<_, i64>(3)? as u32,
                    filename: row.get::<_, String>(4)?,
                    content: row.get::<_, String>(5)?,
                })
            }) {
                Ok(rows) => {
                    for entry in rows.flatten() {
                        collected.push(entry);
                    }
                }
                Err(e) => warnings.push(format!("读取重建索引页失败: {}", e)),
            },
            Err(e) => warnings.push(format!("准备重建索引查询失败: {}", e)),
        }
        entries = Some(collected);
    } // 先释放数据库锁，再锁搜索服务

    if let Some(entries) = entries {
        match search_service.lock() {
            Ok(mut ss) => {
                if let Err(e) = ss.reindex_pdfs(&[pdf_id as u64], &entries) {
                    warnings.push(format!("重建搜索索引失败: {}", e));
                }
            }
            Err(e) => warnings.push(format!("获取搜索服务锁失败: {}", e)),
        }
    }

    cleared_pages
}
