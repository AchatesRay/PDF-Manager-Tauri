use crate::db::Db;
use crate::models::{PdfInfo, PdfStatus, PdfType};
use crate::services::ocr_service::RegionBox;
use crate::services::search_service::{PageIndexEntry, NormRect, SearchResult, SearchService};
use rusqlite::params;
use std::sync::Mutex;
use tauri::State;
use tracing::{debug, error, info, warn};

/// 索引页数少于数据库应有页数时从数据库回填（T1 索引版本升级的安全网）。
///
/// 索引版本变更（如 v5→v6）会备份旧索引并重建空索引；若不回填，
/// 老用户升级后搜索会静默变空，只能靠 force 重识别恢复。
///
/// 门控改为「索引里的页数 ≥ 数据库里有文字的页数」才跳过：旧实现只看
/// `doc_count() > 0`，一旦回填被中途打断（或新索引里只写进了少数几页），
/// 剩余页面就永远补不回来，表现为「搜得到新文件、搜不到老文件」。
/// 补齐走 `replace_pages`（按 page_id 先删后写），重跑不会产生重复结果。
pub fn refill_index_from_db(
    conn: &rusqlite::Connection,
    search_service: &mut SearchService,
) -> Result<usize, String> {
    let expected: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pdf_pages
             WHERE ocr_text IS NOT NULL AND TRIM(ocr_text) <> ''",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| format!("统计待回填页数失败: {}", e))? as u64;

    // 库里本来就没有可搜索的页，或索引已覆盖全部页：无需回填
    if expected == 0 || search_service.doc_count() >= expected {
        return Ok(0);
    }

    let mut stmt = conn
        .prepare(
            "SELECT pp.id, pp.pdf_id, pdfs.folder_id, pp.page_number, pdfs.filename, pp.ocr_text
             FROM pdf_pages pp
             JOIN pdfs ON pdfs.id = pp.pdf_id
             WHERE pp.ocr_text IS NOT NULL AND TRIM(pp.ocr_text) <> ''",
        )
        .map_err(|e| format!("准备回填查询失败: {}", e))?;

    // 回填前记录索引是否为空：全新空索引走纯追加，部分索引走逐页幂等覆盖。
    // 两者都通过流式分批接口消费查询迭代器，不再把所有页文本一次性读入 Vec。
    let before = search_service.doc_count();
    let empty_index = before == 0;

    let rows = stmt
        .query_map([], |row| {
            Ok(PageIndexEntry {
                page_id: row.get::<_, i64>(0)? as u64,
                pdf_id: row.get::<_, i64>(1)? as u64,
                folder_id: row.get::<_, Option<i64>>(2)?,
                page_number: row.get::<_, i64>(3)? as u32,
                filename: row.get::<_, String>(4)?,
                content: row.get::<_, String>(5)?,
            })
        })
        .map_err(|e| format!("执行回填查询失败: {}", e))?;
    let entries = rows.filter_map(|r| r.ok());

    let count = if empty_index {
        search_service
            .append_pages_streaming(entries)
            .map_err(|e| format!("空索引回填失败: {}", e))?
    } else {
        search_service
            .replace_pages_streaming(entries)
            .map_err(|e| format!("增量回填索引失败: {}", e))?
    };
    if count == 0 {
        return Ok(0);
    }

    info!(
        "索引已从数据库补齐: 写入 {} 页（回填前索引 {} 页 / 数据库应有 {} 页，模式={}）",
        count,
        before,
        expected,
        if empty_index { "append" } else { "replace" }
    );
    Ok(count)
}

/// 搜索PDF内容
#[tauri::command]
pub fn search(
    query: String,
    folder_id: Option<i64>,
    search_service: State<'_, Mutex<SearchService>>,
) -> Result<Vec<SearchResult>, String> {
    info!("开始搜索PDF内容: query='{}', folder_id={:?}", query, folder_id);

    if query.trim().is_empty() {
        warn!("搜索查询为空");
        return Ok(Vec::new());
    }

    let svc = match search_service.lock() {
        Ok(s) => s,
        Err(e) => {
            error!("获取搜索服务锁失败: {}", e);
            return Err(format!("搜索服务锁定失败: {}", e));
        }
    };

    match svc.search(&query, folder_id, 50) {
        Ok(results) => {
            info!("搜索完成: 找到 {} 条结果", results.len());
            if !results.is_empty() {
                debug!("搜索结果示例: {:?}", &results[0..std::cmp::min(3, results.len())]);
            }
            Ok(results)
        }
        Err(e) => {
            error!("搜索失败: query='{}', 错误: {}", query, e);
            Err(format!("搜索失败: {}", e))
        }
    }
}

/// 获取某页命中关键字的归一化矩形（搜索预览高亮）。
///
/// - 只取 Db 锁，不碰 search/ocr 服务锁（与现有只读命令锁序口径一致）；
/// - `ocr_regions` 为 NULL（升级前的旧数据）或 JSON 损坏 → 返回空数组，
///   前端不高亮但搜索/导航不受影响；坐标由「强制重识别」产出（方案甲）。
#[tauri::command]
pub fn get_page_matches(
    pdf_id: i64,
    page_number: i32,
    query: String,
    db: State<'_, Db>,
) -> Result<Vec<NormRect>, String> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }

    let regions_json: Option<String> = {
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;
        match conn.query_row(
            "SELECT ocr_regions FROM pdf_pages WHERE pdf_id = ?1 AND page_number = ?2",
            params![pdf_id, page_number],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(Vec::new()),
            Err(e) => {
                error!("查询页面坐标失败: pdf_id={}, page={}, {}", pdf_id, page_number, e);
                return Err(format!("查询页面坐标失败: {}", e));
            }
        }
    };

    let Some(json) = regions_json else {
        // 旧数据无坐标：不高亮（不报错）
        debug!("页面无坐标数据（旧 OCR 结果）: pdf_id={}, page={}", pdf_id, page_number);
        return Ok(Vec::new());
    };

    let regions: Vec<RegionBox> = match serde_json::from_str(&json) {
        Ok(r) => r,
        Err(e) => {
            warn!("页面坐标 JSON 损坏: pdf_id={}, page={}, {}", pdf_id, page_number, e);
            return Ok(Vec::new());
        }
    };

    let rects = SearchService::match_page_regions(&regions, &query);
    debug!(
        "页面命中定位: pdf_id={}, page={}, 区域={}, 命中={}",
        pdf_id,
        page_number,
        regions.len(),
        rects.len()
    );
    Ok(rects)
}

/// 某页的识别质量信息（供查看器提示，不参与搜索）
#[derive(serde::Serialize)]
pub struct PageOcrInfo {
    /// `null` = 该页没有识别记录（尚未 OCR）
    pub ocr_status: Option<String>,
    /// `null` = 老数据没有记录（升级前的识别结果），不等于「没有丢弃」
    pub low_conf: Option<i64>,
    /// 是否保存了可高亮的位置坐标（旧数据为 false）
    pub has_regions: bool,
}

/// 查询某页的识别质量信息：低置信丢弃行数 + 是否存有坐标
#[tauri::command]
pub fn get_page_ocr_info(
    pdf_id: i64,
    page_number: i32,
    db: State<'_, Db>,
) -> Result<PageOcrInfo, String> {
    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    match conn.query_row(
        "SELECT ocr_status, ocr_low_conf, ocr_regions
         FROM pdf_pages WHERE pdf_id = ?1 AND page_number = ?2",
        params![pdf_id, page_number],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    ) {
        Ok((ocr_status, low_conf, regions)) => Ok(PageOcrInfo {
            ocr_status,
            low_conf,
            has_regions: regions
                .map(|json| json.trim() != "" && json.trim() != "[]")
                .unwrap_or(false),
        }),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(PageOcrInfo {
            ocr_status: None,
            low_conf: None,
            has_regions: false,
        }),
        Err(e) => {
            error!("查询页面识别信息失败: pdf_id={}, page={}, {}", pdf_id, page_number, e);
            Err(format!("查询页面识别信息失败: {}", e))
        }
    }
}

/// 搜索PDF文件名
#[tauri::command]
pub fn search_filename(
    query: String,
    folder_id: Option<i64>,
    db: State<'_, Db>,
) -> Result<Vec<PdfInfo>, String> {
    info!("开始搜索PDF文件名: query='{}', folder_id={:?}", query, folder_id);

    if query.trim().is_empty() {
        warn!("搜索查询为空");
        return Ok(Vec::new());
    }

    let conn = match db.lock() {
        Ok(c) => c,
        Err(e) => {
            error!("获取数据库锁失败: {}", e);
            return Err(format!("数据库锁定失败: {}", e));
        }
    };

    let search_pattern = format!("%{}%", query);
    debug!("搜索模式: {}", search_pattern);

    let sql = match folder_id {
        Some(_) => "SELECT id, folder_id, filename, page_count, pdf_type, status, index_mode, index_state, indexed_pages, key_pages FROM pdfs WHERE filename LIKE ?1 AND folder_id = ?2 ORDER BY created_at DESC",
        None => "SELECT id, folder_id, filename, page_count, pdf_type, status, index_mode, index_state, indexed_pages, key_pages FROM pdfs WHERE filename LIKE ?1 ORDER BY created_at DESC",
    };

    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(e) => {
            error!("准备SQL语句失败: {}", e);
            return Err(format!("数据库查询准备失败: {}", e));
        }
    };

    fn row_to_pdf_info(row: &rusqlite::Row) -> rusqlite::Result<PdfInfo> {
        let status_str: String = row.get(5)?;
        let pdf_type_str: String = row.get(4)?;
        Ok(PdfInfo {
            id: row.get(0)?,
            folder_id: row.get(1)?,
            filename: row.get(2)?,
            page_count: row.get(3)?,
            pdf_type: pdf_type_str.parse().unwrap_or(PdfType::Scanned),
            status: status_str.parse().unwrap_or(PdfStatus::Pending),
            progress: None,
            index_mode: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "full".to_string()),
            index_state: row
                .get::<_, Option<String>>(7)?
                .unwrap_or_else(|| "not_started".to_string()),
            indexed_pages: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            key_pages: row.get::<_, Option<i32>>(9)?.unwrap_or(0),
        })
    }

    let pdfs = if let Some(fid) = folder_id {
        stmt.query_map(params![search_pattern, fid], row_to_pdf_info)
    } else {
        stmt.query_map(params![search_pattern], row_to_pdf_info)
    }
    .map_err(|e| {
        error!("执行查询失败: {}", e);
        format!("数据库查询执行失败: {}", e)
    })?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| {
        error!("解析查询结果失败: {}", e);
        format!("数据解析失败: {}", e)
    })?;

    info!("文件名搜索完成: 找到 {} 个PDF", pdfs.len());
    Ok(pdfs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn
    }

    /// 索引版本升级重建后必须能从数据库回填（否则老用户升级后搜索静默变空）
    #[test]
    fn test_refill_index_from_db() {
        let conn = mem_conn();
        conn.execute("INSERT INTO folders (id, name) VALUES (7, '回填测试组')", []).unwrap();
        conn.execute(
            "INSERT INTO pdfs (id, folder_id, filename, storage_path, status) VALUES (100, 7, 'doc.pdf', '/x/doc.pdf', 'done')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_text, ocr_status) VALUES (100, 1, '配置单北斗七星内容', 'done')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_text, ocr_status) VALUES (100, 2, '   ', 'done')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_text, ocr_status) VALUES (100, 3, NULL, 'pending')",
            [],
        ).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut ss = SearchService::open(&dir.path().join("idx")).unwrap();

        // 空索引 → 回填（空文本 / NULL 页不计）
        let n = refill_index_from_db(&conn, &mut ss).unwrap();
        assert_eq!(n, 1, "仅非空文本页应回填");
        let hits = ss.search("北斗七星", Some(7), 10).unwrap();
        assert!(!hits.is_empty(), "回填后应可搜索");
        let wrong_folder = ss.search("北斗七星", Some(8), 10).unwrap();
        assert!(wrong_folder.is_empty(), "folder 下推在回填后仍生效");

        // 非空索引 → 门控直接返回 0（不重复回填）
        let n2 = refill_index_from_db(&conn, &mut ss).unwrap();
        assert_eq!(n2, 0);
    }
}