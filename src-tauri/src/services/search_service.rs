use jieba_rs::Jieba;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, QueryParser, TermQuery};
use tantivy::schema::*;
use tantivy::{Index, IndexReader, TantivyDocument, Term};
use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::services::ocr_service::RegionBox;
use crate::services::text_postprocess::{detect_text_language, optimize_by_language};

/// P2-1 A/B 开关：启用后索引阶段跳过“含中文的 jieba 整词”postings。
///
/// 查询侧对含中文 token 只使用单字/bigram，从不按整词 term 查询；但纯非中文
/// jieba token 仍可能被查询侧作为精确 term 匹配（如英文单词），故必须保留。
/// 默认关闭以保持 v7 行为；设置 `PDFM_SEARCH_AB_DROP_CN_WHOLE_WORDS=1` 后启用。
/// 注意：减少 token 会改变 BM25 字段长度归一化，排序分数可能变化（命中集合不变），
/// 必须在真实查询集上完成 A/B 后再决定是否默认启用并升级索引版本至 8。
fn ab_drop_cn_whole_word_postings() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("PDFM_SEARCH_AB_DROP_CN_WHOLE_WORDS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

fn should_index_jieba_token(token: &str, drop_cn_whole_words: bool) -> bool {
    if !drop_cn_whole_words {
        return true;
    }
    !token.chars().any(SearchService::is_chinese)
}

#[derive(Error, Debug)]
pub enum SearchError {
    #[error("索引错误: {0}")]
    IndexError(#[from] tantivy::TantivyError),
    #[error("IO错误: {0}")]
    IoError(#[from] std::io::Error),
    #[error("查询解析错误: {0}")]
    QueryParseError(#[from] tantivy::query::QueryParserError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub page_id: u64,
    pub pdf_id: u64,
    pub folder_id: Option<i64>,
    pub page_number: u32,
    pub filename: String,
    pub score: f32,
    pub snippet: String,
    pub match_count: u32,
}

/// 命中位置的归一化矩形（0~1，相对页面宽高）——搜索预览高亮 IPC 载荷
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

pub struct SearchService {
    index: Index,
    reader: IndexReader,
    schema: Schema,
    jieba: Jieba,
}

/// 待索引页面（批量提交用）
#[derive(Debug, Clone)]
pub struct PageIndexEntry {
    pub page_id: u64,
    pub pdf_id: u64,
    pub folder_id: Option<i64>,
    pub page_number: u32,
    pub filename: String,
    pub content: String,
}

impl SearchService {
    fn create_schema() -> Schema {
        let mut builder = Schema::builder();
        builder.add_u64_field("page_id", INDEXED | STORED);
        builder.add_u64_field("pdf_id", INDEXED | STORED);
        // INDEXED：folder 过滤下推到查询层（v5 起）
        builder.add_u64_field("folder_id", INDEXED | STORED);
        builder.add_u64_field("page_number", STORED);
        builder.add_text_field("filename", TEXT | STORED);
        // 使用 STRING 类型，每个分词作为一个独立的 term 存储
        builder.add_text_field("content", STRING);
        // 保存原始内容用于生成 snippet
        builder.add_text_field("raw_content", STORED);
        builder.build()
    }

    pub fn open(index_path: &Path) -> Result<Self, SearchError> {
        info!("初始化搜索服务, index_path={:?}", index_path);

        let schema = Self::create_schema();

        // 索引版本文件，用于检测 schema 变化
        // v5: folder_id 支持 INDEXED 查询下推
        // v6: 中文 bigram（双字滑窗）索引，支持任意子串查询（Q-1）
        // v7: 关键页优先索引（schema v7）——只把 native/ocr 有效页写入索引；
        //     升级重建后由 commands::search::refill_index_from_db 自动回填。
        let version_file = index_path.join(".version");
        let current_version = "7";

        let existing_version = if version_file.exists() {
            Some(std::fs::read_to_string(&version_file).unwrap_or_default())
        } else {
            None
        };

        // 检查版本是否匹配，不匹配则备份后重建（不直接删除）
        let needs_rebuild = match &existing_version {
            Some(v) if v == current_version => false,
            Some(v) => {
                info!("索引版本不匹配 ({} != {})，备份后重建", v, current_version);
                true
            }
            None => {
                if index_path.exists() && index_path.join("meta.json").exists() {
                    info!("未找到索引版本文件但存在旧索引，备份后重建");
                    true
                } else {
                    false
                }
            }
        };

        // 需要重建：备份旧目录到 index.bak，避免静默删库
        if needs_rebuild && index_path.exists() {
            let backup_path = index_path.with_file_name("index.bak");
            if backup_path.exists() {
                if let Err(e) = std::fs::remove_dir_all(&backup_path) {
                    warn!("清理旧备份失败: {}", e);
                }
            }
            match std::fs::rename(index_path, &backup_path) {
                Ok(_) => info!("旧索引已备份至: {:?}", backup_path),
                Err(e) => {
                    warn!("备份旧索引失败，回退为删除: {}", e);
                    std::fs::remove_dir_all(index_path).map_err(SearchError::IoError)?;
                }
            }
        }

        // 检查是否存在有效的 Tantivy 索引（需要 meta.json 文件）
        let meta_json_path = index_path.join("meta.json");
        let has_valid_index = meta_json_path.exists();

        let index = if has_valid_index {
            debug!("打开现有索引: {:?}", index_path);
            Index::open_in_dir(index_path)?
        } else {
            info!("创建新索引: {:?}", index_path);
            std::fs::create_dir_all(index_path)?;
            let idx = Index::create_in_dir(index_path, schema.clone())?;
            // 写入版本文件
            std::fs::write(&version_file, current_version)?;
            idx
        };

        let reader = index.reader()?;

        info!("搜索服务初始化成功 (索引版本 {})", current_version);
        Ok(Self {
            index,
            reader,
            schema,
            jieba: Jieba::new(),
        })
    }

    /// 清理 OCR 文本中的多余空格
    /// OCR 输出的中文文本通常每个字符之间都有空格，如 "奇 安 信 集 团"
    /// 需要去除中文字符之间的空格，同时保留英文单词之间的空格
    fn clean_ocr_text(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut result = String::with_capacity(text.len());
        let mut i = 0;

        while i < chars.len() {
            let c = chars[i];

            // 如果当前字符是空格
            if c == ' ' {
                // 检查空格前后是否都是中文字符
                let prev_is_chinese = if i > 0 {
                    Self::is_chinese(chars[i - 1])
                } else {
                    false
                };

                let next_is_chinese = if i + 1 < chars.len() {
                    Self::is_chinese(chars[i + 1])
                } else {
                    false
                };

                // 如果空格两边都是中文字符，跳过这个空格
                if prev_is_chinese && next_is_chinese {
                    i += 1;
                    continue;
                }

                // 否则保留空格（英文单词之间、数字之间等）
                result.push(c);
            } else {
                result.push(c);
            }

            i += 1;
        }

        result
    }

    /// 判断字符是否为中文字符
    fn is_chinese(c: char) -> bool {
        // CJK Unified Ideographs range: U+4E00 to U+9FFF
        // CJK Unified Ideographs Extension A: U+3400 to U+4DBF
        // CJK Unified Ideographs Extension B-F: U+20000 to U+2CEAF
        matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
    }

    /// 把字符串拆成「连续中文段 / 非中文段」交替序列
    /// 用于索引侧构建中文单字与 bigram、查询侧拆解混合 token
    fn split_runs(s: &str) -> Vec<(bool, String)> {
        let mut runs: Vec<(bool, String)> = Vec::new();
        let mut current: Option<(bool, String)> = None;
        for ch in s.chars() {
            let is_cn = Self::is_chinese(ch);
            match &mut current {
                Some((flag, buf)) if *flag == is_cn => buf.push(ch),
                Some(prev) => {
                    runs.push(std::mem::replace(prev, (is_cn, ch.to_string())));
                }
                None => current = Some((is_cn, ch.to_string())),
            }
        }
        if let Some(prev) = current {
            runs.push(prev);
        }
        runs
    }

    /// 为一段中文（长度 ≥1）构建查询子句：
    /// - 单字 → 单字 TermQuery
    /// - 多字 → 所有相邻双字 bigram 的 Must 组合（任一子串必含其全部 bigram，
    ///   因此索引了 bigram 后任意长度的中文子串查询都能命中，且不会误命中不相邻字）
    fn build_chinese_query(content_field: Field, run: &str) -> Box<dyn tantivy::query::Query> {
        let chars: Vec<char> = run.chars().collect();
        if chars.len() == 1 {
            let term = Term::from_field_text(content_field, &chars[0].to_string());
            return Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs));
        }
        let clauses: Vec<(Occur, Box<dyn tantivy::query::Query>)> = chars
            .windows(2)
            .map(|w| {
                let bigram: String = w.iter().collect();
                let term = Term::from_field_text(content_field, &bigram);
                (
                    Occur::Must,
                    Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
                        as Box<dyn tantivy::query::Query>,
                )
            })
            .collect();
        Box::new(BooleanQuery::new(clauses))
    }

    /// 为一个查询 token 构建内容字段子句（纯 ASCII → 精确 term；含中文 → 按段拆分）
    fn build_token_query(&self, content_field: Field, token: &str) -> Vec<(Occur, Box<dyn tantivy::query::Query>)> {
        if !token.chars().any(Self::is_chinese) {
            // 纯 ASCII / 标点：精确匹配（STRING 字段不分词不转小写，与旧行为一致）
            let term = Term::from_field_text(content_field, token);
            return vec![(
                Occur::Should,
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
                    as Box<dyn tantivy::query::Query>,
            )];
        }

        let mut out = Vec::new();
        for (is_cn, run) in Self::split_runs(token) {
            if run.trim().is_empty() {
                continue;
            }
            if is_cn {
                out.push((Occur::Should, Self::build_chinese_query(content_field, &run)));
            } else if run.chars().any(|c| c.is_ascii_alphanumeric()) {
                // 混合 token 中的 ASCII 片段（如「第3章」中的 "3"）仍按精确 term 匹配
                let term = Term::from_field_text(content_field, &run);
                out.push((
                    Occur::Should,
                    Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
                        as Box<dyn tantivy::query::Query>,
                ));
            }
        }
        out
    }

    /// 待索引页面（批量提交用）
    fn build_document(&self, entry: &PageIndexEntry) -> TantivyDocument {
        let page_id_field = self.schema.get_field("page_id").unwrap();
        let pdf_id_field = self.schema.get_field("pdf_id").unwrap();
        let folder_id_field = self.schema.get_field("folder_id").unwrap();
        let page_number_field = self.schema.get_field("page_number").unwrap();
        let filename_field = self.schema.get_field("filename").unwrap();
        let content_field = self.schema.get_field("content").unwrap();
        let raw_content_field = self.schema.get_field("raw_content").unwrap();

        let cleaned_content = Self::clean_ocr_text(&entry.content);
        let tokens: Vec<String> = self
            .jieba
            .cut(&cleaned_content, true)
            .into_iter()
            .map(|s| s.to_string())
            .collect();

        let mut doc = TantivyDocument::default();
        doc.add_u64(page_id_field, entry.page_id);
        doc.add_u64(pdf_id_field, entry.pdf_id);
        if let Some(fid) = entry.folder_id {
            doc.add_u64(folder_id_field, fid as u64);
        }
        doc.add_u64(page_number_field, entry.page_number as u64);
        doc.add_text(filename_field, &entry.filename);

        // 1) jieba 整词：保留词级匹配与打分。
        // P2-1 A/B：可经环境变量跳过从未被查询的含中文整词 postings；
        // 纯 ASCII/标点 token 仍保留，以维持英文/混合查询的精确词匹配。
        let drop_cn_whole_words = ab_drop_cn_whole_word_postings();
        for token in &tokens {
            if should_index_jieba_token(token, drop_cn_whole_words) {
                doc.add_text(content_field, token);
            }
        }

        // 2) 按连续段构建 n-gram（Q-1 中文子串搜索）：
        //    中文段 → 逐字（单字查询）+ 滑窗 bigram（任意子串查询，跨 jieba 词边界）
        //    ASCII 段 → 整串 term（不依赖 jieba 对英文的切分粒度）
        for (is_cn, run) in Self::split_runs(&cleaned_content) {
            if run.trim().is_empty() {
                continue;
            }
            if is_cn {
                let chars: Vec<char> = run.chars().collect();
                for ch in &chars {
                    doc.add_text(content_field, &ch.to_string());
                }
                for w in chars.windows(2) {
                    let bigram: String = w.iter().collect();
                    doc.add_text(content_field, &bigram);
                }
            } else if run.chars().any(|c| c.is_ascii_alphanumeric()) {
                doc.add_text(content_field, &run);
            }
        }

        doc.add_text(raw_content_field, &cleaned_content);
        doc
    }

    /// 批量索引页面：单次 IndexWriter + 单次 commit（替代每页一次 50MB writer + commit）
    pub fn index_pages(&mut self, entries: &[PageIndexEntry]) -> Result<(), SearchError> {
        if entries.is_empty() {
            return Ok(());
        }
        debug!("批量索引页面: count={}", entries.len());

        let mut writer: tantivy::IndexWriter<TantivyDocument> = match self.index.writer(50_000_000) {
            Ok(w) => w,
            Err(e) => {
                error!("创建索引写入器失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        for entry in entries {
            let doc = self.build_document(entry);
            if let Err(e) = writer.add_document(doc) {
                error!("添加文档失败: page_id={}, {}", entry.page_id, e);
                return Err(SearchError::IndexError(e));
            }
        }

        match writer.commit() {
            Ok(_) => info!("批量索引提交成功: count={}", entries.len()),
            Err(e) => {
                error!("提交索引失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        }

        // 立即可见（默认 OnCommitWithDelay 有延迟）
        if let Err(e) = self.reader.reload() {
            warn!("刷新索引reader失败: {}", e);
        }

        Ok(())
    }

    /// 幂等批量写入：先按 `page_id` 删掉已有文档再写入。
    ///
    /// `index_pages` 是纯追加（同一 page_id 重复写入会产生重复命中），只适合
    /// 「确定索引里还没有这些页」的场景。回填补齐需要在索引页数少于数据库应有
    /// 页数时重跑，若走追加路径，已索引的页会出现重复结果，因此必须走本方法。
    pub fn replace_pages(&mut self, entries: &[PageIndexEntry]) -> Result<(), SearchError> {
        if entries.is_empty() {
            return Ok(());
        }

        let page_id_field = self.schema.get_field("page_id").unwrap();
        let mut writer: tantivy::IndexWriter<TantivyDocument> = match self.index.writer(50_000_000) {
            Ok(w) => w,
            Err(e) => {
                error!("创建索引写入器失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        for entry in entries {
            let query = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_u64(page_id_field, entry.page_id),
                IndexRecordOption::Basic,
            );
            if let Err(e) = writer.delete_query(Box::new(query)) {
                error!("删除旧索引文档失败: page_id={}, {}", entry.page_id, e);
                return Err(SearchError::IndexError(e));
            }
            if let Err(e) = writer.add_document(self.build_document(entry)) {
                error!("写入索引文档失败: page_id={}, {}", entry.page_id, e);
                return Err(SearchError::IndexError(e));
            }
        }

        match writer.commit() {
            Ok(_) => info!("索引幂等写入提交成功: count={}", entries.len()),
            Err(e) => {
                error!("提交索引失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        }

        if let Err(e) = self.reader.reload() {
            warn!("刷新索引reader失败: {}", e);
        }

        Ok(())
    }

    /// 批量删除多个 PDF 的全部索引文档：单 writer + 单 commit + 单 reload。
    ///
    /// 仅按 `pdf_id` 删除（一次 delete_query/PDF），不重建文档，适合批量删除场景。
    pub fn delete_pdfs(&mut self, pdf_ids: &[u64]) -> Result<(), SearchError> {
        if pdf_ids.is_empty() {
            return Ok(());
        }
        info!("批量删除PDF索引: count={}", pdf_ids.len());

        let mut writer: tantivy::IndexWriter<TantivyDocument> = match self.index.writer(50_000_000) {
            Ok(w) => w,
            Err(e) => {
                error!("创建索引写入器失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        let pdf_id_field = self.schema.get_field("pdf_id").unwrap();
        for pdf_id in pdf_ids {
            let query = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_u64(pdf_id_field, *pdf_id),
                IndexRecordOption::Basic,
            );
            if let Err(e) = writer.delete_query(Box::new(query)) {
                error!("批量删除PDF索引失败: pdf_id={}, 错误: {}", pdf_id, e);
                return Err(SearchError::IndexError(e));
            }
        }

        match writer.commit() {
            Ok(_) => info!("批量删除PDF索引提交成功: count={}", pdf_ids.len()),
            Err(e) => {
                error!("提交批量删除失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        }
        if let Err(e) = self.reader.reload() {
            warn!("刷新索引reader失败: {}", e);
        }
        Ok(())
    }

    /// 批量重建多个 PDF 的索引文档：一次 writer/commit/reload。
    ///
    /// 语义等作用于每个 `delete_pdf_ids` 调用 `delete_pdf` 后再用 `entries` 走
    /// `index_pages`（幂等覆盖）：先删掉这些 PDF 的全部旧文档，再写入新条目。
    /// 移动文件夹时 folder_id 变化必须重建；批处理将 N 次 commit/reload 合并为 1 次。
    pub fn reindex_pdfs(
        &mut self,
        delete_pdf_ids: &[u64],
        entries: &[PageIndexEntry],
    ) -> Result<(), SearchError> {
        if delete_pdf_ids.is_empty() && entries.is_empty() {
            return Ok(());
        }
        info!(
            "批量重建PDF索引: delete_pdfs={}, pages={}",
            delete_pdf_ids.len(),
            entries.len()
        );

        let mut writer: tantivy::IndexWriter<TantivyDocument> = match self.index.writer(50_000_000) {
            Ok(w) => w,
            Err(e) => {
                error!("创建索引写入器失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        let pdf_id_field = self.schema.get_field("pdf_id").unwrap();
        for pdf_id in delete_pdf_ids {
            let query = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_u64(pdf_id_field, *pdf_id),
                IndexRecordOption::Basic,
            );
            if let Err(e) = writer.delete_query(Box::new(query)) {
                error!("批量重建前删除旧索引失败: pdf_id={}, 错误: {}", pdf_id, e);
                return Err(SearchError::IndexError(e));
            }
        }
        for entry in entries {
            if let Err(e) = writer.add_document(self.build_document(entry)) {
                error!("批量重建写入文档失败: page_id={}, {}", entry.page_id, e);
                return Err(SearchError::IndexError(e));
            }
        }

        match writer.commit() {
            Ok(_) => info!(
                "批量重建PDF索引提交成功: delete_pdfs={}, pages={}",
                delete_pdf_ids.len(),
                entries.len()
            ),
            Err(e) => {
                error!("提交批量重建索引失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        }
        if let Err(e) = self.reader.reload() {
            warn!("刷新索引reader失败: {}", e);
        }
        Ok(())
    }

    /// 流式写入页面条目：单个 IndexWriter 贯穿全程，每 `batch_size` 条 commit 一次，
    /// 结束后统一 reload 一次；不把全部页读入内存，适合大库回填。
    ///
    /// `append_only = true` 仅用于空索引（无需逐页 delete_query）。
    fn write_pages_streaming<I>(
        &mut self,
        entries: I,
        append_only: bool,
        batch_size: usize,
    ) -> Result<usize, SearchError>
    where
        I: IntoIterator<Item = PageIndexEntry>,
    {
        let mut iter = entries.into_iter().peekable();
        if iter.peek().is_none() {
            return Ok(0);
        }

        let mut writer: tantivy::IndexWriter<TantivyDocument> = self.index.writer(50_000_000)?;
        let page_id_field = if append_only {
            None
        } else {
            Some(self.schema.get_field("page_id").unwrap())
        };

        let mut count = 0usize;
        let mut pending_since_commit = 0usize;
        for entry in iter {
            if let Some(field) = page_id_field {
                let query = tantivy::query::TermQuery::new(
                    tantivy::Term::from_field_u64(field, entry.page_id),
                    IndexRecordOption::Basic,
                );
                writer.delete_query(Box::new(query))?;
            }
            writer.add_document(self.build_document(&entry))?;
            count += 1;
            pending_since_commit += 1;
            // 分批 commit：保持内存峰值有界，同时全程复用同一个 writer
            if batch_size > 0 && pending_since_commit >= batch_size {
                writer.commit()?;
                pending_since_commit = 0;
            }
        }
        if pending_since_commit > 0 {
            writer.commit()?;
        }
        if let Err(e) = self.reader.reload() {
            warn!("流式索引写入后刷新 reader 失败: {}", e);
        }
        Ok(count)
    }

    /// 空索引全新回填：纯追加（不逐页 delete_query），流式分批提交。
    pub fn append_pages_streaming<I>(&mut self, entries: I) -> Result<usize, SearchError>
    where
        I: IntoIterator<Item = PageIndexEntry>,
    {
        self.write_pages_streaming(entries, true, 400)
    }

    /// 已有索引补齐：按 page_id 幂等覆盖 + 流式分批提交（单 writer）。
    pub fn replace_pages_streaming<I>(&mut self, entries: I) -> Result<usize, SearchError>
    where
        I: IntoIterator<Item = PageIndexEntry>,
    {
        self.write_pages_streaming(entries, false, 400)
    }

    pub fn index_page(
        &mut self,
        page_id: u64,
        pdf_id: u64,
        folder_id: Option<i64>,
        page_number: u32,
        filename: &str,
        content: &str,
    ) -> Result<(), SearchError> {
        debug!("索引页面: page_id={}, pdf_id={}, filename={}, content_len={}",
            page_id, pdf_id, filename, content.len());

        let entry = PageIndexEntry {
            page_id,
            pdf_id,
            folder_id,
            page_number,
            filename: filename.to_string(),
            content: content.to_string(),
        };
        self.index_pages(std::slice::from_ref(&entry))
    }

    pub fn search(
        &self,
        query: &str,
        folder_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SearchResult>, SearchError> {
        info!("搜索: query='{}', folder_id={:?}, limit={}", query, folder_id, limit);

        let searcher = self.reader.searcher();

        let content_field = self.schema.get_field("content").unwrap();
        let filename_field = self.schema.get_field("filename").unwrap();

        // 中文分词
        let tokens: Vec<String> = self.jieba.cut(query, true).into_iter().map(|s| s.to_string()).collect();
        info!("搜索查询分词: '{}' -> {:?}", query, tokens);

        // 构建 BooleanQuery：
        // - 纯 ASCII token → 精确 TermQuery（旧行为）
        // - 含中文 token → 按连续段拆分，中文段用「单字/全 bigram Must」子句（Q-1 子串查询）
        // 每个子句之间用 Should（OR）组合，与旧行为一致
        let mut queries: Vec<(Occur, Box<dyn tantivy::query::Query>)> = Vec::new();

        for token in &tokens {
            // 跳过空 token 和单字符空格
            if token.trim().is_empty() {
                continue;
            }
            info!("添加搜索词: '{}'", token);
            queries.extend(self.build_token_query(content_field, token));
        }

        // 也搜索文件名
        let query_parser = QueryParser::for_index(&self.index, vec![filename_field]);
        if let Ok(filename_query) = query_parser.parse_query(query) {
            queries.push((Occur::Should, filename_query));
        }

        if queries.is_empty() {
            debug!("查询为空，返回空结果");
            return Ok(Vec::new());
        }

        let content_query = BooleanQuery::new(queries);

        // folder 过滤下推：查询层 Must 约束，避免先取 limit 再内存丢弃导致结果不足
        let boolean_query: Box<dyn tantivy::query::Query> = match folder_id {
            Some(target_fid) => {
                let folder_field = self.schema.get_field("folder_id").unwrap();
                let folder_term = TermQuery::new(
                    Term::from_field_u64(folder_field, target_fid as u64),
                    IndexRecordOption::Basic,
                );
                Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(content_query) as Box<dyn tantivy::query::Query>),
                    (Occur::Must, Box::new(folder_term)),
                ]))
            }
            None => Box::new(content_query),
        };

        let top_docs = match searcher.search(boolean_query.as_ref(), &TopDocs::with_limit(limit)) {
            Ok(docs) => docs,
            Err(e) => {
                error!("执行搜索失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        debug!("搜索返回 {} 条结果", top_docs.len());

        let mut results = Vec::new();
        for (score, doc_address) in top_docs {
            let doc: TantivyDocument = match searcher.doc(doc_address) {
                Ok(d) => d,
                Err(e) => {
                    warn!("获取文档失败: {:?}, 错误: {}", doc_address, e);
                    continue;
                }
            };

            let page_id = doc.get_first(self.schema.get_field("page_id").unwrap())
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let pdf_id = doc.get_first(self.schema.get_field("pdf_id").unwrap())
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let fid = doc.get_first(self.schema.get_field("folder_id").unwrap())
                .and_then(|v| v.as_u64())
                .map(|v| v as i64);
            let page_number = doc.get_first(self.schema.get_field("page_number").unwrap())
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let filename = doc.get_first(self.schema.get_field("filename").unwrap())
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // 获取原始内容用于生成 snippet
            let raw_content = doc.get_first(self.schema.get_field("raw_content").unwrap())
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // folder 已在查询层过滤，此处仅提取字段

            // 使用原始查询词生成 snippet 并高亮
            let (snippet, match_count) = Self::generate_snippet(&raw_content, query, 100);

            results.push(SearchResult {
                page_id,
                pdf_id,
                folder_id: fid,
                page_number,
                filename,
                score,
                snippet,
                match_count,
            });
        }

        info!("搜索完成: query='{}', 结果数={}", query, results.len());
        Ok(results)
    }

    /// 在页面区域中定位 query 的全部命中，返回归一化矩形（搜索预览高亮）。
    ///
    /// **口径与 `generate_snippet` 严格一致**（保证「结果 match_count = 高亮框数」）：
    /// - 语言检测输入 = 各区域原文 join("\n") —— 与 OCR 落库时的检测输入完全相同；
    /// - 每区域用同一语言跑 `optimize_by_language` 再 `clean_ocr_text`，
    ///   与「整页后处理 + 整页 clean」等价（join 分隔符 `\n` 隔开了跨区标点去重、
    ///   千分位判断的上下文窗口，trim 仅影响首尾区域外缘空白）；
    /// - query **不**清洗（`generate_snippet` 同样拿原始 query 匹配已 clean 的内容）。
    ///
    /// 区域顺序 = 落库时的阅读顺序 → 返回顺序与结果列表页内序号对齐。
    /// 子框切分：OCR 行框内字符近似均匀，按「命中字符区间 / 区域字符总数」比例
    /// 在 x 方向切分（中文场景精度足够；近似实现已文档化）。
    pub fn match_page_regions(regions: &[RegionBox], query: &str) -> Vec<NormRect> {
        if regions.is_empty() || query.is_empty() {
            return Vec::new();
        }

        // 与 OCR 落库同一输入做语言检测（detect_text_language 对空白不敏感）
        let raw_all: String = regions
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let lang = detect_text_language(&raw_all);

        let query_chars: Vec<char> = query.chars().collect();
        let mut out = Vec::new();

        for region in regions {
            let optimized = optimize_by_language(&region.text, lang);
            let cleaned = Self::clean_ocr_text(&optimized);
            let chars: Vec<char> = cleaned.chars().collect();
            if chars.len() < query_chars.len() {
                continue;
            }

            let total = chars.len() as f32;
            let qlen = query_chars.len();
            let mut i = 0;
            while i + qlen <= chars.len() {
                if chars[i..i + qlen] == query_chars[..] {
                    // 子框：x 按字符比例切分，y 取整行高度
                    let fx0 = (region.x0 + (region.x1 - region.x0) * (i as f32) / total).clamp(0.0, 1.0);
                    let fx1 = (region.x0 + (region.x1 - region.x0) * ((i + qlen) as f32) / total).clamp(0.0, 1.0);
                    out.push(NormRect {
                        x0: fx0.min(fx1),
                        y0: region.y0,
                        x1: fx0.max(fx1),
                        y1: region.y1,
                    });
                    i += qlen; // 跳过已匹配部分（与 generate_snippet 同：不重叠计数）
                } else {
                    i += 1;
                }
            }
        }

        out
    }

    /// 索引中的文档（页）数量——用于判断索引是否为空（版本升级重建后的回填门控）
    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    pub fn delete_pdf(&mut self, pdf_id: u64) -> Result<(), SearchError> {
        info!("删除PDF索引: pdf_id={}", pdf_id);

        let mut writer: tantivy::IndexWriter<TantivyDocument> = match self.index.writer(50_000_000) {
            Ok(w) => w,
            Err(e) => {
                error!("创建索引写入器失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        };

        let pdf_id_field = self.schema.get_field("pdf_id").unwrap();
        let query = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_u64(pdf_id_field, pdf_id),
            IndexRecordOption::Basic,
        );

        match writer.delete_query(Box::new(query)) {
            Ok(_) => debug!("删除查询执行成功"),
            Err(e) => {
                error!("删除PDF索引失败: pdf_id={}, 错误: {}", pdf_id, e);
                return Err(SearchError::IndexError(e));
            }
        }

        match writer.commit() {
            Ok(_) => info!("PDF索引删除成功: pdf_id={}", pdf_id),
            Err(e) => {
                error!("提交删除失败: {}", e);
                return Err(SearchError::IndexError(e));
            }
        }

        // 刷新 reader 以使删除立即生效
        if let Err(e) = self.reader.reload() {
            warn!("刷新索引reader失败: {}", e);
        } else {
            debug!("索引reader刷新成功");
        }

        Ok(())
    }

    fn generate_snippet(content: &str, query: &str, max_len: usize) -> (String, u32) {
        // 在原始内容中查找查询词的位置
        // 使用字符索引而不是字节索引来正确处理 UTF-8
        let content_chars: Vec<char> = content.chars().collect();
        let query_chars: Vec<char> = query.chars().collect();

        if query_chars.is_empty() {
            let end = max_len.min(content_chars.len());
            return (format!("{}...", content_chars[..end].iter().collect::<String>()), 0);
        }

        // 找到所有匹配位置
        let mut match_positions: Vec<usize> = Vec::new();
        let mut i = 0;
        while i <= content_chars.len().saturating_sub(query_chars.len()) {
            let mut found = true;
            for j in 0..query_chars.len() {
                if content_chars[i + j] != query_chars[j] {
                    found = false;
                    break;
                }
            }
            if found {
                match_positions.push(i);
                i += query_chars.len(); // 跳过已匹配的部分，避免重复计数
            } else {
                i += 1;
            }
        }

        let match_count = match_positions.len() as u32;

        // 生成 snippet：包含所有匹配位置
        let snippet = if !match_positions.is_empty() {
            // 计算包含所有匹配的范围
            let first_pos = *match_positions.first().unwrap();
            let last_pos = *match_positions.last().unwrap();
            let query_len = query_chars.len();

            // 从第一个匹配前30字符开始，到最后一个匹配结束+30字符
            let start = first_pos.saturating_sub(30);
            let end = (last_pos + query_len + 30).min(content_chars.len());

            let snippet_str: String = content_chars[start..end].iter().collect();

            // 高亮 snippet 中所有匹配的关键词
            let query_in_snippet: String = query_chars.iter().collect();
            let highlighted = snippet_str.replace(&query_in_snippet, &format!("**{}**", query_in_snippet));
            format!("...{}...", highlighted)
        } else {
            let end = max_len.min(content_chars.len());
            format!("{}...", content_chars[..end].iter().collect::<String>())
        };

        (snippet, match_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_search_error_display() {
        let err = SearchError::IoError(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"));
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_search_result_serialization() {
        let result = SearchResult {
            page_id: 1,
            pdf_id: 100,
            folder_id: Some(5),
            page_number: 10,
            filename: "test.pdf".to_string(),
            score: 0.95,
            snippet: "...测试内容...".to_string(),
            match_count: 3,
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: SearchResult = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.page_id, 1);
        assert_eq!(deserialized.pdf_id, 100);
        assert_eq!(deserialized.filename, "test.pdf");
        assert_eq!(deserialized.match_count, 3);
    }

    #[test]
    fn test_generate_snippet_found() {
        let content = "这是一段很长的测试文本，包含一些重要内容，我们希望找到关键词并生成摘要";
        let (snippet, match_count) = SearchService::generate_snippet(content, "关键词", 100);

        assert!(snippet.contains("关键词"));
        assert!(snippet.starts_with("..."));
        assert!(snippet.ends_with("..."));
        // 验证高亮标记
        assert!(snippet.contains("**关键词**"));
        assert_eq!(match_count, 1);
    }

    #[test]
    fn test_generate_snippet_not_found() {
        let content = "这是一段测试文本";
        let (snippet, match_count) = SearchService::generate_snippet(content, "不存在", 10);

        assert!(snippet.ends_with("..."));
        // 按字符数：max_len=10 + "..."；中文按字符截断而非字节
        assert!(snippet.chars().count() <= 10 + 3);
        assert_eq!(match_count, 0);
    }

    #[test]
    fn test_search_service_open() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let result = SearchService::open(&index_path);
        assert!(result.is_ok());

        // 验证目录已创建
        assert!(index_path.exists());
    }

    #[test]
    fn test_index_and_search() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();

        // 索引一个文档
        let result = service.index_page(
            1,
            100,
            Some(5),
            1,
            "测试文档.pdf",
            "这是一份测试文档，包含重要内容。"
        );
        assert!(result.is_ok());

        // 搜索
        let results = service.search("测试", None, 10).unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].page_id, 1);
        assert_eq!(results[0].filename, "测试文档.pdf");
    }

    #[test]
    fn test_search_with_folder_filter() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();

        // 索引两个文档，不同文件夹
        service.index_page(1, 100, Some(1), 1, "doc1.pdf", "测试内容一").unwrap();
        service.index_page(2, 101, Some(2), 1, "doc2.pdf", "测试内容二").unwrap();

        // 搜索文件夹1
        let results = service.search("测试", Some(1), 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_id, 1);

        // 搜索文件夹2
        let results = service.search("测试", Some(2), 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].page_id, 2);
    }

    #[test]
    fn test_delete_pdf() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();

        // 索引文档
        service.index_page(1, 100, None, 1, "test.pdf", "测试内容").unwrap();

        // 验证可以搜索到
        let results = service.search("测试", None, 10).unwrap();
        assert!(!results.is_empty());

        // 删除 PDF
        service.delete_pdf(100).unwrap();

        // 搜索应该返回空（需要重新打开 reader 来看到删除效果）
        service.reader.reload().unwrap();
        let results = service.search("测试", None, 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_chinese_tokenization() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();

        // 索引中文文档
        service.index_page(
            1,
            100,
            None,
            1,
            "中文文档.pdf",
            "自然语言处理是人工智能的重要分支。"
        ).unwrap();

        // 搜索中文关键词
        let results = service.search("自然语言", None, 10).unwrap();
        assert!(!results.is_empty());

        let results = service.search("人工智能", None, 10).unwrap();
        assert!(!results.is_empty());
    }

    /// Q-1 回归：jieba 整词精确匹配曾导致子串查询漏检（`北斗` 查不到「北斗七星」）
    #[test]
    fn test_chinese_substring_query() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();

        // 「北斗七星」在 jieba 中会被切成整词，查询「北斗」必须仍能命中
        service
            .index_page(1, 100, None, 1, "北斗专册.pdf", "北斗七星在夜空中格外明亮。")
            .unwrap();
        service
            .index_page(2, 101, None, 1, "紫微星.pdf", "紫微星垣是另一片星域。")
            .unwrap();

        // 任意长度子串（含跨词边界）都应命中同一篇
        for q in ["北斗", "斗七", "七星", "北斗七星", "夜空"] {
            let hits = service.search(q, None, 10).unwrap();
            assert!(
                hits.iter().any(|h| h.pdf_id == 100),
                "子串查询 '{}' 应命中北斗文档, got {:?}",
                q,
                hits.iter().map(|h| h.pdf_id).collect::<Vec<_>>()
            );
        }

        // 不相关的查询不得误命中
        let miss = service.search("银河", None, 10).unwrap();
        assert!(miss.is_empty(), "不应命中: {:?}", miss);

        // 单字查询仍可用
        let single = service.search("紫", None, 10).unwrap();
        assert!(single.iter().any(|h| h.pdf_id == 101));
    }

    /// 中文/ASCII 混合查询：英文词仍精确、中文子串仍可拆
    #[test]
    fn test_mixed_query_chinese_and_ascii() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");

        let mut service = SearchService::open(&index_path).unwrap();
        service
            .index_page(
                1,
                100,
                None,
                1,
                "mixed.pdf",
                "配置单 NewTokenBeta 已归档到北斗专册",
            )
            .unwrap();

        let hits = service.search("NewTokenBeta", None, 10).unwrap();
        assert_eq!(hits.len(), 1);

        let hits = service.search("Token", None, 10).unwrap();
        assert!(hits.is_empty(), "ASCII 词不匹配子串（未索引 ASCII n-gram）: {:?}", hits);

        let hits = service.search("NewTokenBeta 北斗", None, 10).unwrap();
        assert_eq!(hits.len(), 1, "混合查询应命中");
    }

    #[test]
    fn test_clean_ocr_text() {
        // 中文之间的空格被去除
        assert_eq!(SearchService::clean_ocr_text("奇 安 信 集 团"), "奇安信集团");
        // 英文/数字之间的空格保留
        assert_eq!(SearchService::clean_ocr_text("Hello World 123"), "Hello World 123");
        // 中英边界空格保留（中文之间的空格被去除）
        assert_eq!(SearchService::clean_ocr_text("配置 单 ABC 配置"), "配置单 ABC 配置");
    }

    #[test]
    fn test_split_runs() {
        assert_eq!(
            SearchService::split_runs("北斗ABC七星"),
            vec![
                (true, "北斗".to_string()),
                (false, "ABC".to_string()),
                (true, "七星".to_string()),
            ]
        );
        assert_eq!(SearchService::split_runs(""), Vec::<(bool, String)>::new());
        assert_eq!(
            SearchService::split_runs("NewToken"),
            vec![(false, "NewToken".to_string())]
        );
    }

    // ===== 搜索预览高亮（2026-09-28）：match_page_regions =====

    fn box_(x0: f32, y0: f32, x1: f32, y1: f32, text: &str) -> RegionBox {
        RegionBox { x0, y0, x1, y1, text: text.to_string() }
    }

    /// 单区域命中：子框按字符比例切分且钳位在行框内
    #[test]
    fn test_match_page_regions_sub_rect_by_char_ratio() {
        // 一行10字 "这是一份测试合同文本"，框 x∈[0.1,0.9]
        let regions = vec![box_(0.1, 0.2, 0.9, 0.3, "这是一份测试合同文本")];
        let rects = SearchService::match_page_regions(&regions, "测试");
        assert_eq!(rects.len(), 1, "应命中 1 处");
        let r = rects[0];
        // "测试" 在 10 字中占 [4,6) → x0 = 0.1 + 0.8*0.4 = 0.42, x1 = 0.1 + 0.8*0.6 = 0.58
        assert!((r.x0 - 0.42).abs() < 1e-5, "x0={}", r.x0);
        assert!((r.x1 - 0.58).abs() < 1e-5, "x1={}", r.x1);
        assert_eq!(r.y0, 0.2);
        assert_eq!(r.y1, 0.3);
        assert!(r.x0 >= 0.0 && r.x1 <= 1.0 && r.x0 <= r.x1);
    }

    /// 多区域多命中：顺序 = 阅读顺序，不重叠计数（与 generate_snippet 同口径）
    #[test]
    fn test_match_page_regions_multi_region_order_and_count() {
        let regions = vec![
            box_(0.0, 0.0, 1.0, 0.1, "甲方：北斗科技有限公司"),
            box_(0.0, 0.12, 1.0, 0.22, "乙方：北斗网络科技公司"),
            box_(0.0, 0.24, 1.0, 0.34, "无相关内容"),
        ];
        let rects = SearchService::match_page_regions(&regions, "北斗");
        assert_eq!(rects.len(), 2, "应命中 2 处");
        assert!(rects[0].y0 < rects[1].y0, "顺序应为阅读顺序");
        assert!(rects[0].x0 > 0.0, "北斗不在行首，x0 应 > 区域 x0");

        // 与 generate_snippet 的 match_count 对齐（高亮框数 = 结果列表页内计数）
        let page_text = regions
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let (_, snippet_count) = SearchService::generate_snippet(&page_text, "北斗", 100);
        assert_eq!(rects.len() as u32, snippet_count, "框数应等于 snippet match_count");
    }

    /// OCR 中文逐字空格：clean_ocr_text 口径参与匹配（与索引/snippet 一致）
    #[test]
    fn test_match_page_regions_cleans_ocr_spaces() {
        let regions = vec![box_(0.0, 0.0, 1.0, 0.1, "奇 安 信 集 团")];
        let rects = SearchService::match_page_regions(&regions, "奇安信");
        assert_eq!(rects.len(), 1, "中文间空格应被清洗后命中");
    }

    /// 空 query / 空区域 / 无命中 → 空数组
    #[test]
    fn test_match_page_regions_edge_cases() {
        assert!(SearchService::match_page_regions(&[], "北斗").is_empty());
        let regions = vec![box_(0.0, 0.0, 1.0, 0.1, "随便什么")];
        assert!(SearchService::match_page_regions(&regions, "").is_empty());
        assert!(SearchService::match_page_regions(&regions, "不存在的词").is_empty());
        assert!(SearchService::match_page_regions(&regions, "太长的查询词一定不匹配").is_empty());
    }

    /// 序列化往返：RegionBox ↔ JSON（落库/读库路径）
    #[test]
    fn test_region_box_json_roundtrip() {
        let regions = vec![box_(0.1, 0.2, 0.9, 0.3, "合同文本")];
        let json = serde_json::to_string(&regions).unwrap();
        let back: Vec<RegionBox> = serde_json::from_str(&json).unwrap();
        assert_eq!(regions, back);
    }

    /// NormRect 序列化字段名（前端 TS 接口对齐）
    #[test]
    fn test_norm_rect_serialization() {
        let r = NormRect { x0: 0.1, y0: 0.2, x1: 0.3, y1: 0.4 };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"x0\"") && json.contains("\"y1\""));
        let back: NormRect = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }

    /// P2-1 A/B：仅跳过含中文的整词 token；英文/混合中的非中文整词与基线模式保留。
    #[test]
    fn test_ab_switch_skips_only_chinese_whole_word_tokens() {
        assert!(!should_index_jieba_token("合同", true));
        assert!(!should_index_jieba_token("第3章", true));
        assert!(should_index_jieba_token("contract", true));
        assert!(should_index_jieba_token("123", true));
        assert!(should_index_jieba_token("合同", false));
        assert!(should_index_jieba_token("contract", false));
    }

    /// replace_pages 幂等：同页重复回填不叠加文档数，且内容被覆盖为新值
    #[test]
    fn test_replace_pages_idempotent() {
        let temp_dir = tempdir().unwrap();
        let index_path = temp_dir.path().join("test_index");
        let mut service = SearchService::open(&index_path).unwrap();

        let entry = |content: &str| PageIndexEntry {
            page_id: 7,
            pdf_id: 1,
            folder_id: None,
            page_number: 1,
            filename: "合同.pdf".to_string(),
            content: content.to_string(),
        };

        service.replace_pages(&[entry("第一次识别的合同正文")]).unwrap();
        assert_eq!(service.doc_count(), 1);

        // 再次回填同一页：文档数不变（旧文档被删除，不是追加）
        service.replace_pages(&[entry("第二次修正后的合同正文")]).unwrap();
        assert_eq!(service.doc_count(), 1);

        // 旧内容已不可检索，新内容可检索
        assert!(service.search("第一次", None, 10).unwrap().is_empty());
        assert!(!service.search("第二次", None, 10).unwrap().is_empty());
    }
}