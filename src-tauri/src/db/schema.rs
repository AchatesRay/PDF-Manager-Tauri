pub const SCHEMA: &str = r#"
-- 文件夹表
CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    parent_id INTEGER,
    storage_path TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (parent_id) REFERENCES folders(id) ON DELETE SET NULL
);

-- PDF 文件表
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
    -- 关键页优先索引（schema v7）：full = 全量；key_page = 关键页优先
    index_mode TEXT DEFAULT 'full',
    -- not_started / analyzing / key_pages_processing / key_pages_ready / full_processing / full_ready / partial_error / cancelled
    index_state TEXT DEFAULT 'not_started',
    indexed_pages INTEGER DEFAULT 0,
    key_pages INTEGER DEFAULT 0,
    analysis_version INTEGER DEFAULT 0,
    -- P2-2：视觉信号持久化缓存指纹（文件 mtime 纳秒 + 字节数），文件未变则复用
    visual_cache_mtime_ns INTEGER,
    visual_cache_size INTEGER,
    error_message TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (folder_id) REFERENCES folders(id) ON DELETE SET NULL
);

-- PDF 页面表
CREATE TABLE IF NOT EXISTS pdf_pages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    page_number INTEGER NOT NULL,
    ocr_text TEXT,
    ocr_status TEXT CHECK(ocr_status IN ('pending', 'done', 'error')) DEFAULT 'pending',
    -- 本次识别中因置信度不足未收录的行数（0 = 没有丢弃；老数据为 NULL 视作未知）
    ocr_low_conf INTEGER DEFAULT 0,
    -- OCR 区域坐标 JSON（0~1 归一化；原生文本页为 NULL）
    ocr_regions TEXT,
    thumbnail_path TEXT,
    -- 文本来源：none / native / ocr
    text_source TEXT DEFAULT 'none',
    -- 页面角色：cover / toc / body / signature / attachment / appendix / unknown
    page_role TEXT,
    -- 是否被判定/标记为关键页（0/1）
    is_key INTEGER DEFAULT 0,
    key_score REAL DEFAULT 0,
    -- JSON 数组：命中的关键页原因（role / bookmark / toc / amount / manual ...）
    key_reasons TEXT,
    -- 覆盖度：unindexed / native / ocr / skipped / pending_scan / needs_review
    coverage_state TEXT DEFAULT 'unindexed',
    coverage_note TEXT,
    section_path TEXT,
    content_hash TEXT,
    pipeline_version INTEGER DEFAULT 0,
    printed_page INTEGER,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);

-- P2-2：视觉体检信号持久化缓存（只存无可用原生文本的页；文件未变时免重复 320px 渲染）
CREATE TABLE IF NOT EXISTS pdf_visual_cache (
    pdf_id INTEGER NOT NULL,
    page_number INTEGER NOT NULL,
    ink_ratio REAL NOT NULL DEFAULT 0,
    red_ratio REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (pdf_id, page_number)
);

-- 全局设置表
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- OCR 持久化任务队列（重启恢复 pending 任务）
-- position = 入队时的顺序号（完成后删行，MAX(position)+1 保证恢复顺序）
CREATE TABLE IF NOT EXISTS ocr_queue (
    pdf_id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL DEFAULT 0,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP
);

-- 已忽略的水印候选：用户点「忽略」后，以后扫描不再提示（按 PDF + 稳定候选 ID 记录）
CREATE TABLE IF NOT EXISTS ignored_watermarks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    candidate_id TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT '',
    label TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(pdf_id, candidate_id)
);
CREATE INDEX IF NOT EXISTS idx_ignored_watermarks_pdf ON ignored_watermarks(pdf_id);

-- 文档结构树（Phase 2）：目录/书签/标题解析结果
CREATE TABLE IF NOT EXISTS doc_nodes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    parent_id INTEGER,
    node_type TEXT NOT NULL DEFAULT 'section',
    title TEXT NOT NULL,
    level INTEGER DEFAULT 0,
    page_start INTEGER,
    page_end INTEGER,
    printed_page_start INTEGER,
    printed_page_end INTEGER,
    anchor_text TEXT,
    order_index INTEGER DEFAULT 0,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE,
    FOREIGN KEY (parent_id) REFERENCES doc_nodes(id) ON DELETE CASCADE
);

-- 条款级父子分块（Phase 2）
CREATE TABLE IF NOT EXISTS doc_chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    node_id INTEGER,
    parent_chunk_id INTEGER,
    chunk_type TEXT NOT NULL CHECK(chunk_type IN ('parent', 'child')),
    page_start INTEGER NOT NULL,
    page_end INTEGER NOT NULL,
    text TEXT NOT NULL,
    token_count INTEGER DEFAULT 0,
    role TEXT,
    section_path TEXT,
    content_hash TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE,
    FOREIGN KEY (node_id) REFERENCES doc_nodes(id) ON DELETE SET NULL
);

-- 索引/补扫作业（Phase 1/2）
CREATE TABLE IF NOT EXISTS analysis_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pdf_id INTEGER NOT NULL,
    job_type TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    mode TEXT,
    total_pages INTEGER DEFAULT 0,
    done_pages INTEGER DEFAULT 0,
    error_message TEXT,
    created_at TEXT DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS analysis_job_pages (
    job_id INTEGER NOT NULL,
    page_number INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    error_message TEXT,
    PRIMARY KEY (job_id, page_number),
    FOREIGN KEY (job_id) REFERENCES analysis_jobs(id) ON DELETE CASCADE
);

-- 索引
CREATE INDEX IF NOT EXISTS idx_pdfs_folder ON pdfs(folder_id);
CREATE INDEX IF NOT EXISTS idx_pdfs_status ON pdfs(status);
CREATE INDEX IF NOT EXISTS idx_pages_pdf ON pdf_pages(pdf_id);
CREATE INDEX IF NOT EXISTS idx_doc_nodes_pdf ON doc_nodes(pdf_id);
CREATE INDEX IF NOT EXISTS idx_doc_chunks_pdf ON doc_chunks(pdf_id);
CREATE INDEX IF NOT EXISTS idx_doc_chunks_type ON doc_chunks(chunk_type);
CREATE INDEX IF NOT EXISTS idx_analysis_jobs_pdf ON analysis_jobs(pdf_id);
"#;

pub const MIGRATIONS: &[&str] = &[
    "ALTER TABLE folders ADD COLUMN storage_path TEXT",
    // 去除 (pdf_id, page_number) 重复行（保留最小 id），再建唯一索引
    "DELETE FROM pdf_pages WHERE id NOT IN (SELECT MIN(id) FROM pdf_pages GROUP BY pdf_id, page_number)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_pages_pdf_page ON pdf_pages(pdf_id, page_number)",
    // 搜索预览高亮（2026-09-28）：OCR 区域坐标 JSON（0~1 归一化），缺失时前端不高亮
    "ALTER TABLE pdf_pages ADD COLUMN ocr_regions TEXT",
    // 低置信丢弃行数（2026-10-19）：让「识别时被静默丢弃的文字」可被界面提示。
    // 老数据为 NULL：前端按「未知」处理，不误报「丢字」。
    "ALTER TABLE pdf_pages ADD COLUMN ocr_low_conf INTEGER DEFAULT 0",
    // ===== schema v7：关键页优先索引（2026-12-30）=====
    // 新表由 SCHEMA 的 CREATE TABLE IF NOT EXISTS 保证；老库需要补列。
    "ALTER TABLE pdfs ADD COLUMN index_mode TEXT DEFAULT 'full'",
    "ALTER TABLE pdfs ADD COLUMN index_state TEXT DEFAULT 'not_started'",
    "ALTER TABLE pdfs ADD COLUMN indexed_pages INTEGER DEFAULT 0",
    "ALTER TABLE pdfs ADD COLUMN key_pages INTEGER DEFAULT 0",
    "ALTER TABLE pdfs ADD COLUMN analysis_version INTEGER DEFAULT 0",
    "ALTER TABLE pdf_pages ADD COLUMN text_source TEXT DEFAULT 'none'",
    "ALTER TABLE pdf_pages ADD COLUMN page_role TEXT",
    "ALTER TABLE pdf_pages ADD COLUMN is_key INTEGER DEFAULT 0",
    "ALTER TABLE pdf_pages ADD COLUMN key_score REAL DEFAULT 0",
    "ALTER TABLE pdf_pages ADD COLUMN key_reasons TEXT",
    "ALTER TABLE pdf_pages ADD COLUMN coverage_state TEXT DEFAULT 'unindexed'",
    "ALTER TABLE pdf_pages ADD COLUMN coverage_note TEXT",
    "ALTER TABLE pdf_pages ADD COLUMN section_path TEXT",
    "ALTER TABLE pdf_pages ADD COLUMN content_hash TEXT",
    "ALTER TABLE pdf_pages ADD COLUMN pipeline_version INTEGER DEFAULT 0",
    "ALTER TABLE pdf_pages ADD COLUMN printed_page INTEGER",
    // ===== schema v7 旧数据回填（仅改写仍是旧默认值的行，幂等）=====
    // 旧版全量 OCR 完成页：ocr_status='done' 表示已 OCR 过；text_source/coverage_state 回填为 ocr。
    // 注意：空文本页（空白/仅印章）同样已执行过 OCR，保留为 ocr 覆盖度；可搜索页统计仍会排除空文本。
    "UPDATE pdf_pages
     SET text_source = 'ocr', coverage_state = 'ocr'
     WHERE ocr_status = 'done'
       AND COALESCE(coverage_state, 'unindexed') = 'unindexed'
       AND COALESCE(text_source, 'none') = 'none'",
    // 旧版 PDF 索引状态：把此前默认的 not_started 按页状态回填，避免覆盖度/关键页地图显示 0%。
    // 全部页 done → full_ready；仅部分 done → partial_error；无 done 页保持 not_started。
    "UPDATE pdfs
     SET indexed_pages = (
             SELECT COUNT(*) FROM pdf_pages pp
             WHERE pp.pdf_id = pdfs.id
               AND pp.ocr_status = 'done'
               AND pp.ocr_text IS NOT NULL AND TRIM(pp.ocr_text) <> ''
         ),
         index_state = CASE
             WHEN page_count > 0 AND (
                 SELECT COUNT(*) FROM pdf_pages pp
                 WHERE pp.pdf_id = pdfs.id AND pp.ocr_status = 'done'
             ) >= page_count THEN 'full_ready'
             ELSE 'partial_error'
         END,
         status = CASE
             WHEN page_count > 0 AND (
                 SELECT COUNT(*) FROM pdf_pages pp
                 WHERE pp.pdf_id = pdfs.id AND pp.ocr_status = 'done'
             ) >= page_count THEN 'done'
             ELSE status
         END,
         updated_at = datetime('now')
     WHERE COALESCE(index_state, 'not_started') = 'not_started'
       AND EXISTS (
           SELECT 1 FROM pdf_pages pp
           WHERE pp.pdf_id = pdfs.id AND pp.ocr_status = 'done'
       )",
    // ===== schema v7 索引：必须放在全部 ALTER TABLE 之后 =====
    // 旧库在 SCHEMA 阶段还没有 index_state / coverage_state 列，提前建索引会导致启动失败。
    "CREATE INDEX IF NOT EXISTS idx_pdfs_index_state ON pdfs(index_state)",
    "CREATE INDEX IF NOT EXISTS idx_pages_coverage ON pdf_pages(coverage_state)",
    // ===== 性能优化（2027-01-01）：待补扫候选与列表排序复合索引 =====
    // 先归一化历史 NULL，后续查询才能直接用等值/排序列命中复合索引（去掉 COALESCE）。
    "UPDATE pdf_pages SET coverage_state = 'unindexed' WHERE coverage_state IS NULL",
    "UPDATE pdf_pages SET key_score = 0 WHERE key_score IS NULL",
    // 搜索时 ``coverage_state = 'pending_scan' ORDER BY key_score DESC, pdf_id, page_number``
    // 可直接走索引范围扫描 + 天然顺序，避免每次 COUNT/TOP 200 全表扫描与临时排序。
    "CREATE INDEX IF NOT EXISTS idx_pages_pending_candidates ON pdf_pages(coverage_state, key_score DESC, pdf_id ASC, page_number ASC)",
    // 列表按目录、创建时间倒序查询的覆盖索引（含根级目录查询）。
    "CREATE INDEX IF NOT EXISTS idx_pdfs_folder_created ON pdfs(folder_id, created_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_pdfs_created ON pdfs(created_at DESC)",
    // 幂等清理历史孤儿行（旧 delete_pdf 未清理 doc_nodes/doc_chunks/analysis_*）。
    // 先清引用方，再清被引用方；没有子表记录时几乎零成本。
    "DELETE FROM doc_chunks WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
    "DELETE FROM doc_nodes WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
    "DELETE FROM analysis_job_pages WHERE job_id NOT IN (SELECT id FROM analysis_jobs)",
    "DELETE FROM analysis_jobs WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
    "DELETE FROM pdf_pages WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
    "DELETE FROM ocr_queue WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
    // ===== P2-2：视觉信号持久化缓存（2027-01-01）=====
    // 新表由 SCHEMA 的 CREATE TABLE IF NOT EXISTS 保证；老库补缓存指纹列。
    // 未命中/指纹不匹配时自动回退重新计算，不改变正确性。
    "ALTER TABLE pdfs ADD COLUMN visual_cache_mtime_ns INTEGER",
    "ALTER TABLE pdfs ADD COLUMN visual_cache_size INTEGER",
    "DELETE FROM pdf_visual_cache WHERE pdf_id NOT IN (SELECT id FROM pdfs)",
];