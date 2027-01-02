use crate::db::{get_pdfs_dir, Db, get_setting, SETTING_DATA_DIR};
use crate::models::{Pdf, PdfInfo, PdfStatus, PdfType};
use crate::services::pdf_service::PdfService;
use crate::services::search_service::{PageIndexEntry, SearchService};
use chrono::Utc;
use rusqlite::params;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{Manager, State};
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use base64::{engine::general_purpose::STANDARD, Engine};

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

/// 获取文件夹的完整存储路径（向上遍历构建路径）
fn get_folder_storage_path(conn: &rusqlite::Connection, folder_id: Option<i64>) -> Option<PathBuf> {
    let mut path_parts: Vec<String> = Vec::new();
    let mut current_id = folder_id;
    let mut root_storage_path: Option<String> = None;

    // 向上遍历获取所有父文件夹名称
    while let Some(id) = current_id {
        let result: Result<(Option<i64>, String, Option<String>), _> = conn
            .query_row(
                "SELECT parent_id, name, storage_path FROM folders WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            );

        if let Ok((parent_id, name, storage_path)) = result {
            path_parts.push(name);
            // 根文件夹有 storage_path
            if storage_path.is_some() && root_storage_path.is_none() {
                root_storage_path = storage_path;
            }
            current_id = parent_id;
        } else {
            break;
        }
    }

    // 反转得到从根到当前的路径
    path_parts.reverse();

    // 组合完整路径
    if let Some(base) = root_storage_path {
        let mut full_path = PathBuf::from(base);
        for part in path_parts {
            full_path.push(&part);
        }
        debug!("Calculated folder storage path: {:?}", full_path);
        Some(full_path)
    } else {
        None
    }
}

/// 文件名查重计数：同一文件夹（含根级 NULL）内 filename 相同的数量。
/// COALESCE 双侧归一到 -1，保证「根级 vs 根级」判定为同级。
fn count_filename_duplicates(conn: &rusqlite::Connection, filename: &str, folder_id: Option<i64>) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM pdfs WHERE filename = ?1 AND COALESCE(folder_id, -1) = COALESCE(?2, -1)",
        params![filename, folder_id],
        |row| row.get(0),
    ).unwrap_or(0)
}

/// 已复制并完成元数据探测、待写入数据库的 PDF（P1-4 导入批量事务用）。
struct PreparedPdfInsert {
    folder_id: Option<i64>,
    filename: String,
    original_path: String,
    storage_path: PathBuf,
    file_size: i64,
    page_count: i32,
    pdf_type: PdfType,
}

/// 单文件添加与文件夹批量导入共用的前半段：查重、复制、一次探测。
///
/// 成功返回待入库记录；任何一步失败都会自行清理已复制文件，保持旧行为。
fn prepare_pdf_insert(
    path: &str,
    folder_id: Option<i64>,
    db: &Db,
    pdf_service: &Mutex<PdfService>,
    app_handle: &tauri::AppHandle,
) -> Result<PreparedPdfInsert, String> {
    info!("开始添加PDF文件: path={}, folder_id={:?}", path, folder_id);

    let src_path = PathBuf::from(path);
    if !src_path.exists() {
        error!("PDF文件不存在: {}", path);
        return Err(format!("文件不存在: {}", path));
    }
    debug!("源文件存在: {:?}", src_path);

    // 检查文件扩展名
    let extension = src_path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if extension != "pdf" {
        warn!("文件扩展名不是PDF: {}", extension);
        return Err(format!("不支持的文件类型: {}", extension));
    }

    let filename = src_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown.pdf".to_string());
    debug!("提取文件名: {}", filename);

    // 检查是否已存在相同文件
    let conn_check = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;
    let existing_path: i64 = conn_check.query_row(
        "SELECT COUNT(*) FROM pdfs WHERE original_path = ?1",
        params![path],
        |row| row.get(0),
    ).unwrap_or(0);

    // 文件名查重：同一文件夹（含根级 NULL）内 filename 相同即算重名。
    // 范围口径（用户确认）：不同文件夹允许同名，仅目标文件夹内禁止。
    let existing_name = count_filename_duplicates(&conn_check, &filename, folder_id);
    drop(conn_check);

    if existing_path > 0 {
        warn!("PDF文件已存在: {}", path);
        return Err("该PDF文件已添加过".to_string());
    }

    if existing_name > 0 {
        warn!("文件名已存在（同文件夹）: {} (folder_id={:?})", filename, folder_id);
        return Err(format!("文件名已存在: {}", filename));
    }

    // 获取存储路径：优先使用文件夹的 storage_path，否则使用用户配置的数据目录
    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    // 持锁期间只读取数据库值；get_pdfs_dir() 内部会再次 lock(Db)（非可重入 std::sync::Mutex），
    // 若在持锁时求值会造成同线程二次加锁自死锁，导致后续所有 IPC 永久挂起（P0-6）
    let folder_path = get_folder_storage_path(&conn, folder_id);
    let data_dir_setting = get_setting(&conn, SETTING_DATA_DIR).map(|p| PathBuf::from(p).join("pdfs"));
    drop(conn);

    let storage_dir = if let Some(folder_path) = folder_path {
        debug!("使用文件夹存储路径: {:?}", folder_path);
        folder_path
    } else if let Some(data_dir) = data_dir_setting {
        debug!("使用数据目录存储路径: {:?}", data_dir);
        data_dir
    } else {
        // 锁已释放，此时回调 app_handle 取默认数据目录是安全的
        let data_dir = get_pdfs_dir(&app_handle);
        debug!("使用数据目录存储路径: {:?}", data_dir);
        data_dir
    };

    // 确保存储目录存在
    if !storage_dir.exists() {
        match std::fs::create_dir_all(&storage_dir) {
            Ok(_) => info!("创建存储目录: {:?}", storage_dir),
            Err(e) => {
                error!("创建存储目录失败: {:?}", e);
                return Err(format!("无法创建存储目录: {}", e));
            }
        }
    }

    // 使用原始文件名，如果存在同名文件则添加后缀
    let mut storage_path = storage_dir.join(&filename);
    if storage_path.exists() {
        // 同名文件已存在，添加 UUID 后缀
        let stem = src_path.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let new_filename = format!("{}_{}.pdf", stem, Uuid::new_v4().simple());
        storage_path = storage_dir.join(&new_filename);
        warn!("同名文件已存在，使用新文件名: {:?}", storage_path);
    }
    debug!("存储路径: {:?}", storage_path);

    // 复制文件
    let file_size = match std::fs::metadata(&src_path) {
        Ok(meta) => meta.len() as i64,
        Err(e) => {
            warn!("无法获取文件大小: {}", e);
            0
        }
    };
    debug!("文件大小: {} bytes", file_size);

    match std::fs::copy(&src_path, &storage_path) {
        Ok(_) => info!("文件复制成功: {:?}", storage_path),
        Err(e) => {
            error!("复制文件失败: {} -> {:?}, 错误: {}", path, storage_path, e);
            return Err(format!("复制文件失败: {}", e));
        }
    }

    // 获取PDF服务锁
    let pdf_svc = match pdf_service.lock() {
        Ok(svc) => svc,
        Err(e) => {
            error!("获取PDF服务锁失败: {}", e);
            // 尝试删除已复制的文件
            let _ = std::fs::remove_file(&storage_path);
            return Err(format!("PDF服务锁定失败: {}", e));
        }
    };

    // P1-4：一次 pdfium 打开同时取页数与 PDF 类型，替换原先
    // lopdf get_metadata + pdfium detect_type 两次打开同一文件。
    let (metadata, pdf_type) = match pdf_svc.probe_document(&storage_path) {
        Ok((meta, t)) => {
            debug!(
                "PDF探测结果: pages={}, size={}, type={:?}",
                meta.page_count, meta.file_size, t
            );
            (meta, t)
        }
        Err(e) => {
            error!("探测PDF元数据失败: {:?}, 错误: {}", storage_path, e);
            drop(pdf_svc);
            let _ = std::fs::remove_file(&storage_path);
            return Err(format!("无法读取PDF元数据: {}", e));
        }
    };
    drop(pdf_svc);

    Ok(PreparedPdfInsert {
        folder_id,
        filename,
        original_path: path.to_string(),
        storage_path,
        file_size,
        page_count: metadata.page_count,
        pdf_type,
    })
}

/// 将已探测记录写入 pdfs 表（调用方持锁并可处于事务中）。
fn insert_prepared_pdf(
    conn: &rusqlite::Connection,
    item: &PreparedPdfInsert,
    now: &str,
) -> Result<i64, String> {
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO pdfs (folder_id, filename, original_path, storage_path, file_size, page_count, pdf_type, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .map_err(|e| format!("准备PDF插入语句失败: {}", e))?;
    let storage_path_str = item.storage_path.to_string_lossy().to_string();
    stmt.execute(params![
        item.folder_id,
        &item.filename,
        &item.original_path,
        &storage_path_str,
        item.file_size,
        item.page_count,
        item.pdf_type.to_string(),
        "pending",
        now,
        now
    ])
    .map_err(|e| format!("数据库插入失败: {}", e))?;
    Ok(conn.last_insert_rowid())
}

/// 添加单个 PDF 的内部实现。
///
/// 单文件命令与「导入文件夹」批量导入共用同一套准备逻辑，
/// 保证查重、复制、元数据探测与入库行为完全一致。
pub(crate) fn add_pdf_impl(
    path: String,
    folder_id: Option<i64>,
    db: &Db,
    pdf_service: &Mutex<PdfService>,
    app_handle: &tauri::AppHandle,
) -> Result<PdfInfo, String> {
    let prepared = prepare_pdf_insert(&path, folder_id, db, pdf_service, app_handle)?;

    let conn = match db.lock() {
        Ok(c) => c,
        Err(e) => {
            error!("获取数据库锁失败: {}", e);
            let _ = std::fs::remove_file(&prepared.storage_path);
            return Err(format!("数据库锁定失败: {}", e));
        }
    };
    let now = Utc::now().to_rfc3339();
    let id = match insert_prepared_pdf(&conn, &prepared, &now) {
        Ok(id) => id,
        Err(e) => {
            error!("插入PDF记录失败: {}", e);
            drop(conn);
            let _ = std::fs::remove_file(&prepared.storage_path);
            return Err(e);
        }
    };
    drop(conn);

    info!(
        "PDF添加成功: id={}, filename={}, pages={}, type={:?}",
        id, prepared.filename, prepared.page_count, prepared.pdf_type
    );

    Ok(PdfInfo {
        id,
        folder_id: prepared.folder_id,
        filename: prepared.filename,
        page_count: prepared.page_count,
        pdf_type: prepared.pdf_type,
        status: PdfStatus::Pending,
        progress: Some(0.0),
        index_mode: "full".to_string(),
        index_state: "not_started".to_string(),
        indexed_pages: 0,
        key_pages: 0,
    })
}

/// P1-4：文件夹批量导入专用。
///
/// 先逐文件查重/复制/探测（失败互不影响），再把全部待入库记录放入
/// 单个事务；每条记录使用独立 SAVEPOINT，单条 SQL 失败只回滚该条，
/// 不会整体回滚成功项。提交失败时统一回滚并清理已复制文件。
/// 返回值与 `items` 一一对应，第一项为源文件路径（便于调用方归类失败）。
pub(crate) fn add_pdfs_batch_impl<F: FnMut(usize)>(
    items: &[(String, Option<i64>)],
    db: &Db,
    pdf_service: &Mutex<PdfService>,
    app_handle: &tauri::AppHandle,
    mut on_start: F,
) -> Vec<(String, Result<i64, String>)> {
    let mut outcomes: Vec<(String, Result<i64, String>)> = Vec::with_capacity(items.len());
    let mut prepared: Vec<(usize, PreparedPdfInsert)> = Vec::new();

    for (idx, (path, folder_id)) in items.iter().enumerate() {
        on_start(idx);
        let outcome_idx = outcomes.len();
        match prepare_pdf_insert(path, *folder_id, db, pdf_service, app_handle) {
            Ok(item) => {
                outcomes.push((path.clone(), Err("批量导入待写入".to_string())));
                prepared.push((outcome_idx, item));
            }
            Err(e) => outcomes.push((path.clone(), Err(e))),
        }
    }

    if prepared.is_empty() {
        return outcomes;
    }

    let cleanup_prepared = |prepared: &[(usize, PreparedPdfInsert)]| {
        for (_, item) in prepared {
            let _ = std::fs::remove_file(&item.storage_path);
        }
    };

    let conn = match db.lock() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("数据库锁定失败: {}", e);
            for (outcome_idx, _) in &prepared {
                outcomes[*outcome_idx].1 = Err(msg.clone());
            }
            cleanup_prepared(&prepared);
            return outcomes;
        }
    };
    let tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(e) => {
            let msg = format!("开启批量导入事务失败: {}", e);
            for (outcome_idx, _) in &prepared {
                outcomes[*outcome_idx].1 = Err(msg.clone());
            }
            cleanup_prepared(&prepared);
            return outcomes;
        }
    };

    let now = Utc::now().to_rfc3339();
    for (outcome_idx, item) in &prepared {
        if let Err(e) = tx.execute_batch("SAVEPOINT pdf_import_item") {
            outcomes[*outcome_idx].1 = Err(format!("创建导入保存点失败: {}", e));
            let _ = std::fs::remove_file(&item.storage_path);
            continue;
        }
        match insert_prepared_pdf(&tx, item, &now) {
            Ok(id) => {
                if let Err(e) = tx.execute_batch("RELEASE SAVEPOINT pdf_import_item") {
                    warn!("释放导入保存点失败: {}", e);
                }
                outcomes[*outcome_idx].1 = Ok(id);
            }
            Err(e) => {
                let _ = tx.execute_batch(
                    "ROLLBACK TO SAVEPOINT pdf_import_item; RELEASE SAVEPOINT pdf_import_item",
                );
                let _ = std::fs::remove_file(&item.storage_path);
                outcomes[*outcome_idx].1 = Err(e);
            }
        }
    }

    if let Err(e) = tx.commit() {
        let msg = format!("批量提交导入事务失败: {}", e);
        for (outcome_idx, _) in &prepared {
            if outcomes[*outcome_idx].1.is_ok() {
                outcomes[*outcome_idx].1 = Err(msg.clone());
            }
        }
        cleanup_prepared(&prepared);
    }
    drop(conn);
    outcomes
}

/// 添加 PDF 文件
#[tauri::command]
pub fn add_pdf(
    path: String,
    folder_id: Option<i64>,
    db: State<'_, Db>,
    pdf_service: State<'_, Mutex<PdfService>>,
    app_handle: tauri::AppHandle,
) -> Result<PdfInfo, String> {
    add_pdf_impl(path, folder_id, db.inner(), pdf_service.inner(), &app_handle)
}

/// 获取 PDF 列表
#[tauri::command]
pub fn get_pdf_list(
    folder_id: Option<i64>,
    db: State<'_, Db>,
) -> Result<Vec<PdfInfo>, String> {
    info!("开始获取PDF列表, folder_id={:?}", folder_id);

    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    let sql = match folder_id {
        Some(_) => "SELECT id, folder_id, filename, page_count, pdf_type, status, index_mode, index_state, indexed_pages, key_pages FROM pdfs WHERE folder_id = ?1 ORDER BY created_at DESC",
        None => "SELECT id, folder_id, filename, page_count, pdf_type, status, index_mode, index_state, indexed_pages, key_pages FROM pdfs ORDER BY created_at DESC",
    };

    let mut stmt = conn.prepare(sql).map_err(|e| {
        error!("准备SQL语句失败: {}", e);
        format!("数据库查询准备失败: {}", e)
    })?;

    let pdfs = if let Some(fid) = folder_id {
        stmt.query_map(params![fid], row_to_pdf_info)
    } else {
        stmt.query_map([], row_to_pdf_info)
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

    info!("成功获取 {} 个PDF文件", pdfs.len());
    Ok(pdfs)
}

/// 删除 PDF
#[tauri::command]
pub fn delete_pdf(
    pdf_id: i64,
    db: State<'_, Db>,
    search_service: State<'_, Mutex<SearchService>>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    info!("开始删除PDF: pdf_id={}", pdf_id);

    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    // 获取存储路径
    let storage_path: String = conn
        .query_row(
            "SELECT storage_path FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| row.get(0),
        )
        .map_err(|e| {
            error!("PDF不存在 (id={}): {}", pdf_id, e);
            format!("PDF不存在: {}", e)
        })?;

    debug!("PDF存储路径: {}", storage_path);

    // 获取文件名用于日志
    let filename: String = conn
        .query_row("SELECT filename FROM pdfs WHERE id = ?1", params![pdf_id], |row| row.get(0))
        .unwrap_or_else(|_| "unknown".to_string());

    // 删除数据库记录。连接未开启 PRAGMA foreign_keys，不能指望 ON DELETE CASCADE：
    // 显式在单事务内清理全部子表（页面/队列/结构/分块/分析作业/作业页），再删主表；
    // 任一步失败整体回滚，避免留下半删状态或孤儿行。
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启删除事务失败: {}", e))?;
    let deleted = (|| -> Result<usize, rusqlite::Error> {
        tx.execute("DELETE FROM doc_chunks WHERE pdf_id = ?1", params![pdf_id])?;
        tx.execute("DELETE FROM doc_nodes WHERE pdf_id = ?1", params![pdf_id])?;
        tx.execute(
            "DELETE FROM analysis_job_pages
             WHERE job_id IN (SELECT id FROM analysis_jobs WHERE pdf_id = ?1)",
            params![pdf_id],
        )?;
        tx.execute("DELETE FROM analysis_jobs WHERE pdf_id = ?1", params![pdf_id])?;
        // P2-2：同步清理视觉信号缓存，避免删 PDF 后留缓存行。
        tx.execute("DELETE FROM pdf_visual_cache WHERE pdf_id = ?1", params![pdf_id])?;
        tx.execute("DELETE FROM pdf_pages WHERE pdf_id = ?1", params![pdf_id])?;
        // 同步清理持久化 OCR 队列（避免重启恢复出已删除的 PDF）
        tx.execute("DELETE FROM ocr_queue WHERE pdf_id = ?1", params![pdf_id])?;
        // 同步清理已忽略水印记录，避免删 PDF 后留孤儿行或被重新导入的同 id 复用
        tx.execute("DELETE FROM ignored_watermarks WHERE pdf_id = ?1", params![pdf_id])?;
        tx.execute("DELETE FROM pdfs WHERE id = ?1", params![pdf_id])
    })();
    match deleted {
        Ok(rows) => {
            tx.commit()
                .map_err(|e| format!("提交删除事务失败: {}", e))?;
            debug!("删除了 {} 条PDF记录及其关联数据", rows);
        }
        Err(e) => {
            error!("删除PDF记录失败 (id={}): {}", pdf_id, e);
            return Err(format!("数据库删除失败: {}", e));
        }
    }

    drop(conn);

    // 删除搜索索引
    {
        let mut ss = search_service.lock().map_err(|e| {
            error!("获取搜索服务锁失败: {}", e);
            format!("搜索服务锁定失败: {}", e)
        })?;
        if let Err(e) = ss.delete_pdf(pdf_id as u64) {
            warn!("删除搜索索引失败 (pdf_id={}): {}", pdf_id, e);
        } else {
            debug!("搜索索引删除成功: pdf_id={}", pdf_id);
        }
    }

    // 删除存储文件
    let path = PathBuf::from(&storage_path);
    if path.exists() {
        match std::fs::remove_file(&path) {
            Ok(_) => debug!("删除PDF文件: {:?}", path),
            Err(e) => warn!("删除PDF文件失败: {:?}, 错误: {}", path, e),
        }
    } else {
        warn!("PDF文件不存在: {:?}", path);
    }

    // 删除缩略图目录
    let thumbnails_dir = get_pdfs_dir(&app_handle).parent().unwrap().join("thumbnails").join(pdf_id.to_string());
    if thumbnails_dir.exists() {
        match std::fs::remove_dir_all(&thumbnails_dir) {
            Ok(_) => debug!("删除缩略图目录: {:?}", thumbnails_dir),
            Err(e) => warn!("删除缩略图目录失败: {:?}, 错误: {}", thumbnails_dir, e),
        }
    }

    info!("PDF删除成功: id={}, filename={}", pdf_id, filename);
    Ok(())
}

/// 批量移动结果
#[derive(Debug, Clone, serde::Serialize)]
pub struct MoveReport {
    /// 成功移动的 pdf_id
    pub moved: Vec<i64>,
    /// 被跳过的 (pdf_id, 原因)
    pub skipped: Vec<(i64, String)>,
}

/// 批量移动 PDF 到目标文件夹
///
/// 移动 = 更新 folder_id + 物理迁移存储文件 + **重建该 PDF 的搜索索引条目**
/// （索引含 folder_id 字段，不重建会导致按文件夹搜索结果错误）。
///
/// 锁纪律（防 P0-6 自死锁）：持 Db 锁期间只做 SQL 读，读完立即 drop，
/// 文件操作与索引重建都在锁外进行；`get_folder_storage_path` 只读传入的 conn。
#[tauri::command]
pub async fn move_pdfs(
    pdf_ids: Vec<i64>,
    target_folder_id: Option<i64>,
    app_handle: tauri::AppHandle,
) -> Result<MoveReport, String> {
    info!("批量移动PDF: ids={:?}, target_folder={:?}", pdf_ids, target_folder_id);

    if pdf_ids.is_empty() {
        return Ok(MoveReport { moved: Vec::new(), skipped: Vec::new() });
    }

    // 去重（保持原顺序），避免同一 pdf 在一次批量移动中被重复处理
    let mut seen = std::collections::HashSet::new();
    let pdf_ids: Vec<i64> = pdf_ids.into_iter().filter(|id| seen.insert(*id)).collect();

    // 文件搬迁与 Tantivy 批量重建不是瞬时操作，放入阻塞线程池避免冻结 IPC/UI
    tauri::async_runtime::spawn_blocking(move || {
        move_pdfs_blocking(&app_handle, &pdf_ids, target_folder_id)
    })
    .await
    .map_err(|e| format!("移动任务执行失败: {}", e))?
}

fn move_pdfs_blocking(
    app_handle: &tauri::AppHandle,
    pdf_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<MoveReport, String> {
    let db = app_handle.state::<Db>();
    let search_service = app_handle.state::<Mutex<SearchService>>();

    // ① 一次性读出目标文件夹路径与所有 pdf 行，读完立即放锁
    let mut skipped_busy: Vec<(i64, String)> = Vec::new();
    let (target_dir, pdf_rows, skipped_busy) = {
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;

        // 目标文件夹不存在 → 直接报错（整个操作无副作用）
        if let Some(fid) = target_folder_id {
            let exists: i64 = conn
                .query_row("SELECT COUNT(*) FROM folders WHERE id = ?1", params![fid], |r| r.get(0))
                .unwrap_or(0);
            if exists == 0 {
                return Err(format!("目标文件夹不存在: {}", fid));
            }
        }

        let target_dir = match get_folder_storage_path(&conn, target_folder_id) {
            Some(p) => p,
            None => {
                // 根级（folder_id=None）或根文件夹缺 storage_path → 回退用户配置数据目录（与 add_pdf 一致）
                match get_setting(&conn, SETTING_DATA_DIR) {
                    Some(p) => PathBuf::from(p).join("pdfs"),
                    None => return Err("无法计算目标文件夹存储路径（根文件夹缺少 storage_path）".to_string()),
                }
            }
        };

        let mut rows = Vec::new();
        for pid in pdf_ids {
            let row: Option<(i64, Option<i64>, String, String, bool)> = conn
                .query_row(
                    "SELECT p.id, p.folder_id, p.filename, p.storage_path,
                            EXISTS(SELECT 1 FROM ocr_queue q WHERE q.pdf_id = p.id) OR p.status = 'processing'
                     FROM pdfs p WHERE p.id = ?1",
                    params![pid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, i64>(4)? != 0)),
                )
                .ok();
            match row {
                Some((id, folder_id, filename, storage_path, busy)) => {
                    if busy {
                        // 正在 OCR 或排队中：移动会让正在执行的任务读不到文件
                        warn!("移动跳过：PDF 正在 OCR 或排队中 (pdf_id={})", id);
                        skipped_busy.push((id, "OCR 处理中/排队中，请稍后再试".to_string()));
                    } else {
                        rows.push((id, folder_id, filename, storage_path));
                    }
                }
                None => warn!("PDF不存在，跳过移动: pdf_id={}", pid),
            }
        }
        (target_dir, rows, skipped_busy)
    }; // ← conn 锁在此释放

    let mut report = MoveReport { moved: Vec::new(), skipped: skipped_busy };
    // 实际变更了 folder_id 的 PDF：循环结束后统一批量重建一次搜索索引
    let mut reindex_ids: Vec<i64> = Vec::new();

    if !target_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&target_dir) {
            return Err(format!("无法创建目标目录 {:?}: {}", target_dir, e));
        }
    }

    // ② 锁外做文件迁移 + DB 更新（每个 pdf 一个短事务式小锁）
    for (pdf_id, old_folder_id, filename, storage_path) in pdf_rows {
        // 已在目标文件夹 → 无需移动
        if old_folder_id == target_folder_id {
            report.moved.push(pdf_id);
            continue;
        }

        let src = PathBuf::from(&storage_path);
        let dst = target_dir.join(&filename);

        // 目标同名冲突 → 跳过（与 add_pdf 重名口径一致）
        if dst.exists() && src != dst {
            warn!("移动跳过：目标已存在同名文件 {:?} (pdf_id={})", filename, pdf_id);
            report.skipped.push((pdf_id, format!("文件名已存在: {}", filename)));
            continue;
        }

        if src.exists() && src != dst {
            // 跨盘 rename 会失败，回退 copy + delete
            if let Err(e) = std::fs::rename(&src, &dst) {
                debug!("rename 失败，回退 copy+delete: {} -> {:?}, {}", storage_path, dst, e);
                match std::fs::copy(&src, &dst) {
                    Ok(_) => {
                        if let Err(e2) = std::fs::remove_file(&src) {
                            // 复制成功但原文件删不掉：目标已就位，保留目标，仅告警
                            warn!("删除源文件失败（目标已复制成功）: {:?}, {}", src, e2);
                        }
                    }
                    Err(e2) => {
                        warn!("移动跳过：复制失败 {:?}, {}", dst, e2);
                        report.skipped.push((pdf_id, format!("移动文件失败: {}", e2)));
                        continue;
                    }
                }
            }
        }

        // 更新 DB（失败则回滚文件位置，避免文件已迁移而记录未更新）
        {
            let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
            if let Err(e) = conn.execute(
                "UPDATE pdfs SET folder_id = ?1, storage_path = ?2, updated_at = datetime('now') WHERE id = ?3",
                params![target_folder_id, dst.to_string_lossy().to_string(), pdf_id],
            ) {
                warn!("更新PDF记录失败 (pdf_id={}): {}", pdf_id, e);
                drop(conn);
                // 回滚：把文件移回原位
                if dst.exists() && !src.exists() {
                    if let Err(re) = std::fs::rename(&dst, &src) {
                        let _ = std::fs::copy(&dst, &src);
                        let _ = std::fs::remove_file(&dst);
                        warn!("回滚移动失败: {:?} -> {:?}, {}", dst, src, re);
                    }
                }
                report.skipped.push((pdf_id, format!("更新记录失败: {}", e)));
                continue;
            }
        }

        // 记入待重建列表，循环结束后一次性重建（folder_id 变了，索引必须更新）
        reindex_ids.push(pdf_id);

        report.moved.push(pdf_id);
        info!("PDF移动成功: pdf_id={}, -> {:?}", pdf_id, target_dir);
    }

    // ③ 批量重建已移动 PDF 的搜索索引：单 writer + 单 commit + 单 reload
    // 旧实现每个 PDF 都 delete_pdf + index_pages 两次 commit/reload，批量移动 N 份放大 2N 次。
    if !reindex_ids.is_empty() {
        let entries: Vec<PageIndexEntry> = {
            let conn = db.lock().map_err(|e| format!("数据库锁定失败: {}", e))?;
            let mut collected = Vec::new();
            match conn.prepare(
                "SELECT pp.id, pp.pdf_id, pdfs.folder_id, pp.page_number, pdfs.filename, pp.ocr_text
                 FROM pdf_pages pp JOIN pdfs ON pdfs.id = pp.pdf_id
                 WHERE pp.pdf_id = ?1 AND pp.ocr_text IS NOT NULL AND TRIM(pp.ocr_text) <> ''",
            ) {
                Ok(mut stmt) => {
                    for id in &reindex_ids {
                        match stmt.query_map(params![id], |row| {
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
                            Err(e) => warn!("读取移动后索引回填页失败 (pdf_id={}): {}", id, e),
                        }
                    }
                }
                Err(e) => warn!("准备批量索引回填查询失败: {}", e),
            }
            collected
        }; // conn / stmt 在此释放（先放 Db 锁，再取搜索锁，防锁序交叉）

        let delete_ids: Vec<u64> = reindex_ids.iter().map(|id| *id as u64).collect();
        match search_service.lock() {
            Ok(mut ss) => {
                if let Err(e) = ss.reindex_pdfs(&delete_ids, &entries) {
                    warn!("移动后批量重建索引失败 (pdf_ids={:?}): {}", reindex_ids, e);
                }
            }
            Err(e) => warn!("获取搜索服务锁失败: {}", e),
        }
    }

    info!("批量移动完成: moved={}, skipped={}", report.moved.len(), report.skipped.len());
    Ok(report)
}

/// 获取 PDF 详情
#[tauri::command]
pub fn get_pdf_detail(pdf_id: i64, db: State<'_, Db>) -> Result<Pdf, String> {
    debug!("开始获取PDF详情: pdf_id={}", pdf_id);

    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    let pdf = conn
        .query_row(
            "SELECT id, folder_id, filename, original_path, storage_path, file_size, page_count, pdf_type, status, error_message, created_at, updated_at FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| {
                let status_str: String = row.get(8)?;
                let pdf_type_str: String = row.get(7)?;
                Ok(Pdf {
                    id: row.get(0)?,
                    folder_id: row.get(1)?,
                    filename: row.get(2)?,
                    original_path: row.get(3)?,
                    storage_path: row.get(4)?,
                    file_size: row.get(5)?,
                    page_count: row.get(6)?,
                    pdf_type: pdf_type_str.parse().unwrap_or(PdfType::Scanned),
                    status: status_str.parse().unwrap_or(PdfStatus::Pending),
                    error_message: row.get(9)?,
                    created_at: row.get(10)?,
                    updated_at: row.get(11)?,
                })
            },
        )
        .map_err(|e| {
            error!("PDF不存在 (id={}): {}", pdf_id, e);
            format!("PDF不存在: {}", e)
        })?;

    debug!("PDF详情获取成功: filename={}, pages={}, status={:?}", pdf.filename, pdf.page_count, pdf.status);
    Ok(pdf)
}

/// 渲染 PDF 页面为图像（返回 data URL）。
///
/// - `max_dimension`: 可选，限制页面最长边像素（默认 2000，范围 512~3072），
///   前端按视口宽度 × DPR 请求可避免固定大图带来的内存与编码浪费；
/// - `format`: 可选，`png`（默认，文字清晰）或 `jpeg`（体积更小）；
/// - 重活放入 `spawn_blocking`，不阻塞 Tauri 主线程；pdfium 仍只经 PdfService 唯一 worker。
#[tauri::command]
pub async fn render_pdf_page(
    pdf_id: i64,
    page_num: u32,
    max_dimension: Option<u32>,
    format: Option<String>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let requested_dimension = max_dimension.unwrap_or(2000).clamp(512, 3072);
    let image_format = match format.as_deref().unwrap_or("png").to_ascii_lowercase().as_str() {
        "png" => image::ImageFormat::Png,
        "jpeg" | "jpg" => image::ImageFormat::Jpeg,
        other => return Err(format!("不支持的预览格式: {}（支持 png / jpeg）", other)),
    };

    tauri::async_runtime::spawn_blocking(move || {
        render_pdf_page_blocking(pdf_id, page_num, requested_dimension, image_format, &app_handle)
    })
    .await
    .map_err(|e| format!("渲染任务执行失败: {}", e))?
}

fn render_pdf_page_blocking(
    pdf_id: i64,
    page_num: u32,
    max_dimension: u32,
    image_format: image::ImageFormat,
    app_handle: &tauri::AppHandle,
) -> Result<String, String> {
    debug!(
        "渲染PDF页面: pdf_id={}, page={}, max_dimension={}, format={:?}",
        pdf_id, page_num, max_dimension, image_format
    );

    // 获取 PDF 存储路径
    let storage_path: String = {
        let db = app_handle.state::<Db>();
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;

        conn.query_row(
            "SELECT storage_path FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| row.get(0),
        )
        .map_err(|e| {
            error!("PDF不存在 (id={}): {}", pdf_id, e);
            format!("PDF不存在: {}", e)
        })?
    };

    // 获取 PDF 服务锁（唯一 pdfium worker 线程仍负责实际渲染）
    let pdf_service = app_handle.state::<Mutex<PdfService>>();
    let pdf_svc = pdf_service.lock().map_err(|e| {
        error!("获取PDF服务锁失败: {}", e);
        format!("PDF服务锁定失败: {}", e)
    })?;

    // 渲染页面
    let image = pdf_svc
        .render_page_with_limit(std::path::Path::new(&storage_path), page_num, max_dimension)
        .map_err(|e| {
            error!("渲染PDF页面失败: pdf_id={}, page={}, 错误: {}", pdf_id, page_num, e);
            format!("渲染页面失败: {}", e)
        })?;

    drop(pdf_svc);

    // JPEG 编码不支持 RGBA，先转 RGB8；PNG 保留原样。
    let image = if image_format == image::ImageFormat::Jpeg {
        image::DynamicImage::ImageRgb8(image.to_rgb8())
    } else {
        image
    };

    let mut buffer = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut buffer), image_format)
        .map_err(|e| {
            error!("编码图像失败: {}", e);
            format!("编码图像失败: {}", e)
        })?;

    let mime = if image_format == image::ImageFormat::Jpeg {
        "image/jpeg"
    } else {
        "image/png"
    };
    let base64_str = STANDARD.encode(&buffer);
    info!(
        "PDF页面渲染成功: pdf_id={}, page={}, max_dimension={}, bytes={}",
        pdf_id,
        page_num,
        max_dimension,
        buffer.len()
    );

    Ok(format!("data:{};base64,{}", mime, base64_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn
    }

    fn insert_pdf(conn: &rusqlite::Connection, id: i64, folder_id: Option<i64>, filename: &str) {
        conn.execute(
            "INSERT INTO pdfs (id, folder_id, filename, storage_path, status) VALUES (?1, ?2, ?3, ?4, 'pending')",
            params![id, folder_id, filename, format!("/x/{}", filename)],
        ).unwrap();
    }

    /// 重名判定口径：同文件夹同名 → 命中；不同文件夹同名 → 不命中；根级(NULL)互为同级
    #[test]
    fn test_count_filename_duplicates_scope() {
        let conn = mem_conn();
        conn.execute("INSERT INTO folders (id, name) VALUES (1, 'A')", []).unwrap();
        conn.execute("INSERT INTO folders (id, name) VALUES (2, 'B')", []).unwrap();

        insert_pdf(&conn, 1, Some(1), "合同.pdf");
        insert_pdf(&conn, 2, Some(1), "合同.pdf"); // 同文件夹同名
        insert_pdf(&conn, 3, Some(2), "合同.pdf"); // 不同文件夹同名
        insert_pdf(&conn, 4, None, "报告.pdf");    // 根级
        insert_pdf(&conn, 5, None, "报告.pdf");    // 根级同名

        // 文件夹 1 内应命中 2 条（含自身，语义为「已存在 N 条同名」）
        assert_eq!(count_filename_duplicates(&conn, "合同.pdf", Some(1)), 2);
        // 文件夹 2 内只有 1 条
        assert_eq!(count_filename_duplicates(&conn, "合同.pdf", Some(2)), 1);
        // 文件夹 1 内不存在「报告.pdf」（根级不同级）
        assert_eq!(count_filename_duplicates(&conn, "报告.pdf", Some(1)), 0);
        // 根级互相判定为同级
        assert_eq!(count_filename_duplicates(&conn, "报告.pdf", None), 2);
        // 不存在的文件名
        assert_eq!(count_filename_duplicates(&conn, "不存在.pdf", None), 0);
    }
}