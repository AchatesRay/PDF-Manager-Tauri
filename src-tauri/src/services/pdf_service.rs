use crate::models::PdfType;
use crate::services::native_text::{analyze_native_text, NativeTextMetrics};
use crate::services::page_selector::VisualSignal;
use image::DynamicImage;
use pdfium_render::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::UNIX_EPOCH;
use thiserror::Error;
use tracing::{debug, error, info, warn};

/// 默认最大渲染尺寸
const DEFAULT_MAX_RENDER_DIMENSION: u32 = 2000;

/// 渲染请求超时（秒）：渲染线程若被底层库卡死，调用方最多等待这么久即报错，
/// 避免任务无限悬挂（P0-10 兜底）
const RENDER_TIMEOUT_SECS: u64 = 120;

/// 文档分析单页结果（原生文本 + 视觉体检）。
#[derive(Debug, Clone)]
pub struct NativePageAnalysis {
    /// 1-based 物理页。
    pub page_number: u32,
    pub text: String,
    pub metrics: NativeTextMetrics,
    pub width: f32,
    pub height: f32,
    pub visual: VisualSignal,
    pub label: Option<String>,
}

/// PDF 书签条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkInfo {
    pub title: String,
    /// 1-based 物理页。
    pub page_number: u32,
    /// 0-based 层级深度。
    pub level: u32,
}

/// 一次文档分析结果：逐页原生文本体检 + 书签。
#[derive(Debug, Clone)]
pub struct DocumentAnalysis {
    pub page_count: u32,
    pub pages: Vec<NativePageAnalysis>,
    pub bookmarks: Vec<BookmarkInfo>,
}

/// P1-4：文档分析结果短期 LRU 缓存。
///
/// 导入探测（`include_visual=false`）与索引分析（`include_visual=true`）结果不同，
/// 因此缓存键包含 `include_visual`；同一文件内容未变时重复探测/重建索引可命中，
/// 避免再次打开 PDF 逐页提取原生文本。
const ANALYSIS_CACHE_MAX_ENTRIES: usize = 6;
const ANALYSIS_CACHE_MAX_CHARS: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct AnalysisCacheKey {
    path: String,
    modified_ns: u128,
    size: u64,
    include_visual: bool,
}

struct CachedAnalysis {
    key: AnalysisCacheKey,
    analysis: DocumentAnalysis,
    weight: usize,
}

fn analysis_cache() -> &'static std::sync::Mutex<VecDeque<CachedAnalysis>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<VecDeque<CachedAnalysis>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(VecDeque::new()))
}

fn analysis_cache_key(pdf_path: &Path, include_visual: bool) -> AnalysisCacheKey {
    let (modified_ns, size) = match std::fs::metadata(pdf_path) {
        Ok(meta) => {
            let modified_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (modified_ns, meta.len())
        }
        Err(_) => (0, 0),
    };
    AnalysisCacheKey {
        path: pdf_path.to_string_lossy().to_string(),
        modified_ns,
        size,
        include_visual,
    }
}

fn analysis_weight(analysis: &DocumentAnalysis) -> usize {
    let pages: usize = analysis
        .pages
        .iter()
        .map(|p| {
            p.text.len()
                + p.label.as_ref().map(|l| l.len()).unwrap_or(0)
                + std::mem::size_of::<NativePageAnalysis>()
        })
        .sum();
    let bookmarks: usize = analysis
        .bookmarks
        .iter()
        .map(|b| b.title.len() + std::mem::size_of::<BookmarkInfo>())
        .sum();
    pages + bookmarks + std::mem::size_of::<DocumentAnalysis>()
}

fn analysis_cache_get(key: &AnalysisCacheKey) -> Option<DocumentAnalysis> {
    let mut cache = analysis_cache().lock().ok()?;
    let pos = cache.iter().position(|entry| &entry.key == key)?;
    let entry = cache.remove(pos)?;
    let analysis = entry.analysis.clone();
    cache.push_back(entry);
    Some(analysis)
}

fn analysis_cache_put(key: AnalysisCacheKey, analysis: &DocumentAnalysis) {
    let weight = analysis_weight(analysis);
    if weight > ANALYSIS_CACHE_MAX_CHARS {
        return;
    }
    let Ok(mut cache) = analysis_cache().lock() else {
        return;
    };
    if let Some(pos) = cache.iter().position(|entry| entry.key == key) {
        cache.remove(pos);
    }
    cache.push_back(CachedAnalysis {
        key,
        analysis: analysis.clone(),
        weight,
    });
    loop {
        let total_weight: usize = cache.iter().map(|entry| entry.weight).sum();
        if cache.len() <= ANALYSIS_CACHE_MAX_ENTRIES && total_weight <= ANALYSIS_CACHE_MAX_CHARS {
            break;
        }
        if cache.pop_front().is_none() {
            break;
        }
    }
}

/// 发往唯一 pdfium worker 线程的请求。
///
/// 原生文本/书签/视觉体检必须与渲染共用同一线程：pdfium 二次初始化会永久死锁。
enum PdfWorkerRequest {
    Render {
        path: std::path::PathBuf,
        page_num: u32,
        max_dimension: u32,
        reply: std::sync::mpsc::Sender<Result<DynamicImage, PdfError>>,
    },
    AnalyzeDocument {
        path: std::path::PathBuf,
        include_visual: bool,
        /// P2-2：可选的持久化视觉信号缓存（页号 → 信号）；命中时免去 320px 渲染。
        cached_visuals: Option<HashMap<u32, VisualSignal>>,
        reply: std::sync::mpsc::Sender<Result<DocumentAnalysis, PdfError>>,
    },
}

/// 文档分析超时（秒）：大文档逐页原生文本 + 低分辨率视觉体检可能耗时较长。
const ANALYZE_TIMEOUT_SECS: u64 = 600;

/// 同一会话内连续 panic 达到该次数即熔断（pdfium 线程本地状态可能已不可信）
const RENDER_PANIC_LIMIT: u32 = 2;

/// 熔断提示：直接展示给用户，含可执行动作
const RENDER_STUCK_MSG: &str = "PDF 渲染组件已无响应，请重启应用后重试";

/// 渲染线程实例：唯一持有 pdfium 绑定的线程 + 其健康状态
struct RenderWorker {
    tx: std::sync::mpsc::Sender<PdfWorkerRequest>,
    handle: std::thread::JoinHandle<()>,
    /// 本实例累计捕获的 panic 次数（线程内共享）
    #[allow(dead_code)]
    panics: std::sync::Arc<AtomicU32>,
}

/// 渲染线程槽位（进程级单例，懒初始化）
fn render_worker_slot() -> &'static std::sync::Mutex<Option<RenderWorker>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<RenderWorker>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// 熔断开关：置位后所有渲染立即失败，直到重启（pdfium 卡死无进程内安全恢复手段）
fn render_stuck() -> &'static AtomicBool {
    static STUCK: AtomicBool = AtomicBool::new(false);
    &STUCK
}

fn mark_render_stuck(reason: &str) {
    if !render_stuck().swap(true, Ordering::SeqCst) {
        error!("{} → 渲染组件熔断，后续请求立即失败（需重启应用恢复）", reason);
    }
}

fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

#[cfg(test)]
static TEST_FORCE_PANIC: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static RENDER_STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Error, Debug)]
pub enum PdfError {
    #[error("无法打开PDF: {0}")]
    OpenError(String),
    #[error("渲染页面失败: {0}")]
    RenderError(String),
    #[error("提取文本失败: {0}")]
    TextError(String),
    #[error("IO错误: {0}")]
    IoError(#[from] std::io::Error),
}

/// PDF 服务
///
/// 注意: Pdfium 实例不在结构体中存储，因为 PdfiumLibraryBindings 不是 Send，
/// 无法在多线程环境中共享。每次渲染时创建新的 Pdfium 实例。
pub struct PdfService;

/// 递归遍历书签树（深度来自 first_child 链，层级真实可信）。
/// 限制最大深度与总条目数，防止畸形 PDF 的环形书签导致栈溢出。
fn collect_bookmarks_dfs(
    bookmark: &PdfBookmark<'_>,
    level: u32,
    page_count: u32,
    out: &mut Vec<BookmarkInfo>,
) {
    if level >= 16 || out.len() >= 1000 {
        return;
    }
    if let Some(title) = bookmark.title() {
        let title = title.trim().to_string();
        let page_number = bookmark
            .destination()
            .and_then(|dest| dest.page_index().ok())
            .map(|idx| idx as u32 + 1);
        if !title.is_empty() {
            if let Some(page_number) = page_number {
                if page_number >= 1 && page_number <= page_count {
                    out.push(BookmarkInfo {
                        title,
                        page_number,
                        level,
                    });
                }
            }
        }
    }
    let mut child = bookmark.first_child();
    while let Some(node) = child {
        collect_bookmarks_dfs(&node, level + 1, page_count, out);
        child = node.next_sibling();
    }
}

/// 根据逐页原生文本可用数判定 PDF 类型（纯函数，便于单测与索引管线复用）。
///
/// - 无页面或全部不可用 → 扫描型；
/// - 可用页 ≥ 50% → 文字型；
/// - 部分可用 → 混合型（例如文字正文中插入扫描证书/附件）。
pub fn classify_pdf_type(usable_pages: usize, total_pages: usize) -> PdfType {
    if total_pages == 0 || usable_pages == 0 {
        PdfType::Scanned
    } else if usable_pages * 2 >= total_pages {
        PdfType::Text
    } else {
        PdfType::Mixed
    }
}

impl PdfService {
    pub fn new() -> Result<Self, PdfError> {
        info!("初始化PDF服务");
        Ok(Self)
    }

    /// 创建 Pdfium 实例
    fn create_pdfium() -> Result<Pdfium, PdfError> {
        // 使用系统库绑定
        // 注意: 需要系统上安装 pdfium.dll 或在应用目录中放置该 DLL
        Pdfium::bind_to_system_library()
            .map(|bindings| Pdfium::new(bindings))
            .map_err(|e| {
                error!("Pdfium绑定失败: {}。请确保 pdfium.dll 在系统 PATH 或应用目录中。", e);
                PdfError::RenderError(format!(
                    "无法绑定Pdfium: {}。请确保 pdfium.dll 已安装。",
                    e
                ))
            })
    }

    /// 获取线程本地 Pdfium 实例（每线程绑定一次，避免每页重复 bind）
    ///
    /// PdfiumLibraryBindings 非 Send，故用 thread_local；文档仍按页加载
    /// （PdfDocument 借用 Pdfium 生命周期，无法跨调用缓存）。
    fn with_pdfium<R>(f: impl FnOnce(&Pdfium) -> R) -> Result<R, PdfError> {
        thread_local! {
            static PDFIUM: std::cell::OnceCell<Pdfium> = const { std::cell::OnceCell::new() };
        }

        PDFIUM
            .with(|cell| {
                let pdfium = match cell.get() {
                    Some(p) => p,
                    None => {
                        info!("首次在本线程绑定 Pdfium（thread_local 为空）");
                        let created = Self::create_pdfium()?;
                        info!("Pdfium 绑定成功（本线程）");
                        let _ = cell.set(created);
                        cell.get().expect("OnceCell set just now")
                    }
                };
                Ok(f(pdfium))
            })
    }

    /// 获取 PDF 页数
    pub fn page_count(&self, pdf_path: &Path) -> Result<u32, PdfError> {
        debug!("获取PDF页数: {:?}", pdf_path);

        if !pdf_path.exists() {
            error!("PDF文件不存在: {:?}", pdf_path);
            return Err(PdfError::OpenError(format!("文件不存在: {}", pdf_path.display())));
        }

        let doc = lopdf::Document::load(pdf_path)
            .map_err(|e| {
                error!("加载PDF失败: {:?}, 错误: {}", pdf_path, e);
                PdfError::OpenError(format!("无法加载PDF: {}", e))
            })?;

        let pages = doc.get_pages();
        let count = pages.len() as u32;
        debug!("PDF页数: {} ({:?})", count, pdf_path);
        Ok(count)
    }

    /// 检测 PDF 类型（2026-12-30 改用 pdfium 逐页原生文本体检）。
    ///
    /// 旧实现调用 `pdf-extract` 整本提取文本：部分合同字体 CMap 会触发第三方库
    /// `assert!` 被 catch_unwind 捕获后回退为「扫描型」，造成 13 个实际带文字层的
    /// PDF 被误判为 scanned。改为走唯一 pdfium worker 的 `analyze_document`，
    /// 逐页 `NativeTextMetrics.usable` 统计可用页占比：
    /// - 可用页 ≥ 50% → text；
    /// - 可用页 > 0 但 < 50% → mixed；
    /// - 全部不可用（或分析失败）→ scanned。
    pub fn detect_type(&self, pdf_path: &Path) -> Result<PdfType, PdfError> {
        debug!("检测PDF类型(pdfium): {:?}", pdf_path);

        match self.analyze_document(pdf_path, false) {
            Ok(analysis) => {
                let total = if analysis.page_count > 0 {
                    analysis.page_count as usize
                } else {
                    analysis.pages.len()
                };
                let usable = analysis.pages.iter().filter(|p| p.metrics.usable).count();
                let pdf_type = classify_pdf_type(usable, total);
                info!(
                    "PDF类型: {:?} (原生可用页 {}/{}) - {:?}",
                    pdf_type, usable, total, pdf_path
                );
                Ok(pdf_type)
            }
            Err(e) => {
                warn!("文档分析失败，假定为扫描型: {:?}, 错误: {}", pdf_path, e);
                Ok(PdfType::Scanned)
            }
        }
    }

    /// P1-4：单次 pdfium 打开完成导入所需探测（页数 + PDF 类型）。
    ///
    /// 原导入流程先经 lopdf `get_metadata` 打开一次、再经 pdfium `detect_type`
    /// 打开一次；这里复用 `analyze_document(include_visual=false)` 的结果，
    /// 只打开一次。失败语义保持不变：pdfium 分析失败时假定扫描型，
    /// 但仍用 lopdf 读取页数，lopdf 也失败才使导入失败。
    pub fn probe_document(&self, pdf_path: &Path) -> Result<(PdfMetadata, PdfType), PdfError> {
        debug!("探测PDF文档(pdfium 单次打开): {:?}", pdf_path);

        match self.analyze_document(pdf_path, false) {
            Ok(analysis) => {
                let total = if analysis.page_count > 0 {
                    analysis.page_count as usize
                } else {
                    analysis.pages.len()
                };
                let page_count = if analysis.page_count > 0 {
                    analysis.page_count as i32
                } else {
                    analysis.pages.len() as i32
                };
                let usable = analysis.pages.iter().filter(|p| p.metrics.usable).count();
                let pdf_type = classify_pdf_type(usable, total);
                let file_size = std::fs::metadata(pdf_path)
                    .map(|meta| meta.len() as i64)
                    .unwrap_or(0);
                debug!(
                    "PDF探测完成: pages={}, size={}, type={:?} (原生可用页 {}/{})",
                    page_count, file_size, pdf_type, usable, total
                );
                Ok((PdfMetadata { page_count, file_size }, pdf_type))
            }
            Err(e) => {
                warn!(
                    "pdfium 文档探测失败，回退 lopdf 读取页数并假定为扫描型: {:?}, 错误: {}",
                    pdf_path, e
                );
                let metadata = self.get_metadata(pdf_path)?;
                Ok((metadata, PdfType::Scanned))
            }
        }
    }

    /// 提取 PDF 文本
    ///
    /// P0-8（2026-09-26 真实文件实测）：pdf-extract 0.7.12 对部分真实 PDF 的字体
    /// CMap 会直接 `assert!(name == "Identity-H")` —— **panic 而非返回 Err**，
    /// 沿命令线程传播导致整个应用退出（真实合同导入必现，Phase 5 合成样本不触发）。
    /// 此处用 catch_unwind 兜底：捕获点在 `PdfService` 互斥锁之内、
    /// `detect_type` 的 Err 回退分支之下，panic 不外泄 ⇒ 不毒化锁、应用不退出，
    /// 按「提取失败 → 扫描型」处理（真实合同正是扫描件，语义正确）。
    pub fn extract_text(&self, pdf_path: &Path) -> Result<String, PdfError> {
        debug!("提取PDF文本: {:?}", pdf_path);

        let path_buf = pdf_path.to_path_buf();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pdf_extract::extract_text(&path_buf)
        }));

        match result {
            Ok(Ok(text)) => {
                debug!("文本提取成功: {} 字符", text.len());
                Ok(text)
            }
            Ok(Err(e)) => {
                error!("提取PDF文本失败: {:?}, 错误: {}", pdf_path, e);
                Err(PdfError::TextError(format!("文本提取失败: {}", e)))
            }
            Err(panic_payload) => {
                let msg = panic_payload
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                warn!(
                    "pdf-extract panic 已捕获（第三方库断言，不中断导入）: path={:?}, {}",
                    pdf_path, msg
                );
                Err(PdfError::TextError(format!("文本提取库内部断言: {}", msg)))
            }
        }
    }

    /// 获取 PDF 元信息
    pub fn get_metadata(&self, pdf_path: &Path) -> Result<PdfMetadata, PdfError> {
        debug!("获取PDF元数据: {:?}", pdf_path);

        if !pdf_path.exists() {
            error!("PDF文件不存在: {:?}", pdf_path);
            return Err(PdfError::OpenError(format!("文件不存在: {}", pdf_path.display())));
        }

        let doc = lopdf::Document::load(pdf_path)
            .map_err(|e| {
                error!("加载PDF失败: {:?}, 错误: {}", pdf_path, e);
                PdfError::OpenError(format!("无法加载PDF: {}", e))
            })?;

        let pages = doc.get_pages();
        let file_size = match std::fs::metadata(pdf_path) {
            Ok(meta) => meta.len() as i64,
            Err(e) => {
                warn!("获取文件大小失败: {:?}, 错误: {}", pdf_path, e);
                0
            }
        };

        let metadata = PdfMetadata {
            page_count: pages.len() as i32,
            file_size,
        };

        debug!("PDF元数据: pages={}, size={} bytes", metadata.page_count, metadata.file_size);
        Ok(metadata)
    }

    /// 渲染 PDF 页面为图像（使用默认尺寸）
    ///
    /// 参数:
    /// - pdf_path: PDF 文件路径
    /// - page_num: 页码 (1-indexed, 用户视角)
    ///
    /// 返回:
    /// - 渲染后的图像
    pub fn render_page(&self, pdf_path: &Path, page_num: u32) -> Result<DynamicImage, PdfError> {
        self.render_page_with_limit(pdf_path, page_num, DEFAULT_MAX_RENDER_DIMENSION)
    }

    /// 渲染 PDF 页面为图像（指定最大尺寸）
    ///
    /// 参数:
    /// - pdf_path: PDF 文件路径
    /// - page_num: 页码 (1-indexed, 用户视角)
    /// - max_dimension: 最大尺寸限制（宽度或高度的最大值）
    ///
    /// P0-10：所有渲染经 channel 汇聚到**全进程唯一的渲染线程**执行。
    /// pdfium 的 `Pdfium::new` 每次都会调用 `FPDF_InitLibrary`，而对
    /// 「已初始化且实例仍存活（另一线程 thread_local 持有）」的 pdfium 二次初始化会
    /// **永久死锁**（`test_render_across_threads_no_deadlock` 确定性复现；
    /// 串行命令模型下历史上只有命令线程绑定过，P0-9 工作线程化后立即踩中）。
    /// 单一绑定线程保证全进程只初始化一次；`recv_timeout` 兜底防止调用方无限悬挂。
    /// 渲染请求入口：所有渲染都经全进程唯一线程执行（见上）。
    ///
    /// 健壮性约定（与 P0-10 的死锁约束兼容）：
    /// - 线程内 panic 被 `catch_unwind` 捕获：本次请求报错，线程继续服务；
    /// - 连续 panic 达阈值 → 熔断（pdfium 线程本地状态可能已不可信）；
    /// - 首帧超时（pdfium 卡在某页内部）→ 熔断，后续请求**立即**失败，绝不重建线程：
    ///   旧线程仍存活时，新线程的 `FPDF_InitLibrary` 会永久死锁（P0-10），
    ///   那会把"一次卡死"升级成"死锁 + 卡死"；恢复入口只有重启应用；
    /// - 仅当线程确已退出（通道断 / `is_finished`）时才重建，此时重建安全。
    pub fn render_page_with_limit(&self, pdf_path: &Path, page_num: u32, max_dimension: u32) -> Result<DynamicImage, PdfError> {
        debug!("渲染PDF页面: page={}, path={:?}, max_dimension={}", page_num, pdf_path, max_dimension);

        // 熔断优先：不必再让用户等下一次超时
        if render_stuck().load(Ordering::SeqCst) {
            warn!("渲染组件处于熔断状态，拒绝新请求: page={}, path={:?}", page_num, pdf_path);
            return Err(PdfError::RenderError(RENDER_STUCK_MSG.to_string()));
        }

        if !pdf_path.exists() {
            error!("PDF文件不存在: {:?}", pdf_path);
            return Err(PdfError::RenderError(format!("文件不存在: {}", pdf_path.display())));
        }

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let mut delivered = false;
        for attempt in 1..=2 {
            let sender = Self::worker_sender()?;
            if sender
                .send(PdfWorkerRequest::Render {
                    path: pdf_path.to_path_buf(),
                    page_num,
                    max_dimension,
                    reply: reply_tx.clone(),
                })
                .is_ok()
            {
                delivered = true;
                break;
            }
            warn!("渲染请求发送失败（线程已退出），重建后重试: attempt={}", attempt);
            Self::discard_dead_worker();
        }
        if !delivered {
            error!("渲染线程不可用（重建后仍无法送达）: {:?}", pdf_path);
            return Err(PdfError::RenderError(
                "PDF 渲染组件不可用，请重启应用后重试".to_string(),
            ));
        }

        match reply_rx.recv_timeout(std::time::Duration::from_secs(RENDER_TIMEOUT_SECS)) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                error!("渲染超时({}s): page={}, path={:?}", RENDER_TIMEOUT_SECS, page_num, pdf_path);
                mark_render_stuck(&format!(
                    "渲染超时({}s)，page={}, path={:?}",
                    RENDER_TIMEOUT_SECS, page_num, pdf_path
                ));
                Err(PdfError::RenderError(RENDER_STUCK_MSG.to_string()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                error!("渲染线程在处理期间退出: page={}, path={:?}", page_num, pdf_path);
                Self::discard_dead_worker();
                Err(PdfError::RenderError(
                    "渲染组件已重启，请重试该页".to_string(),
                ))
            }
        }
    }

    /// 文档级分析：逐页原生文本体检 + 书签 + 可选低分辨率视觉信号。
    ///
    /// 与页面渲染共用全进程唯一的 pdfium worker 线程，禁止另起线程 `Pdfium::new`。
    pub fn analyze_document(
        &self,
        pdf_path: &Path,
        include_visual: bool,
    ) -> Result<DocumentAnalysis, PdfError> {
        Self::analyze_document_inner(pdf_path, include_visual, None)
    }

    /// P2-2：索引流程专用——传入持久化视觉信号缓存，文件未变时跳过 320px 视觉体检。
    pub fn analyze_document_with_visual_cache(
        &self,
        pdf_path: &Path,
        cached_visuals: &HashMap<u32, VisualSignal>,
    ) -> Result<DocumentAnalysis, PdfError> {
        Self::analyze_document_inner(pdf_path, true, Some(cached_visuals.clone()))
    }

    fn analyze_document_inner(
        pdf_path: &Path,
        include_visual: bool,
        cached_visuals: Option<HashMap<u32, VisualSignal>>,
    ) -> Result<DocumentAnalysis, PdfError> {
        debug!("分析PDF文档: path={:?}, include_visual={}", pdf_path, include_visual);

        if render_stuck().load(Ordering::SeqCst) {
            return Err(PdfError::RenderError(RENDER_STUCK_MSG.to_string()));
        }
        if !pdf_path.exists() {
            return Err(PdfError::OpenError(format!(
                "文件不存在: {}",
                pdf_path.display()
            )));
        }

        let cache_key = analysis_cache_key(pdf_path, include_visual);
        if let Some(cached) = analysis_cache_get(&cache_key) {
            debug!(
                "文档分析命中缓存: path={:?}, include_visual={}",
                pdf_path, include_visual
            );
            return Ok(cached);
        }

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let mut delivered = false;
        for attempt in 1..=2 {
            let sender = Self::worker_sender()?;
            if sender
                .send(PdfWorkerRequest::AnalyzeDocument {
                    path: pdf_path.to_path_buf(),
                    include_visual,
                    cached_visuals: cached_visuals.clone(),
                    reply: reply_tx.clone(),
                })
                .is_ok()
            {
                delivered = true;
                break;
            }
            warn!("文档分析请求发送失败（线程已退出），重建后重试: attempt={}", attempt);
            Self::discard_dead_worker();
        }
        if !delivered {
            return Err(PdfError::RenderError(
                "PDF 渲染组件不可用，请重启应用后重试".to_string(),
            ));
        }

        match reply_rx.recv_timeout(std::time::Duration::from_secs(ANALYZE_TIMEOUT_SECS)) {
            Ok(Ok(analysis)) => {
                analysis_cache_put(cache_key, &analysis);
                Ok(analysis)
            }
            Ok(Err(e)) => Err(e),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                error!("文档分析超时({}s): path={:?}", ANALYZE_TIMEOUT_SECS, pdf_path);
                mark_render_stuck(&format!(
                    "文档分析超时({}s)，path={:?}",
                    ANALYZE_TIMEOUT_SECS, pdf_path
                ));
                Err(PdfError::RenderError(RENDER_STUCK_MSG.to_string()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Self::discard_dead_worker();
                Err(PdfError::RenderError(
                    "渲染组件已重启，请重试文档分析".to_string(),
                ))
            }
        }
    }

    /// 取得可用的 pdfium 工作线程发送端（必要时懒启动 / 重建已退出的线程）
    fn worker_sender() -> Result<std::sync::mpsc::Sender<PdfWorkerRequest>, PdfError> {
        let mut slot = render_worker_slot()
            .lock()
            .map_err(|e| PdfError::RenderError(format!("渲染线程状态锁失败: {}", e)))?;

        if let Some(worker) = slot.as_ref() {
            if !worker.handle.is_finished() {
                return Ok(worker.tx.clone());
            }
            warn!("pdfium 渲染线程已退出（初始化失败或未捕获 panic），重建");
            *slot = None;
        }

        let worker = Self::spawn_render_worker();
        let tx = worker.tx.clone();
        *slot = Some(worker);
        Ok(tx)
    }

    /// 丢弃已死亡的线程槽位（对端通道已关闭 ⇒ 线程正在收尾；不 join，避免挂住调用方）
    fn discard_dead_worker() {
        if let Ok(mut slot) = render_worker_slot().lock() {
            if let Some(worker) = slot.take() {
                if !worker.handle.is_finished() {
                    warn!("渲染线程仍在退出过程中，已分离旧实例");
                }
            }
        }
    }

    /// 启动唯一的 pdfium 渲染线程
    ///
    /// 每个请求都在 `catch_unwind` 内执行：单页异常不会杀死线程（否则此后所有渲染
    /// 都会报"渲染线程已退出"直到重启）。
    fn spawn_render_worker() -> RenderWorker {
        let (tx, rx) = std::sync::mpsc::channel::<PdfWorkerRequest>();
        let panics = std::sync::Arc::new(AtomicU32::new(0));
        let panics_worker = panics.clone();
        let handle = std::thread::Builder::new()
            .name("pdfium-render".to_string())
            .spawn(move || {
                info!("pdfium 渲染线程启动（全进程唯一 FPDF_InitLibrary 绑定线程）");
                while let Ok(request) = rx.recv() {
                    match request {
                        PdfWorkerRequest::Render {
                            path,
                            page_num,
                            max_dimension,
                            reply,
                        } => {
                            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || Self::render_on_worker_thread(&path, page_num, max_dimension),
                            ));
                            let result = match outcome {
                                Ok(result) => result,
                                Err(payload) => {
                                    let count = panics_worker.fetch_add(1, Ordering::SeqCst) + 1;
                                    error!(
                                        "渲染线程捕获异常（本会话第 {} 次）: page={}, path={:?}, detail={}",
                                        count,
                                        page_num,
                                        path,
                                        panic_detail(payload.as_ref())
                                    );
                                    if count >= RENDER_PANIC_LIMIT {
                                        mark_render_stuck("渲染组件连续异常");
                                    }
                                    Err(PdfError::RenderError(
                                        "该页渲染失败（内部异常），应用仍可继续使用其他页面"
                                            .to_string(),
                                    ))
                                }
                            };
                            let _ = reply.send(result);
                        }
                        PdfWorkerRequest::AnalyzeDocument {
                            path,
                            include_visual,
                            cached_visuals,
                            reply,
                        } => {
                            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || {
                                    Self::analyze_on_worker_thread(
                                        &path,
                                        include_visual,
                                        cached_visuals.as_ref(),
                                    )
                                },
                            ));
                            let result = match outcome {
                                Ok(result) => result,
                                Err(payload) => {
                                    let count = panics_worker.fetch_add(1, Ordering::SeqCst) + 1;
                                    error!(
                                        "分析线程捕获异常（本会话第 {} 次）: path={:?}, detail={}",
                                        count,
                                        path,
                                        panic_detail(payload.as_ref())
                                    );
                                    if count >= RENDER_PANIC_LIMIT {
                                        mark_render_stuck("渲染组件连续异常");
                                    }
                                    Err(PdfError::TextError(
                                        "文档分析失败（内部异常），应用仍可继续使用其他页面"
                                            .to_string(),
                                    ))
                                }
                            };
                            let _ = reply.send(result);
                        }
                    }
                }
                warn!("pdfium 渲染线程退出：请求通道已关闭");
            })
            .expect("启动 pdfium 渲染线程失败");
        RenderWorker { tx, handle, panics }
    }

    /// 渲染线程内部实现（唯一允许绑定/使用 pdfium 的线程）
    fn render_on_worker_thread(
        pdf_path: &Path,
        page_num: u32,
        max_dimension: u32,
    ) -> Result<DynamicImage, PdfError> {
        #[cfg(test)]
        {
            if TEST_FORCE_PANIC.swap(false, Ordering::SeqCst) {
                panic!("测试注入：渲染线程 panic");
            }
        }

        if !pdf_path.exists() {
            error!("PDF文件不存在: {:?}", pdf_path);
            return Err(PdfError::RenderError(format!("文件不存在: {}", pdf_path.display())));
        }

        // 线程本地复用 Pdfium 实例（每线程只 bind 一次）
        // 文档仍按次加载：PdfDocument 借用 Pdfium，无法安全跨调用缓存
        Self::with_pdfium(|pdfium| {
            Self::render_with_pdfium(pdfium, pdf_path, page_num, max_dimension)
        })?
    }

    fn render_with_pdfium(
        pdfium: &Pdfium,
        pdf_path: &Path,
        page_num: u32,
        max_dimension: u32,
    ) -> Result<DynamicImage, PdfError> {
        info!("使用线程本地 Pdfium 实例渲染...");

        // 打开 PDF 文档
        let document = pdfium
            .load_pdf_from_file(pdf_path, None)
            .map_err(|e| {
                error!("加载PDF失败: {:?}, 错误: {}", pdf_path, e);
                PdfError::RenderError(format!("无法加载PDF: {}", e))
            })?;

        // 获取页面 (用户输入是 1-indexed，pdfium 使用 0-indexed)
        let page_index = page_num.saturating_sub(1);
        let total_pages = document.pages().len() as u32;

        if page_index >= total_pages {
            error!("页码超出范围: page={}, total={}", page_num, total_pages);
            return Err(PdfError::RenderError(
                format!("页码 {} 超出范围 (总页数: {})", page_num, total_pages)
            ));
        }

        let page = document
            .pages()
            .get(page_index as u16)
            .map_err(|e| {
                error!("获取页面失败: page={}, 错误: {}", page_num, e);
                PdfError::RenderError(format!("无法获取页面 {}: {}", page_num, e))
            })?;

        // 获取页面原始尺寸
        let page_width = page.width().value as u32;
        let page_height = page.height().value as u32;

        // 计算渲染尺寸，保持宽高比
        let (render_width, render_height) = if page_width > page_height {
            let scale = max_dimension as f64 / page_width as f64;
            let width = max_dimension;
            let height = (page_height as f64 * scale) as u32;
            (width, height)
        } else {
            let scale = max_dimension as f64 / page_height as f64;
            let height = max_dimension;
            let width = (page_width as f64 * scale) as u32;
            (width, height)
        };

        // 渲染配置
        let render_config = PdfRenderConfig::new()
            .set_target_width(render_width as i32)
            .set_maximum_height(render_height as i32);

        debug!("开始渲染页面: page={}, config={}x{}, max_dimension={}", page_num, render_width, render_height, max_dimension);

        // 渲染页面为位图
        let bitmap = page
            .render_with_config(&render_config)
            .map_err(|e| {
                error!("渲染页面失败: page={}, 错误: {}", page_num, e);
                PdfError::RenderError(format!("渲染失败: {}", e))
            })?;

        // 转换为 image::DynamicImage
        let width = bitmap.width() as u32;
        let height = bitmap.height() as u32;
        let pixels = bitmap.as_raw_bytes();

        debug!("位图大小: {}x{}, {} bytes", width, height, pixels.len());

        let buffer = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, pixels.to_vec())
            .ok_or_else(|| {
                error!("创建图像缓冲区失败: {}x{}", width, height);
                PdfError::RenderError("无法创建图像缓冲区".to_string())
            })?;

        info!("页面渲染成功: page={}, size={}x{}", page_num, width, height);
        Ok(image::DynamicImage::ImageRgba8(buffer))
    }

    /// 分析线程内部实现（唯一允许绑定/使用 pdfium 的线程）。
    fn analyze_on_worker_thread(
        pdf_path: &Path,
        include_visual: bool,
        cached_visuals: Option<&HashMap<u32, VisualSignal>>,
    ) -> Result<DocumentAnalysis, PdfError> {
        if !pdf_path.exists() {
            return Err(PdfError::OpenError(format!(
                "文件不存在: {}",
                pdf_path.display()
            )));
        }
        Self::with_pdfium(|pdfium| {
            Self::analyze_with_pdfium(pdfium, pdf_path, include_visual, cached_visuals)
        })?
    }

    fn analyze_with_pdfium(
        pdfium: &Pdfium,
        pdf_path: &Path,
        include_visual: bool,
        cached_visuals: Option<&HashMap<u32, VisualSignal>>,
    ) -> Result<DocumentAnalysis, PdfError> {
        let document = pdfium.load_pdf_from_file(pdf_path, None).map_err(|e| {
            error!("分析PDF失败: {:?}, 错误: {}", pdf_path, e);
            PdfError::OpenError(format!("无法加载PDF: {}", e))
        })?;
        let page_count = document.pages().len() as u32;

        // 书签树：按 first_child / next_sibling 递归 DFS 计算真实层级。
        // 注意不能沿 parent() 链逐级上溯：pdfium-render 的 parent() 只提供一层
        // （返回对象的 parent 字段为 None），上溯会永远停在 level=1。
        let mut bookmarks: Vec<BookmarkInfo> = Vec::new();
        let mut cursor = document.bookmarks().root();
        while let Some(top) = cursor {
            collect_bookmarks_dfs(&top, 0, page_count, &mut bookmarks);
            cursor = top.next_sibling();
        }

        let mut pages: Vec<NativePageAnalysis> = Vec::with_capacity(page_count as usize);
        for idx in 0..page_count {
            let page = document.pages().get(idx as u16).map_err(|e| {
                error!("分析文档时获取页面失败: page={}, 错误={}", idx + 1, e);
                PdfError::TextError(format!("无法获取页面 {}: {}", idx + 1, e))
            })?;

            let label = page.label().map(|s| s.to_string());
            let width = page.width().value;
            let height = page.height().value;

            // 单页文本提取失败不中断整本：该页按无原生文本处理（后续可 OCR）。
            let text = match page.text() {
                Ok(t) => t.all(),
                Err(e) => {
                    warn!("提取页面原生文本失败，按扫描页处理: page={}, {}", idx + 1, e);
                    String::new()
                }
            };
            let metrics = analyze_native_text(&text);

            // 低分辨率视觉体检只对“无可用原生文本”的页做，避免数字版白白多渲染。
            // P2-2：文件未变且持久化缓存命中该页时直接复用，免去重复渲染。
            let visual = if include_visual && !metrics.usable {
                match cached_visuals.and_then(|cache| cache.get(&(idx + 1))) {
                    Some(cached) => *cached,
                    None => Self::measure_page_visual(&page, idx + 1),
                }
            } else {
                VisualSignal::default()
            };

            pages.push(NativePageAnalysis {
                page_number: idx + 1,
                text,
                metrics,
                width,
                height,
                visual,
                label,
            });
        }

        info!(
            "PDF 文档分析完成: pages={}, bookmarks={}, native_usable={}",
            page_count,
            bookmarks.len(),
            pages.iter().filter(|p| p.metrics.usable).count()
        );
        Ok(DocumentAnalysis {
            page_count,
            pages,
            bookmarks,
        })
    }

    /// 以 320px 宽低分辨率渲染页面并统计红/黑像素占比。
    /// 单页渲染失败不中断文档分析，返回零信号。
    fn measure_page_visual(page: &PdfPage<'_>, page_number: u32) -> VisualSignal {
        let config = PdfRenderConfig::new().set_target_width(320);
        match page.render_with_config(&config) {
            Ok(bitmap) => measure_visual_pixels(&bitmap.as_raw_bytes()),
            Err(e) => {
                warn!("视觉体检渲染失败，忽略本页视觉信号: page={}, {}", page_number, e);
                VisualSignal::default()
            }
        }
    }
}

/// 从 RGBA/BGRA 原始像素估算红章与墨迹占比（兼容两种通道顺序）。
fn measure_visual_pixels(pixels: &[u8]) -> VisualSignal {
    let chunks = pixels.chunks_exact(4);
    let total = chunks.len().max(1) as f32;
    let mut red = 0usize;
    let mut ink = 0usize;
    for px in chunks {
        let a = px[3];
        if a == 0 {
            continue;
        }
        let p0 = px[0] as f32;
        let p1 = px[1] as f32;
        let p2 = px[2] as f32;
        let red_a = p0 > 140.0 && p0 > p1 * 1.35 && p0 > p2 * 1.35;
        let red_b = p2 > 140.0 && p2 > p1 * 1.35 && p2 > p0 * 1.35;
        if red_a || red_b {
            red += 1;
            continue;
        }
        let lum = 0.299 * p0 + 0.587 * p1 + 0.114 * p2;
        if lum < 95.0 {
            ink += 1;
        }
    }
    VisualSignal {
        red_ratio: red as f32 / total,
        ink_ratio: ink as f32 / total,
    }
}

#[cfg(test)]
mod visual_tests {
    use super::measure_visual_pixels;

    #[test]
    fn white_page_has_no_ink_or_red() {
        let pixels = vec![255u8; 4 * 100];
        let s = measure_visual_pixels(&pixels);
        assert_eq!(s.ink_ratio, 0.0);
        assert_eq!(s.red_ratio, 0.0);
    }

    #[test]
    fn red_seal_pixels_are_detected_in_rgba_and_bgra() {
        let mut rgba = vec![255u8; 4 * 100];
        rgba[0] = 200;
        rgba[1] = 30;
        rgba[2] = 30;
        let mut bgra = vec![255u8; 4 * 100];
        bgra[0] = 30;
        bgra[1] = 30;
        bgra[2] = 200;
        assert!(measure_visual_pixels(&rgba).red_ratio > 0.0);
        assert!(measure_visual_pixels(&bgra).red_ratio > 0.0);
    }
}

#[derive(Debug, Clone)]
pub struct PdfMetadata {
    pub page_count: i32,
    pub file_size: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时构造一个存在的最小 PDF 文件（用于让请求真正进入渲染线程）
    fn dummy_pdf(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pdfm-render-{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dummy.pdf");
        std::fs::write(&path, b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n").unwrap();
        path
    }

    /// 单页 panic 不应杀死渲染线程：本次报错，下一次请求正常送达
    #[test]
    fn test_render_worker_survives_panic() {
        let _guard = RENDER_STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        render_stuck().store(false, Ordering::SeqCst);

        let pdf = dummy_pdf("panic");
        TEST_FORCE_PANIC.store(true, Ordering::SeqCst);
        let first = PdfService::new()
            .unwrap()
            .render_page_with_limit(&pdf, 1, 200);
        let first_msg = first.err().expect("注入 panic 的请求应返回错误").to_string();
        assert!(first_msg.contains("内部异常"), "unexpected: {}", first_msg);
        assert!(!render_stuck().load(Ordering::SeqCst), "单次 panic 不应熔断");

        // 线程仍存活 → 第二次请求不会返回"内部异常"或"渲染组件不可用"
        let second = PdfService::new()
            .unwrap()
            .render_page_with_limit(&pdf, 1, 200)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(!second.contains("内部异常"), "线程未恢复: {}", second);
        assert!(!second.contains("不可用"), "线程未恢复: {}", second);
    }

    /// 熔断后必须立即失败（不再等 120 秒）
    #[test]
    fn test_render_stuck_fails_fast() {
        let _guard = RENDER_STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pdf = dummy_pdf("stuck");

        mark_render_stuck("测试注入熔断");
        let started = std::time::Instant::now();
        let err = PdfService::new()
            .unwrap()
            .render_page_with_limit(&pdf, 1, 200)
            .expect_err("熔断状态下渲染应失败");
        let elapsed = started.elapsed();

        assert!(err.to_string().contains("重启应用"), "unexpected: {}", err);
        assert!(elapsed < std::time::Duration::from_secs(1), "熔断未生效，耗时 {:?}", elapsed);
        render_stuck().store(false, Ordering::SeqCst);
    }

    #[test]
    fn test_pdf_service_creation() {
        let service = PdfService::new();
        assert!(service.is_ok());
    }

    #[test]
    fn test_pdf_error_display() {
        let err = PdfError::OpenError("test error".to_string());
        assert!(err.to_string().contains("test error"));

        let err = PdfError::TextError("extract failed".to_string());
        assert!(err.to_string().contains("extract failed"));
    }

    #[test]
    fn test_pdf_error_from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let pdf_err: PdfError = io_err.into();
        assert!(matches!(pdf_err, PdfError::IoError(_)));
    }

    #[test]
    fn test_page_count_nonexistent_file() {
        let service = PdfService::new().unwrap();
        let result = service.page_count(Path::new("/nonexistent/path/file.pdf"));
        assert!(result.is_err());
    }

    #[test]
    fn test_classify_pdf_type_thresholds() {
        assert_eq!(classify_pdf_type(0, 0), PdfType::Scanned);
        assert_eq!(classify_pdf_type(0, 10), PdfType::Scanned);
        assert_eq!(classify_pdf_type(1, 10), PdfType::Mixed);
        assert_eq!(classify_pdf_type(4, 10), PdfType::Mixed);
        assert_eq!(classify_pdf_type(5, 10), PdfType::Text);
        assert_eq!(classify_pdf_type(10, 10), PdfType::Text);
    }

    #[test]
    fn test_detect_type_nonexistent_file() {
        let service = PdfService::new().unwrap();
        // 文本提取失败时按设计回退为扫描型（不返回 Err）
        let result = service.detect_type(Path::new("/nonexistent/path/file.pdf"));
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), crate::models::PdfType::Scanned);
    }

    #[test]
    fn test_get_metadata_nonexistent_file() {
        let service = PdfService::new().unwrap();
        let result = service.get_metadata(Path::new("/nonexistent/path/file.pdf"));
        assert!(result.is_err());
    }

    #[test]
    fn test_pdf_metadata_struct() {
        let metadata = PdfMetadata {
            page_count: 10,
            file_size: 1024,
        };

        assert_eq!(metadata.page_count, 10);
        assert_eq!(metadata.file_size, 1024);
    }

    /// P0-8 回归：真实合同 PDF（非 Identity-H 字体 CMap 触发 pdf-extract 断言）
    /// 不得把 panic 传播出来，detect_type 必须正常返回（回退扫描型）。
    /// 仓库未携带样本时跳过（不判失败）。
    #[test]
    fn test_detect_type_real_contract_pdf_no_panic() {
        let first = std::fs::read_dir(Path::new("../PDF file"))
            .ok()
            .and_then(|it| {
                it.filter_map(|e| e.ok()).find(|e| {
                    e.path()
                        .extension()
                        .map_or(false, |x| x.eq_ignore_ascii_case("pdf"))
                })
            });
        let Some(entry) = first else {
            eprintln!("仓库无真实样本（../PDF file），跳过 P0-8 回归");
            return;
        };

        let service = PdfService::new().unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            service.detect_type(&entry.path())
        }));
        assert!(result.is_ok(), "detect_type 不得传播 panic: {:?}", result.err());
        assert!(result.unwrap().is_ok(), "detect_type 必须返回 Ok（提取失败回退扫描型）");
    }

    /// P0-10 取证：pdfium **跨线程二次绑定 + 渲染**是否死锁/panic。
    ///
    /// 生产现象（串行命令模型下从未暴露）：命令线程先绑定并**长期持有**其实例
    /// （thread_local 随线程存活），OCR 工作线程随后 `bind_to_system_library` →
    /// `Pdfium::new` → **第二次 `FPDF_InitLibrary`（对已初始化的 pdfium）→ 永久挂起**
    /// （take6/8 实测：`首次在本线程绑定 Pdfium` 之后再无 `绑定成功`，卡 3 分钟+）。
    ///
    /// 本测试复刻生产时序：线程 A 渲染成功后**保持存活**（等价命令线程），随后
    /// 线程 B 渲染（30s 超时判死锁）。修复（全局唯一渲染线程）后本测试必须通过。
    /// 需要 `../PDF file` 真实样本与 `src-tauri/pdfium.dll`；缺样本时跳过。
    #[test]
    fn test_render_across_threads_no_deadlock() {
        // 测试二进制位于 target/debug/deps：把 pdfium.dll 所在目录塞进 DLL 搜索路径
        let tauri_dir = std::fs::canonicalize(Path::new("..")).unwrap_or_default();
        let path_old = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{};{}", tauri_dir.to_string_lossy(), path_old));

        let pdf = std::fs::read_dir(Path::new("../PDF file"))
            .ok()
            .and_then(|it| {
                it.filter_map(|e| e.ok()).find(|e| {
                    e.path()
                        .extension()
                        .map_or(false, |x| x.eq_ignore_ascii_case("pdf"))
                })
            })
            .map(|e| e.path());
        let Some(pdf) = pdf else {
            eprintln!("仓库无真实样本（../PDF file），跳过 P0-10 取证");
            return;
        };

        fn render_in_thread(pdf: std::path::PathBuf) -> Result<u32, String> {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let svc = match PdfService::new() {
                    Ok(s) => s,
                    Err(e) => { let _ = tx.send(Err(format!("new failed: {}", e))); return; }
                };
                let r = svc
                    .render_page_with_limit(&pdf, 1, 1000)
                    .map(|img| img.width())
                    .map_err(|e| e.to_string());
                let _ = tx.send(r);
            });
            rx.recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| Err("TIMEOUT: 跨线程渲染 30s 未返回（二次 FPDF_InitLibrary 死锁）".to_string()))
        }

        // 场景 1（生产时序）：线程 A 渲染并**长期存活**（park 到测试结束，其
        // thread_local pdfium 实例不销毁 = 命令线程的真实状态），
        // 线程 B 再渲染 —— 旧实现在此挂起（对已初始化 pdfium 的第二次 FPDF_InitLibrary）
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let keep_pdf = pdf.clone();
        let holder = std::thread::spawn(move || {
            let svc = PdfService::new().unwrap();
            let r = svc.render_page_with_limit(&keep_pdf, 1, 1000).map(|i| i.width());
            let _ = done_tx.send(());
            // 保持线程与其实例存活，直到测试发出释放信号
            let _ = release_rx.recv();
            r
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("线程 A（持有存活实例）渲染超时");
        let b = render_in_thread(pdf.clone());
        let _ = release_tx.send(());
        assert!(b.is_ok(), "持有存活实例期间线程 B 渲染失败/死锁: {:?}", b);
        assert!(b.unwrap() > 0, "线程 B 渲染出空图");
        let a = holder.join().unwrap();
        assert!(a.is_ok(), "线程 A 渲染失败: {:?}", a);
        assert!(*a.as_ref().unwrap() > 0, "线程 A 渲染出空图: {:?}", a);

        // 场景 2：并发渲染（两调用线程同时请求）
        let p1 = pdf.clone();
        let p2 = pdf.clone();
        let t1 = std::thread::spawn(move || render_in_thread(p1));
        let b2 = render_in_thread(p2);
        assert!(b2.is_ok(), "并发期间线程渲染失败/死锁: {:?}", b2);
        let a2 = t1.join().unwrap();
        assert!(a2.is_ok(), "并发期间另一线程渲染失败/死锁: {:?}", a2);
    }
}
