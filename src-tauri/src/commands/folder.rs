use crate::db::{Db, get_pdfs_dir, get_setting, SETTING_DATA_DIR, default_data_dir};
use crate::models::Folder;
use crate::services::recycle_bin::recycle_path;
use crate::services::search_service::SearchService;
use chrono::Utc;
use rusqlite::params;
use tauri::State;
use tracing::{debug, error, info, warn};
use std::collections::{HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use walkdir::WalkDir;

/// 文件夹名必须是单个普通路径段，禁止路径分隔符、`.`、`..`、盘符等。
fn is_safe_folder_name(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// 计算文件夹自身的完整物理路径及其存储根目录。
///
/// 口径与 `commands/pdf.rs::get_folder_storage_path` /
/// `commands/import.rs::folder_fs_path` 保持一致：
/// 向上遍历取最近一个非空 `storage_path` 作为根目录，
/// 再依次拼接从根到该文件夹的各级名称（包含文件夹自身名称）。
///
/// 返回 `None`：缺少存储根目录，或路径中出现不安全的文件夹名（如 `..` / 含分隔符）。
fn resolve_folder_physical_path(
    conn: &rusqlite::Connection,
    folder_id: i64,
) -> Option<(PathBuf, PathBuf)> {
    let mut path_parts: Vec<String> = Vec::new();
    let mut current_id = Some(folder_id);
    let mut root_storage_path: Option<String> = None;

    // 向上遍历收集各级文件夹名称，并记录最近一个非空 storage_path
    while let Some(id) = current_id {
        let result: Result<(Option<i64>, String, Option<String>), _> = conn.query_row(
            "SELECT parent_id, name, storage_path FROM folders WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        );

        match result {
            Ok((parent_id, name, storage_path)) => {
                if root_storage_path.is_none() {
                    if let Some(sp) = storage_path.filter(|s| !s.trim().is_empty()) {
                        root_storage_path = Some(sp);
                    }
                }
                path_parts.push(name);
                current_id = parent_id;
            }
            Err(_) => break,
        }
    }

    let base = PathBuf::from(root_storage_path?);
    path_parts.reverse();

    let mut full_path = base.clone();
    for part in &path_parts {
        if !is_safe_folder_name(part) {
            warn!(
                "文件夹路径包含非法名称，拒绝定位物理目录: folder_id={}, part={:?}",
                folder_id, part
            );
            return None;
        }
        full_path.push(part);
    }

    debug!(
        "文件夹物理路径: folder_id={}, path={:?}, base={:?}",
        folder_id, full_path, base
    );
    Some((full_path, base))
}

/// 获取所有文件夹
#[tauri::command]
pub fn get_folders(db: State<'_, Db>) -> Result<Vec<Folder>, String> {
    info!("开始获取所有文件夹列表");
    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    let mut stmt = conn
        .prepare(
            "SELECT id, name, parent_id, storage_path, created_at, updated_at FROM folders ORDER BY name",
        )
        .map_err(|e| {
            error!("准备SQL语句失败: {}", e);
            format!("数据库查询准备失败: {}", e)
        })?;

    let folders = stmt
        .query_map([], |row| {
            Ok(Folder {
                id: row.get(0)?,
                name: row.get(1)?,
                parent_id: row.get(2)?,
                storage_path: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .map_err(|e| {
            error!("执行查询失败: {}", e);
            format!("数据库查询执行失败: {}", e)
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            error!("解析查询结果失败: {}", e);
            format!("数据解析失败: {}", e)
        })?;

    info!("成功获取 {} 个文件夹", folders.len());
    Ok(folders)
}

/// 创建文件夹
#[tauri::command]
pub fn create_folder(
    db: State<'_, Db>,
    name: String,
    parent_id: Option<i64>,
    storage_path: Option<String>,
    app_handle: tauri::AppHandle,
) -> Result<Folder, String> {
    info!("开始创建文件夹: name={}, parent_id={:?}, storage_path={:?}", name, parent_id, storage_path);

    if name.trim().is_empty() {
        warn!("文件夹名称为空");
        return Err("文件夹名称不能为空".to_string());
    }
    if !is_safe_folder_name(&name) {
        warn!("文件夹名称不合法: {:?}", name);
        return Err("文件夹名称包含非法字符".to_string());
    }

    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;
    let now = Utc::now().to_rfc3339();

    // 检查同名文件夹是否存在
    let existing: i64 = conn.query_row(
        "SELECT COUNT(*) FROM folders WHERE name = ?1 AND COALESCE(parent_id, 0) = COALESCE(?2, 0)",
        params![name, parent_id],
        |row| row.get(0),
    ).unwrap_or(0);

    if existing > 0 {
        warn!("同名文件夹已存在: name={}, parent_id={:?}", name, parent_id);
        return Err("同名文件夹已存在".to_string());
    }

    // 获取数据目录作为默认存储路径
    let default_pdfs_dir = get_setting(&conn, SETTING_DATA_DIR)
        .map(|p| PathBuf::from(p).join("pdfs"))
        .unwrap_or_else(|| default_data_dir(&app_handle).join("pdfs"));

    // 获取父文件夹的 storage_path
    let parent_storage_path: Option<String> = if let Some(pid) = parent_id {
        conn.query_row(
            "SELECT storage_path FROM folders WHERE id = ?1",
            params![pid],
            |row| row.get(0),
        ).ok().flatten()
    } else {
        // 对于根目录，使用用户指定的路径或默认的 pdfs 目录
        storage_path.clone().or_else(|| Some(default_pdfs_dir.to_string_lossy().to_string()))
    };

    debug!("父文件夹存储路径: {:?}", parent_storage_path);

    // 计算新文件夹的物理路径：父级物理路径（根级为存储根目录）+ 自身名称
    let parent_physical_path: Option<PathBuf> = if let Some(pid) = parent_id {
        resolve_folder_physical_path(&conn, pid).map(|(path, _base)| path)
    } else {
        parent_storage_path.as_deref().map(PathBuf::from)
    };
    let physical_path = parent_physical_path.map(|path| path.join(&name));

    // 在物理存储中创建目录
    if let Some(ref path) = physical_path {
        debug!("尝试创建物理目录: {:?}", path);
        match std::fs::create_dir_all(path) {
            Ok(_) => info!("成功创建物理目录: {:?}", path),
            Err(e) => {
                error!("创建物理目录失败 '{}': {}", path.display(), e);
                return Err(format!("无法创建目录 '{}': {}", path.display(), e));
            }
        }
    } else {
        warn!("未指定存储路径，跳过物理目录创建");
    }

    // 保存计算后的存储路径到数据库
    let final_storage_path = parent_storage_path.clone();

    conn.execute(
        "INSERT INTO folders (name, parent_id, storage_path, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![name, parent_id, final_storage_path, now, now],
    )
    .map_err(|e| {
        error!("插入文件夹记录失败: {}", e);
        format!("数据库插入失败: {}", e)
    })?;

    let id = conn.last_insert_rowid();
    info!("文件夹创建成功: id={}, name={}", id, name);

    Ok(Folder {
        id,
        name,
        parent_id,
        storage_path: final_storage_path,
        created_at: chrono::DateTime::parse_from_rfc3339(&now)
            .unwrap()
            .with_timezone(&Utc),
        updated_at: chrono::DateTime::parse_from_rfc3339(&now)
            .unwrap()
            .with_timezone(&Utc),
    })
}

/// 重命名文件夹
#[tauri::command]
pub fn rename_folder(
    db: State<'_, Db>,
    id: i64,
    name: String,
    storage_path: Option<String>,
) -> Result<(), String> {
    info!("开始重命名文件夹: id={}, name={}, storage_path={:?}", id, name, storage_path);

    if name.trim().is_empty() {
        warn!("文件夹名称为空");
        return Err("文件夹名称不能为空".to_string());
    }
    if !is_safe_folder_name(&name) {
        warn!("文件夹名称不合法: {:?}", name);
        return Err("文件夹名称包含非法字符".to_string());
    }

    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;
    let now = Utc::now().to_rfc3339();

    // 获取旧名称
    let old_name: String = conn
        .query_row("SELECT name FROM folders WHERE id = ?1", params![id], |row| row.get(0))
        .map_err(|e| {
            error!("文件夹不存在 (id={}): {}", id, e);
            format!("文件夹不存在: {}", e)
        })?;

    debug!("旧文件夹名称: {}", old_name);

    // 检查新名称是否与其他兄弟文件夹冲突
    let parent_id: Option<i64> = conn
        .query_row("SELECT parent_id FROM folders WHERE id = ?1", params![id], |row| row.get(0))
        .ok()
        .flatten();

    let existing: i64 = conn.query_row(
        "SELECT COUNT(*) FROM folders WHERE name = ?1 AND COALESCE(parent_id, 0) = COALESCE(?2, 0) AND id != ?3",
        params![name, parent_id, id],
        |row| row.get(0),
    ).unwrap_or(0);

    if existing > 0 {
        warn!("同名文件夹已存在: name={}", name);
        return Err("同名文件夹已存在".to_string());
    }

    // 按完整路径定位文件夹自己的物理目录，再重命名为同级新名称
    if let Some((old_path, base_path)) = resolve_folder_physical_path(&conn, id) {
        if old_path == base_path || !old_path.starts_with(&base_path) {
            error!("拒绝重命名：物理路径不在存储根目录内: {:?} (根: {:?})", old_path, base_path);
            return Err("无法重命名目录：物理路径校验失败".to_string());
        }
        let new_path = old_path.with_file_name(&name);

        if old_path.exists() {
            if new_path.exists() {
                warn!("目标物理目录已存在: {:?}", new_path);
                return Err("同名文件夹已存在".to_string());
            }
            debug!("尝试重命名物理目录: {:?} -> {:?}", old_path, new_path);
            match std::fs::rename(&old_path, &new_path) {
                Ok(_) => info!("成功重命名物理目录: {:?} -> {:?}", old_path, new_path),
                Err(e) => {
                    error!("重命名物理目录失败: {}", e);
                    return Err(format!("无法重命名目录: {}", e));
                }
            }
        } else {
            debug!("物理目录不存在，跳过重命名: {:?}", old_path);
        }
    }

    // 未显式传入新存储路径时保留原 storage_path，避免被清空
    let update_result = if let Some(sp) = storage_path.as_deref() {
        conn.execute(
            "UPDATE folders SET name = ?1, storage_path = ?2, updated_at = ?3 WHERE id = ?4",
            params![name, sp, now, id],
        )
    } else {
        conn.execute(
            "UPDATE folders SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, now, id],
        )
    };
    update_result.map_err(|e| {
        error!("更新文件夹记录失败: {}", e);
        format!("数据库更新失败: {}", e)
    })?;

    info!("文件夹重命名成功: id={}, old_name={}, new_name={}", id, old_name, name);
    Ok(())
}

/// 目录删除前的内容概览（用于前端条件确认）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderDeleteInfo {
    pub folder_id: i64,
    pub folder_name: String,
    /// 子树内已登记的 PDF 数量（含所有下级子目录）
    pub pdf_count: i64,
    /// 子树内子文件夹数量（含多级，不含自身）
    pub subfolder_count: i64,
    /// 子树内子文件夹最大嵌套层数（直接子文件夹为 1，无子文件夹为 0）
    pub max_depth: i64,
    /// 物理目录内文件数量（含未登记的遗留文件）
    pub disk_file_count: i64,
    /// 物理目录内子目录数量（含多级）
    pub disk_subfolder_count: i64,
    /// 物理目录内子目录最大嵌套层数
    pub disk_max_depth: i64,
    /// 是否存在任何文件或子文件夹
    pub has_content: bool,
}

/// 收集文件夹及其全部后代的 id，并返回相对根节点的最大深度。
fn collect_subtree(conn: &rusqlite::Connection, root_id: i64) -> Result<(Vec<i64>, i64), String> {
    let mut ids = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back((root_id, 0i64));
    let mut max_depth = 0i64;

    while let Some((id, depth)) = queue.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        ids.push(id);
        if depth > max_depth {
            max_depth = depth;
        }
        let mut stmt = conn
            .prepare("SELECT id FROM folders WHERE parent_id = ?1")
            .map_err(|e| {
                error!("查询子文件夹失败: {}", e);
                format!("数据库查询失败: {}", e)
            })?;
        let children = stmt
            .query_map(params![id], |row| row.get::<_, i64>(0))
            .map_err(|e| {
                error!("查询子文件夹失败: {}", e);
                format!("数据库查询失败: {}", e)
            })?
            .filter_map(|r| r.ok())
            .collect::<Vec<_>>();
        for child in children {
            queue.push_back((child, depth + 1));
        }
    }

    Ok((ids, max_depth))
}

/// 收集子树内已登记的 PDF（id + 存储路径）。
fn collect_pdfs_in_subtree(
    conn: &rusqlite::Connection,
    folder_ids: &[i64],
) -> Result<Vec<(i64, String)>, String> {
    let mut result = Vec::new();
    // SQLite 绑定参数有上限，按 400 个文件夹一批查询
    for chunk in folder_ids.chunks(400) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, storage_path FROM pdfs WHERE folder_id IN ({})",
            placeholders
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            error!("查询子树 PDF 失败: {}", e);
            format!("数据库查询失败: {}", e)
        })?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| {
                error!("查询子树 PDF 失败: {}", e);
                format!("数据库查询失败: {}", e)
            })?;
        for row in rows {
            result.push(row.map_err(|e| {
                error!("解析子树 PDF 失败: {}", e);
                format!("数据解析失败: {}", e)
            })?);
        }
    }
    Ok(result)
}

/// 统计物理目录内的文件数、子目录数与最大嵌套层数（不跟随符号链接）。
fn scan_dir_stats(path: &Path) -> (i64, i64, i64) {
    if !path.is_dir() {
        return (0, 0, 0);
    }
    let mut file_count = 0i64;
    let mut dir_count = 0i64;
    let mut max_depth = 0i64;
    for entry in WalkDir::new(path).follow_links(false).min_depth(1) {
        let Ok(entry) = entry else { continue };
        let depth = entry.depth() as i64;
        if entry.file_type().is_dir() {
            dir_count += 1;
        } else {
            // 普通文件、符号链接等非目录项都按“文件”计入，避免遗漏提示
            file_count += 1;
        }
        if depth > max_depth {
            max_depth = depth;
        }
    }
    (file_count, dir_count, max_depth)
}

/// 校验目标文件夹物理路径合法，并确认不与子树外的其他文件夹路径重合。
fn validate_delete_physical_path(
    conn: &rusqlite::Connection,
    target_id: i64,
    subtree_ids: &[i64],
) -> Result<Option<PathBuf>, String> {
    let Some((physical_path, base_path)) = resolve_folder_physical_path(conn, target_id) else {
        return Ok(None);
    };

    if physical_path == base_path || !physical_path.starts_with(&base_path) {
        error!(
            "拒绝删除：物理路径不在存储根目录内: {:?} (根: {:?})",
            physical_path, base_path
        );
        return Err("无法删除目录：物理路径校验失败".to_string());
    }

    // 目标及其后代都会随本次删除一起移除，只需检查子树外的文件夹是否仍占用该路径
    let subtree_set: HashSet<i64> = subtree_ids.iter().copied().collect();
    let mut stmt = conn.prepare("SELECT id FROM folders").map_err(|e| {
        error!("准备查询文件夹列表失败: {}", e);
        format!("数据库查询失败: {}", e)
    })?;
    let other_folder_ids: Vec<i64> = stmt
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(|e| {
            error!("查询文件夹列表失败: {}", e);
            format!("数据库查询失败: {}", e)
        })?
        .filter_map(|r| r.ok())
        .filter(|other_id| !subtree_set.contains(other_id))
        .collect();
    drop(stmt);

    for other_id in other_folder_ids {
        if let Some((other_path, _)) = resolve_folder_physical_path(conn, other_id) {
            if other_path == physical_path || other_path.starts_with(&physical_path) {
                error!(
                    "拒绝删除：目标目录仍被其他文件夹使用: target={:?}, other_id={}, other_path={:?}",
                    physical_path, other_id, other_path
                );
                return Err("无法删除目录：目标目录仍被其他文件夹使用".to_string());
            }
        }
    }

    Ok(Some(physical_path))
}

/// 在事务内清理子树内 PDF 的全部关联行、PDF 行与文件夹行。
fn delete_subtree_records(
    tx: &rusqlite::Transaction<'_>,
    subtree_ids: &[i64],
) -> Result<(), String> {
    for chunk in subtree_ids.chunks(400) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let pdf_scope = format!(
            "SELECT id FROM pdfs WHERE folder_id IN ({})",
            placeholders
        );
        let statements = [
            format!("DELETE FROM doc_chunks WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM doc_nodes WHERE pdf_id IN ({})", pdf_scope),
            format!(
                "DELETE FROM analysis_job_pages WHERE job_id IN (SELECT id FROM analysis_jobs WHERE pdf_id IN ({}))",
                pdf_scope
            ),
            format!("DELETE FROM analysis_jobs WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM pdf_visual_cache WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM pdf_pages WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM ocr_queue WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM ignored_watermarks WHERE pdf_id IN ({})", pdf_scope),
            format!("DELETE FROM pdfs WHERE folder_id IN ({})", placeholders),
        ];
        for sql in statements {
            tx.execute(&sql, rusqlite::params_from_iter(chunk.iter()))
                .map_err(|e| {
                    error!("清理目录子树数据失败: sql={}, err={}", sql, e);
                    format!("数据库删除失败: {}", e)
                })?;
        }
    }
    // 文件夹行统一在最后删除，避免外键开启时先删父级导致子级被 SET NULL
    for chunk in subtree_ids.chunks(400) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("DELETE FROM folders WHERE id IN ({})", placeholders);
        tx.execute(&sql, rusqlite::params_from_iter(chunk.iter()))
            .map_err(|e| {
                error!("清理目录子树文件夹失败: sql={}, err={}", sql, e);
                format!("数据库删除失败: {}", e)
            })?;
    }
    Ok(())
}

/// 获取删除文件夹前的内容概览（供前端判断是否需要确认）。
#[tauri::command]
pub fn get_folder_delete_info(db: State<'_, Db>, id: i64) -> Result<FolderDeleteInfo, String> {
    info!("检查待删除文件夹内容: id={}", id);

    let (folder_name, subtree_ids, max_depth, pdf_count, physical_path) = {
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;

        let folder_name: String = conn
            .query_row("SELECT name FROM folders WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .map_err(|e| {
                error!("文件夹不存在 (id={}): {}", id, e);
                format!("文件夹不存在: {}", e)
            })?;

        let (subtree_ids, max_depth) = collect_subtree(&conn, id)?;
        let pdfs = collect_pdfs_in_subtree(&conn, &subtree_ids)?;
        let physical_path = validate_delete_physical_path(&conn, id, &subtree_ids)?;
        (
            folder_name,
            subtree_ids,
            max_depth,
            pdfs.len() as i64,
            physical_path,
        )
    };

    let (disk_file_count, disk_subfolder_count, disk_max_depth) = physical_path
        .as_deref()
        .map(scan_dir_stats)
        .unwrap_or((0, 0, 0));
    let subfolder_count = (subtree_ids.len() as i64).saturating_sub(1);
    let has_content = pdf_count > 0
        || subfolder_count > 0
        || disk_file_count > 0
        || disk_subfolder_count > 0;

    debug!(
        "待删除文件夹内容: id={}, pdf={}, subfolder={}, max_depth={}, disk_file={}, disk_subfolder={}",
        id, pdf_count, subfolder_count, max_depth, disk_file_count, disk_subfolder_count
    );

    Ok(FolderDeleteInfo {
        folder_id: id,
        folder_name,
        pdf_count,
        subfolder_count,
        max_depth,
        disk_file_count,
        disk_subfolder_count,
        disk_max_depth,
        has_content,
    })
}

/// 删除文件夹：非空目录需确认；物理目录移入系统回收站；同步清理数据库、搜索索引与缩略图。
#[tauri::command]
pub fn delete_folder(
    id: i64,
    confirmed: bool,
    db: State<'_, Db>,
    search_service: State<'_, Mutex<SearchService>>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    info!("开始删除文件夹: id={}, confirmed={}", id, confirmed);

    // ① 持锁收集子树、PDF 列表与物理路径，并完成路径安全校验；读完立即放锁
    let (folder_name, pdf_rows, physical_path, subfolder_count) = {
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;

        let folder_name: String = conn
            .query_row("SELECT name FROM folders WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .map_err(|e| {
                error!("文件夹不存在 (id={}): {}", id, e);
                format!("文件夹不存在: {}", e)
            })?;

        let (subtree_ids, _) = collect_subtree(&conn, id)?;
        let pdf_rows = collect_pdfs_in_subtree(&conn, &subtree_ids)?;
        let physical_path = validate_delete_physical_path(&conn, id, &subtree_ids)?;
        let subfolder_count = (subtree_ids.len() as i64).saturating_sub(1);
        (folder_name, pdf_rows, physical_path, subfolder_count)
    };

    // ② 后端兜底确认：存在任何文件或子目录但未确认时拒绝执行
    let (disk_file_count, disk_subfolder_count, _) = physical_path
        .as_deref()
        .map(scan_dir_stats)
        .unwrap_or((0, 0, 0));
    let has_content = !pdf_rows.is_empty()
        || subfolder_count > 0
        || disk_file_count > 0
        || disk_subfolder_count > 0;
    if has_content && !confirmed {
        warn!(
            "拒绝删除未确认的非空目录: id={}, pdf={}, subfolder={}, disk_file={}, disk_dir={}",
            id, pdf_rows.len(), subfolder_count, disk_file_count, disk_subfolder_count
        );
        return Err("该目录包含文件或子文件夹，需确认后才能删除".to_string());
    }

    // ③ 先移入系统回收站：失败时不清理数据库，原记录保留以便重试
    let mut moved_root: Option<PathBuf> = None;
    if let Some(ref path) = physical_path {
        if path.exists() {
            if !path.is_dir() {
                warn!("目标物理路径不是目录，跳过目录回收: {:?}", path);
            } else {
                debug!("将物理目录移入系统回收站: {:?}", path);
                recycle_path(path).map_err(|e| format!("无法将目录移入系统回收站: {}", e))?;
                info!("物理目录已移入系统回收站: {:?}", path);
                moved_root = Some(path.clone());
            }
        } else {
            debug!("物理目录不存在，跳过目录回收: {:?}", path);
        }
    } else {
        debug!("无法解析文件夹物理路径，跳过目录回收: id={}", id);
    }

    // 若个别 PDF 的物理文件不在已回收的目录内（历史数据/无物理路径），单独移入回收站
    for (pdf_id, storage_path) in &pdf_rows {
        let file_path = PathBuf::from(storage_path);
        if !file_path.exists() {
            continue;
        }
        if moved_root
            .as_deref()
            .is_some_and(|root| file_path.starts_with(root))
        {
            continue;
        }
        debug!(
            "将目录外 PDF 文件移入系统回收站: pdf_id={}, path={:?}",
            pdf_id, file_path
        );
        recycle_path(&file_path).map_err(|e| format!("无法将文件移入系统回收站: {}", e))?;
    }

    // ④ 单事务清理数据库子树（PDF 关联表 → pdfs → folders）
    let deleted_pdfs: Vec<(i64, String)> = {
        let conn = db.lock().map_err(|e| {
            error!("获取数据库锁失败: {}", e);
            format!("数据库锁定失败: {}", e)
        })?;
        let tx = conn.unchecked_transaction().map_err(|e| {
            error!("开启删除事务失败: {}", e);
            format!("开启删除事务失败: {}", e)
        })?;

        // 重新收集一次，覆盖检查后到删除前可能新增的下级目录/文件
        let (current_subtree, _) = collect_subtree(&tx, id)?;
        let current_pdfs = collect_pdfs_in_subtree(&tx, &current_subtree)?;
        delete_subtree_records(&tx, &current_subtree)?;

        tx.commit().map_err(|e| {
            error!("提交删除事务失败: {}", e);
            format!("提交删除事务失败: {}", e)
        })?;
        info!(
            "文件夹数据库记录已删除: id={}, folders={}, pdfs={}",
            id,
            current_subtree.len(),
            current_pdfs.len()
        );
        current_pdfs
    };

    // ⑤ 清理搜索索引（与 delete_pdf 一致：单条失败只告警，不阻断已完成的删除）
    match search_service.lock() {
        Ok(mut ss) => {
            for (pdf_id, _) in &deleted_pdfs {
                if let Err(e) = ss.delete_pdf(*pdf_id as u64) {
                    warn!("删除搜索索引失败 (pdf_id={}): {}", pdf_id, e);
                }
            }
        }
        Err(e) => warn!("获取搜索服务锁失败，跳过搜索索引清理: {}", e),
    }

    // ⑥ 清理缩略图缓存（可再生缓存，不进入回收站）
    let thumbnails_root = get_pdfs_dir(&app_handle)
        .parent()
        .map(|p| p.join("thumbnails"));
    if let Some(root) = thumbnails_root {
        for (pdf_id, _) in &deleted_pdfs {
            let dir = root.join(pdf_id.to_string());
            if dir.exists() {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    warn!("删除缩略图目录失败: {:?}, 错误: {}", dir, e);
                }
            }
        }
    }

    info!("文件夹删除成功: id={}, name={}", id, folder_name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::run_schema_and_migrations(&conn).unwrap();
        conn
    }

    fn count(conn: &rusqlite::Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn collect_subtree_returns_all_descendants_and_max_depth() {
        let conn = setup_db();
        conn.execute_batch(
            "INSERT INTO folders (id, name, parent_id) VALUES
                (1, 'root', NULL),
                (2, 'child', 1),
                (3, 'grand', 2),
                (4, 'other', NULL);",
        )
        .unwrap();

        let (ids, depth) = collect_subtree(&conn, 1).unwrap();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(depth, 2);

        let (single, single_depth) = collect_subtree(&conn, 4).unwrap();
        assert_eq!(single, vec![4]);
        assert_eq!(single_depth, 0);
    }

    #[test]
    fn collect_subtree_tolerates_corrupt_cycle() {
        let conn = setup_db();
        conn.execute_batch(
            "INSERT INTO folders (id, name, parent_id) VALUES
                (1, 'a', 2),
                (2, 'b', 1);",
        )
        .unwrap();

        let (ids, _) = collect_subtree(&conn, 1).unwrap();
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn collect_pdfs_in_subtree_only_returns_subtree_pdfs() {
        let conn = setup_db();
        conn.execute_batch(
            "INSERT INTO folders (id, name, parent_id) VALUES
                (1, 'root', NULL), (2, 'child', 1), (3, 'other', NULL);
             INSERT INTO pdfs (id, folder_id, filename, storage_path) VALUES
                (10, 1, 'a.pdf', 'C:/tmp/a.pdf'),
                (11, 2, 'b.pdf', 'C:/tmp/b.pdf'),
                (12, 3, 'c.pdf', 'C:/tmp/c.pdf');",
        )
        .unwrap();

        let (subtree, _) = collect_subtree(&conn, 1).unwrap();
        let pdfs = collect_pdfs_in_subtree(&conn, &subtree).unwrap();
        let ids: HashSet<i64> = pdfs.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, HashSet::from([10, 11]));
    }

    #[test]
    fn scan_dir_stats_counts_nested_files_dirs_and_depth() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("f1.txt"), "x").unwrap();
        std::fs::write(dir.path().join("a/f2.txt"), "x").unwrap();
        std::fs::write(dir.path().join("a/b/f3.txt"), "x").unwrap();

        let (files, dirs, max_depth) = scan_dir_stats(dir.path());
        assert_eq!(files, 3);
        assert_eq!(dirs, 2);
        assert_eq!(max_depth, 3);

        assert_eq!(scan_dir_stats(&dir.path().join("not-exist")), (0, 0, 0));
    }

    #[test]
    fn delete_subtree_records_cleans_all_related_tables_only_for_subtree() {
        let conn = setup_db();
        conn.execute_batch(
            "INSERT INTO folders (id, name, parent_id) VALUES
                (1, 'root', NULL), (2, 'child', 1), (3, 'grand', 2), (4, 'keep', NULL);
             INSERT INTO pdfs (id, folder_id, filename, storage_path) VALUES
                (10, 1, 'a.pdf', 'C:/tmp/a.pdf'),
                (11, 2, 'b.pdf', 'C:/tmp/b.pdf'),
                (12, 3, 'c.pdf', 'C:/tmp/c.pdf'),
                (20, 4, 'keep.pdf', 'C:/tmp/keep.pdf');
             INSERT INTO pdf_pages (pdf_id, page_number, ocr_text) VALUES
                (10, 1, 'a'), (11, 1, 'b'), (20, 1, 'keep');
             INSERT INTO pdf_visual_cache (pdf_id, page_number, ink_ratio, red_ratio) VALUES
                (10, 1, 0.1, 0.0), (20, 1, 0.2, 0.0);
             INSERT INTO ocr_queue (pdf_id, position) VALUES (10, 0), (20, 1);
             INSERT INTO ignored_watermarks (pdf_id, candidate_id, kind, label) VALUES
                (10, 'c1', 'text', 'w'), (20, 'c2', 'text', 'w');
             INSERT INTO doc_nodes (pdf_id, title) VALUES (10, 'n'), (20, 'n');
             INSERT INTO doc_chunks (pdf_id, chunk_type, page_start, page_end, text) VALUES
                (10, 'parent', 1, 1, 't'), (20, 'parent', 1, 1, 't');
             INSERT INTO analysis_jobs (id, pdf_id, job_type) VALUES
                (100, 10, 'index'), (200, 20, 'index');
             INSERT INTO analysis_job_pages (job_id, page_number) VALUES (100, 1), (200, 1);",
        )
        .unwrap();

        let (subtree, _) = collect_subtree(&conn, 1).unwrap();
        assert_eq!(subtree, vec![1, 2, 3]);

        let tx = conn.unchecked_transaction().unwrap();
        delete_subtree_records(&tx, &subtree).unwrap();
        tx.commit().unwrap();

        // 子树内目录、PDF 及全部关联行被清理
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM folders WHERE id IN (1,2,3)"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM pdfs WHERE id IN (10,11,12)"), 0);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM pdf_pages WHERE pdf_id IN (10,11,12)"),
            0
        );
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM pdf_visual_cache WHERE pdf_id IN (10,11,12)"),
            0
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM ocr_queue WHERE pdf_id IN (10,11,12)"), 0);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM ignored_watermarks WHERE pdf_id IN (10,11,12)"),
            0
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM doc_nodes WHERE pdf_id IN (10,11,12)"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM doc_chunks WHERE pdf_id IN (10,11,12)"), 0);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM analysis_jobs WHERE pdf_id IN (10,11,12)"),
            0
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM analysis_job_pages WHERE job_id = 100"), 0);

        // 子树外数据保持不动
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM folders WHERE id = 4"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM pdfs WHERE id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM pdf_visual_cache WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM ocr_queue WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM ignored_watermarks WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM doc_nodes WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM doc_chunks WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM analysis_jobs WHERE pdf_id = 20"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM analysis_job_pages WHERE job_id = 200"), 1);
    }

    #[test]
    fn validate_delete_path_allows_descendants_but_rejects_outside_folder_conflict() {
        let base = tempfile::tempdir().unwrap();
        let base_str = base.path().to_string_lossy().to_string();
        let conn = setup_db();
        conn.execute(
            "INSERT INTO folders (id, name, parent_id, storage_path) VALUES
                (10, 'root', NULL, ?1), (11, 'child', 10, ?1), (12, 'grand', 11, ?1)",
            params![base_str],
        )
        .unwrap();

        let (subtree, _) = collect_subtree(&conn, 10).unwrap();
        let path = validate_delete_physical_path(&conn, 10, &subtree)
            .unwrap()
            .unwrap();
        assert!(path.ends_with("root"));

        // 子树外出现一个共用同一物理目录的文件夹时必须拒绝
        conn.execute(
            "INSERT INTO folders (id, name, parent_id, storage_path) VALUES (20, 'root', NULL, ?1)",
            params![base_str],
        )
        .unwrap();
        let err = validate_delete_physical_path(&conn, 10, &subtree).unwrap_err();
        assert!(err.contains("仍被其他文件夹使用"));
    }
}
