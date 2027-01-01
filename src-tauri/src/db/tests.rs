// 数据库模块集成测试
// 使用内存数据库进行测试

use rusqlite::{Connection, params};
use chrono::Utc;

fn create_test_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    parent_id INTEGER,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (parent_id) REFERENCES folders(id) ON DELETE SET NULL
);

CREATE TABLE IF NOT EXISTS pdfs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    folder_id INTEGER,
    filename TEXT NOT NULL,
    original_path TEXT,
    storage_path TEXT NOT NULL,
    file_size INTEGER DEFAULT 0,
    page_count INTEGER DEFAULT 0,
    pdf_type TEXT CHECK(pdf_type IN ('text', 'scanned', 'mixed')) DEFAULT 'scanned',
    status TEXT CHECK(status IN ('pending', 'processing', 'done', 'error')) DEFAULT 'pending',
    error_message TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (folder_id) REFERENCES folders(id) ON DELETE SET NULL
);

CREATE TABLE IF NOT EXISTS pdf_pages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    page_number INTEGER NOT NULL,
    ocr_text TEXT,
    ocr_status TEXT CHECK(ocr_status IN ('pending', 'done', 'error')) DEFAULT 'pending',
    thumbnail_path TEXT,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_pdfs_folder ON pdfs(folder_id);
CREATE INDEX IF NOT EXISTS idx_pdfs_status ON pdfs(status);
CREATE INDEX IF NOT EXISTS idx_pages_pdf ON pdf_pages(pdf_id);
"#;

#[test]
fn test_database_initialization() {
    let conn = create_test_db();

    // 验证表已创建
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('folders', 'pdfs', 'pdf_pages')",
            [],
            |row| row.get(0)
        )
        .unwrap();

    assert_eq!(table_count, 3);
}

#[test]
fn test_folder_crud() {
    let conn = create_test_db();
    let now = Utc::now().to_rfc3339();

    // Create
    conn.execute(
        "INSERT INTO folders (name, parent_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
        params!["工作文档", None::<i64>, now, now],
    ).unwrap();

    let folder_id = conn.last_insert_rowid();
    assert!(folder_id > 0);

    // Read
    let name: String = conn
        .query_row(
            "SELECT name FROM folders WHERE id = ?1",
            params![folder_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(name, "工作文档");

    // Update
    conn.execute(
        "UPDATE folders SET name = ?1 WHERE id = ?2",
        params!["工作文档_更新", folder_id],
    ).unwrap();

    let updated_name: String = conn
        .query_row(
            "SELECT name FROM folders WHERE id = ?1",
            params![folder_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(updated_name, "工作文档_更新");

    // Delete
    conn.execute("DELETE FROM folders WHERE id = ?1", params![folder_id]).unwrap();

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM folders WHERE id = ?1", params![folder_id], |row| row.get(0))
        .unwrap();

    assert_eq!(count, 0);
}

#[test]
fn test_pdf_crud() {
    let conn = create_test_db();
    let now = Utc::now().to_rfc3339();

    // 先创建文件夹
    conn.execute(
        "INSERT INTO folders (name, created_at, updated_at) VALUES (?1, ?2, ?3)",
        params!["测试文件夹", now, now],
    ).unwrap();
    let folder_id = conn.last_insert_rowid();

    // Create PDF
    conn.execute(
        "INSERT INTO pdfs (folder_id, filename, storage_path, file_size, page_count, pdf_type, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![folder_id, "test.pdf", "/storage/test.pdf", 1024, 10, "scanned", "pending", now, now],
    ).unwrap();

    let pdf_id = conn.last_insert_rowid();
    assert!(pdf_id > 0);

    // Read
    let filename: String = conn
        .query_row(
            "SELECT filename FROM pdfs WHERE id = ?1",
            params![pdf_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(filename, "test.pdf");

    // Update status
    conn.execute(
        "UPDATE pdfs SET status = 'done' WHERE id = ?1",
        params![pdf_id],
    ).unwrap();

    let status: String = conn
        .query_row("SELECT status FROM pdfs WHERE id = ?1", params![pdf_id], |row| row.get(0))
        .unwrap();

    assert_eq!(status, "done");
}

#[test]
fn test_pdf_pages() {
    let conn = create_test_db();
    let now = Utc::now().to_rfc3339();

    // 创建 PDF
    conn.execute(
        "INSERT INTO pdfs (filename, storage_path, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
        params!["test.pdf", "/storage/test.pdf", now, now],
    ).unwrap();
    let pdf_id = conn.last_insert_rowid();

    // 创建页面
    for i in 1..=5 {
        conn.execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_status) VALUES (?1, ?2, ?3)",
            params![pdf_id, i, "pending"],
        ).unwrap();
    }

    // 验证页面数量
    let page_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = ?1", params![pdf_id], |row| row.get(0))
        .unwrap();

    assert_eq!(page_count, 5);

    // 更新 OCR 文本
    conn.execute(
        "UPDATE pdf_pages SET ocr_text = ?1, ocr_status = 'done' WHERE pdf_id = ?2 AND page_number = 1",
        params!["第一页内容", pdf_id],
    ).unwrap();

    let text: String = conn
        .query_row(
            "SELECT ocr_text FROM pdf_pages WHERE pdf_id = ?1 AND page_number = 1",
            params![pdf_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(text, "第一页内容");
}

#[test]
fn test_cascade_delete() {
    let conn = create_test_db();
    let now = Utc::now().to_rfc3339();

    // 创建 PDF 和页面
    conn.execute(
        "INSERT INTO pdfs (filename, storage_path, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
        params!["test.pdf", "/storage/test.pdf", now, now],
    ).unwrap();
    let pdf_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO pdf_pages (pdf_id, page_number) VALUES (?1, ?2)",
        params![pdf_id, 1],
    ).unwrap();

    // 删除 PDF
    conn.execute("DELETE FROM pdfs WHERE id = ?1", params![pdf_id]).unwrap();

    // 验证页面也被删除
    let page_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM pdf_pages", [], |row| row.get(0))
        .unwrap();

    assert_eq!(page_count, 0);
}

#[test]
fn test_folder_hierarchy() {
    let conn = create_test_db();
    let now = Utc::now().to_rfc3339();

    // 创建父文件夹
    conn.execute(
        "INSERT INTO folders (name, created_at, updated_at) VALUES (?1, ?2, ?3)",
        params!["父文件夹", now, now],
    ).unwrap();
    let parent_id = conn.last_insert_rowid();

    // 创建子文件夹
    conn.execute(
        "INSERT INTO folders (name, parent_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
        params!["子文件夹", parent_id, now, now],
    ).unwrap();
    let child_id = conn.last_insert_rowid();

    // 验证层级关系
    let child_parent: i64 = conn
        .query_row("SELECT parent_id FROM folders WHERE id = ?1", params![child_id], |row| row.get(0))
        .unwrap();

    assert_eq!(child_parent, parent_id);
}
/// schema v7：关键页优先索引新增列、新表与索引必须齐全（结构门禁）
#[test]
fn test_schema_v7_selective_index_structure() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(super::SCHEMA).unwrap();

    for table in ["doc_nodes", "doc_chunks", "analysis_jobs", "analysis_job_pages"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "缺少表 {}", table);
    }

    let pdf_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(pdfs)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    for col in ["index_mode", "index_state", "indexed_pages", "key_pages", "analysis_version"] {
        assert!(pdf_cols.iter().any(|c| c == col), "pdfs 缺少列 {}", col);
    }

    let page_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(pdf_pages)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    for col in [
        "text_source",
        "page_role",
        "is_key",
        "key_score",
        "key_reasons",
        "coverage_state",
        "coverage_note",
        "section_path",
        "content_hash",
        "pipeline_version",
        "printed_page",
    ] {
        assert!(page_cols.iter().any(|c| c == col), "pdf_pages 缺少列 {}", col);
    }

    // 约束回归：ocr_status 仍只允许 pending/processing/done/error 语义值，
    // 跳过页不得写成 done；coverage_state 独立表达跳过语义。
    assert!(conn
        .execute(
            "INSERT INTO pdfs (id, filename, storage_path, page_count) VALUES (1, 'a.pdf', '/x', 2)",
            [],
        )
        .is_ok());
    assert!(conn
        .execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_status, coverage_state)
             VALUES (1, 1, 'pending', 'skipped')",
            [],
        )
        .is_ok());
    assert!(conn
        .execute(
            "INSERT INTO pdf_pages (pdf_id, page_number, ocr_status) VALUES (1, 2, 'skipped')",
            [],
        )
        .is_err());
}

// ===== 2026-12-30：旧版 v6 库升级回归（启动阻断 + 旧数据回填） =====

/// 旧安装版（exe 1.2.0，schema v6）的真实表结构：没有 v7 新列，
/// 因此旧代码在 SCHEMA 阶段建 idx_pdfs_index_state / idx_pages_coverage 会直接报
/// `no such column: index_state`，导致 init_database 返回 Err、应用无法启动。
const LEGACY_V6_SCHEMA: &str = r#"
CREATE TABLE folders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    parent_id INTEGER,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (parent_id) REFERENCES folders(id) ON DELETE SET NULL
);
CREATE TABLE pdfs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    folder_id INTEGER,
    filename TEXT NOT NULL,
    original_path TEXT,
    storage_path TEXT NOT NULL,
    file_size INTEGER DEFAULT 0,
    page_count INTEGER DEFAULT 0,
    pdf_type TEXT CHECK(pdf_type IN ('text', 'scanned', 'mixed')) DEFAULT 'scanned',
    status TEXT CHECK(status IN ('pending', 'processing', 'done', 'error')) DEFAULT 'pending',
    error_message TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (folder_id) REFERENCES folders(id) ON DELETE SET NULL
);
CREATE TABLE pdf_pages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    page_number INTEGER NOT NULL,
    ocr_text TEXT,
    ocr_status TEXT CHECK(ocr_status IN ('pending', 'processing', 'done', 'error')) DEFAULT 'pending',
    thumbnail_path TEXT,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE INDEX idx_pdfs_folder ON pdfs(folder_id);
CREATE INDEX idx_pdfs_status ON pdfs(status);
CREATE INDEX idx_pages_pdf ON pdf_pages(pdf_id);
"#;

#[test]
fn test_legacy_v6_db_upgrade_backfills_and_is_idempotent() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(LEGACY_V6_SCHEMA).unwrap();
    conn.execute_batch(
        r#"
INSERT INTO pdfs (id, filename, storage_path, page_count, pdf_type, status)
VALUES (1, 'full.pdf', '/x/full.pdf', 3, 'scanned', 'pending');
INSERT INTO pdfs (id, filename, storage_path, page_count, pdf_type, status)
VALUES (2, 'partial.pdf', '/x/partial.pdf', 2, 'scanned', 'pending');
INSERT INTO pdf_pages (pdf_id, page_number, ocr_text, ocr_status) VALUES
    (1, 1, '第一页文本', 'done'),
    (1, 2, '第二页文本', 'done'),
    (1, 3, '', 'done'),
    (2, 1, '部分文本', 'done'),
    (2, 2, '', 'pending');
"#,
    )
    .unwrap();

    // 旧库升级：必须先加列、后建索引，整体不得返回 Err
    super::run_schema_and_migrations(&conn).expect("旧 v6 库升级不应失败");

    // v7 索引已创建
    let idx_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
             AND name IN ('idx_pdfs_index_state', 'idx_pages_coverage')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 2, "v7 两个索引应在迁移后存在");

    // 旧 OCR 完成页回填为 ocr/ocr（包括文本为空的空白/仅印章页）
    let (ts, cs): (String, String) = conn
        .query_row(
            "SELECT text_source, coverage_state FROM pdf_pages WHERE pdf_id = 1 AND page_number = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ts.as_str(), cs.as_str()), ("ocr", "ocr"));

    let (ts_empty, cs_empty): (String, String) = conn
        .query_row(
            "SELECT text_source, coverage_state FROM pdf_pages WHERE pdf_id = 1 AND page_number = 3",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ts_empty.as_str(), cs_empty.as_str()), ("ocr", "ocr"));

    // 未完成页不得被回填为已索引
    let (ts_pending, cs_pending): (String, String) = conn
        .query_row(
            "SELECT text_source, coverage_state FROM pdf_pages WHERE pdf_id = 2 AND page_number = 2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ts_pending.as_str(), cs_pending.as_str()), ("none", "unindexed"));

    // 全量 OCR 完成的旧 PDF：full_ready，indexed_pages 只计非空文本页（2/3，空页不算可搜索）
    let (state1, indexed1, status1): (String, i64, String) = conn
        .query_row(
            "SELECT index_state, indexed_pages, status FROM pdfs WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(state1, "full_ready");
    assert_eq!(indexed1, 2);
    assert_eq!(status1, "done");

    // 部分完成：如实标 partial_error，不假装完成
    let (state2, indexed2): (String, i64) = conn
        .query_row(
            "SELECT index_state, indexed_pages FROM pdfs WHERE id = 2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state2, "partial_error");
    assert_eq!(indexed2, 1);

    // 幂等：再次启动执行迁移不得改写结果
    super::run_schema_and_migrations(&conn).expect("二次执行应幂等");
    let state1_after: String = conn
        .query_row("SELECT index_state FROM pdfs WHERE id = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(state1_after, "full_ready");
}

#[test]
fn test_pending_scan_candidate_query_uses_composite_index_without_temp_sort() {
    let conn = Connection::open_in_memory().unwrap();
    super::run_schema_and_migrations(&conn).expect("初始化 schema 失败");
    conn.execute(
        "INSERT INTO pdfs (id, filename, storage_path) VALUES (1, 'a.pdf', '/x/a.pdf')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pdf_pages (pdf_id, page_number, coverage_state, key_score)
         VALUES (1, 1, 'pending_scan', 30.0), (1, 2, 'ocr', 0.0)",
        [],
    )
    .unwrap();

    let sql = "SELECT pp.pdf_id, pp.page_number, COALESCE(pp.page_role, 'unknown'),
                      COALESCE(pp.key_score, 0), COALESCE(pp.key_reasons, '[]'),
                      COALESCE(pp.section_path, ''), pdfs.filename
               FROM pdf_pages pp JOIN pdfs ON pdfs.id = pp.pdf_id
               WHERE pp.coverage_state = 'pending_scan'
                 AND (?1 IS NULL OR pdfs.folder_id = ?1)
                 AND (?2 IS NULL OR pp.pdf_id = ?2)
               ORDER BY pp.key_score DESC, pp.pdf_id ASC, pp.page_number ASC
               LIMIT 200";
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", sql))
        .unwrap();
    let details: Vec<String> = stmt
        .query_map(params![None::<i64>, None::<i64>], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let plan = details.join("\n");
    assert!(
        plan.contains("idx_pages_pending_candidates"),
        "候选查询应命中复合索引，实际计划:\n{}",
        plan
    );
    assert!(
        !plan.to_uppercase().contains("TEMP B-TREE"),
        "候选查询不应再做临时排序，实际计划:\n{}",
        plan
    );
}

#[test]
fn test_startup_migrations_cleanup_orphan_index_tables_keep_live_rows() {
    let conn = Connection::open_in_memory().unwrap();
    super::run_schema_and_migrations(&conn).expect("初始化 schema 失败");
    conn.execute_batch(
        r#"
INSERT INTO pdfs (id, filename, storage_path) VALUES (1, 'orphan.pdf', '/x/1.pdf');
INSERT INTO pdfs (id, filename, storage_path) VALUES (2, 'live.pdf', '/x/2.pdf');
INSERT INTO pdf_pages (pdf_id, page_number, ocr_text, ocr_status) VALUES (2, 1, 'ok', 'done');
INSERT INTO doc_nodes (id, pdf_id, title) VALUES (10, 1, 'orphan-node'), (20, 2, 'live-node');
INSERT INTO doc_chunks (pdf_id, node_id, chunk_type, page_start, page_end, text)
    VALUES (1, 10, 'child', 1, 1, 'orphan-chunk'), (2, 20, 'child', 1, 1, 'live-chunk');
INSERT INTO analysis_jobs (id, pdf_id, job_type) VALUES (100, 1, 'index'), (200, 2, 'index');
INSERT INTO analysis_job_pages (job_id, page_number) VALUES (100, 1), (200, 1);
INSERT INTO pdf_visual_cache (pdf_id, page_number, ink_ratio, red_ratio) VALUES (1, 1, 0.1, 0.0), (2, 1, 0.2, 0.0);
-- 模拟旧版 delete_pdf 只删主表留下孤儿行
DELETE FROM pdfs WHERE id = 1;
"#,
    )
    .unwrap();

    super::run_schema_and_migrations(&conn).expect("启动迁移不应失败");

    for (table, where_sql) in [
        ("pdf_pages", "pdf_id = 1"),
        ("doc_nodes", "pdf_id = 1"),
        ("doc_chunks", "pdf_id = 1"),
        ("analysis_jobs", "pdf_id = 1"),
        ("analysis_job_pages", "job_id = 100"),
        ("pdf_visual_cache", "pdf_id = 1"),
    ] {
        let orphan: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {} WHERE {}", table, where_sql),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan, 0, "{} 的孤儿行应被清理", table);
    }
    // 存活 PDF 的数据不得误删
    let (pages, nodes, chunks, jobs, job_pages, visual_cache): (i64, i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM pdf_pages WHERE pdf_id = 2),
                (SELECT COUNT(*) FROM doc_nodes WHERE pdf_id = 2),
                (SELECT COUNT(*) FROM doc_chunks WHERE pdf_id = 2),
                (SELECT COUNT(*) FROM analysis_jobs WHERE pdf_id = 2),
                (SELECT COUNT(*) FROM analysis_job_pages WHERE job_id = 200),
                (SELECT COUNT(*) FROM pdf_visual_cache WHERE pdf_id = 2)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!((pages, nodes, chunks, jobs, job_pages, visual_cache), (1, 1, 1, 1, 1, 1));

    // P2-2 缓存指纹列在新库/旧库迁移后均存在
    conn.query_row(
        "SELECT visual_cache_mtime_ns, visual_cache_size FROM pdfs LIMIT 1",
        [],
        |_| Ok(()),
    )
    .expect("pdfs 应包含视觉缓存指纹列");
}

#[test]
fn test_checkpoint_wal_returns_ok() {
    // 内存库无 WAL 文件，PRAGMA 仍返回 (0, -1, -1)；验证语句与三元组解码可用。
    let conn = Connection::open_in_memory().unwrap();
    let completed = super::checkpoint_wal(&conn).expect("checkpoint_wal 不应报错");
    assert!(completed, "busy=0 应返回 Ok(true)");
}
