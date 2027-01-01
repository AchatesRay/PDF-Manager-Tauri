use crate::db::{Db, get_setting, SETTING_DATA_DIR, default_data_dir};
use crate::models::Folder;
use chrono::Utc;
use rusqlite::params;
use tauri::State;
use tracing::{debug, error, info, warn};
use std::path::{Component, Path, PathBuf};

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

/// 删除文件夹
#[tauri::command]
pub fn delete_folder(db: State<'_, Db>, id: i64) -> Result<(), String> {
    info!("开始删除文件夹: id={}", id);
    let conn = db.lock().map_err(|e| {
        error!("获取数据库锁失败: {}", e);
        format!("数据库锁定失败: {}", e)
    })?;

    // 检查是否有子文件夹
    let child_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM folders WHERE parent_id = ?1", params![id], |row| {
            row.get(0)
        })
        .map_err(|e| {
            error!("查询子文件夹数量失败: {}", e);
            format!("数据库查询失败: {}", e)
        })?;

    if child_count > 0 {
        warn!("文件夹包含 {} 个子文件夹，无法删除", child_count);
        return Err(format!("无法删除包含 {} 个子文件夹的目录", child_count));
    }

    // 检查是否有PDF文件
    let pdf_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM pdfs WHERE folder_id = ?1", params![id], |row| {
            row.get(0)
        })
        .map_err(|e| {
            error!("查询PDF文件数量失败: {}", e);
            format!("数据库查询失败: {}", e)
        })?;

    if pdf_count > 0 {
        warn!("文件夹包含 {} 个PDF文件，无法删除", pdf_count);
        return Err(format!("无法删除包含 {} 个PDF文件的目录", pdf_count));
    }

    // 按文件夹自身的完整物理路径清理目录（根级文件夹同样处理）。
    // 逻辑上该文件夹已为空（无子文件夹、无 PDF）：目录内若还有历史遗留的空子目录/
    // 未登记文件，一并清理，避免残留导致删除失败（os error 145）。
    if let Some((physical_path, base_path)) = resolve_folder_physical_path(&conn, id) {
        if physical_path == base_path || !physical_path.starts_with(&base_path) {
            error!("拒绝删除：物理路径不在存储根目录内: {:?} (根: {:?})", physical_path, base_path);
            return Err("无法删除目录：物理路径校验失败".to_string());
        }

        // 防御性校验：目标目录不得与其他文件夹的目录重合，也不得是其祖先目录
        let other_folder_ids: Vec<i64> = {
            let mut stmt = conn
                .prepare("SELECT id FROM folders WHERE id != ?1")
                .map_err(|e| {
                    error!("准备查询文件夹列表失败: {}", e);
                    format!("数据库查询失败: {}", e)
                })?;
            let rows = stmt
                .query_map(params![id], |row| row.get::<_, i64>(0))
                .map_err(|e| {
                    error!("查询文件夹列表失败: {}", e);
                    format!("数据库查询失败: {}", e)
                })?;
            rows.filter_map(|r| r.ok()).collect()
        };
        for other_id in other_folder_ids {
            if let Some((other_path, _)) = resolve_folder_physical_path(&conn, other_id) {
                if other_path == physical_path || other_path.starts_with(&physical_path) {
                    error!(
                        "拒绝删除：目标目录仍被其他文件夹使用: target={:?}, other_id={}, other_path={:?}",
                        physical_path, other_id, other_path
                    );
                    return Err("无法删除目录：目标目录仍被其他文件夹使用".to_string());
                }
            }
        }

        if physical_path.exists() {
            if !physical_path.is_dir() {
                warn!("目标物理路径不是目录，跳过清理: {:?}", physical_path);
            } else {
                debug!("尝试删除物理目录: {:?}", physical_path);
                match std::fs::remove_dir_all(&physical_path) {
                    Ok(_) => info!("成功删除物理目录: {:?}", physical_path),
                    Err(e) => {
                        error!("删除物理目录失败: {:?}, 错误: {}", physical_path, e);
                        return Err(format!("无法删除目录: {}", e));
                    }
                }
            }
        } else {
            debug!("物理目录不存在，跳过删除: {:?}", physical_path);
        }
    } else {
        debug!("无法解析文件夹物理路径，跳过物理目录清理: id={}", id);
    }

    conn.execute("DELETE FROM folders WHERE id = ?1", params![id])
        .map_err(|e| {
            error!("删除文件夹记录失败: {}", e);
            format!("数据库删除失败: {}", e)
        })?;

    info!("文件夹删除成功: id={}", id);
    Ok(())
}