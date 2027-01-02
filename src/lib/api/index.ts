import { invoke } from '@tauri-apps/api/core';

export interface Folder {
  id: number;
  name: string;
  parent_id: number | null;
  storage_path: string | null;
  created_at: string;
  updated_at: string;
}

export interface PdfInfo {
  id: number;
  folder_id: number | null;
  filename: string;
  page_count: number;
  pdf_type: 'text' | 'scanned' | 'mixed';
  status: 'pending' | 'processing' | 'done' | 'error';
  progress?: number;
  /** 索引模式：full / key_page / procurement */
  index_mode?: string;
  /** 索引状态：not_started / analyzing / key_pages_ready / procurement_ready / procurement_unlocated / full_ready / partial_error / cancelled ... */
  index_state?: string;
  /** 可搜索页数 */
  indexed_pages?: number;
  /** 关键页数 */
  key_pages?: number;
}

export interface PdfDetail {
  id: number;
  folder_id: number | null;
  filename: string;
  original_path: string;
  storage_path: string;
  file_size: number;
  page_count: number;
  pdf_type: 'text' | 'scanned' | 'mixed';
  status: 'pending' | 'processing' | 'done' | 'error';
  error_message: string | null;
  created_at: string;
  updated_at: string;
}

export interface SearchResult {
  page_id: number;
  pdf_id: number;
  folder_id: number | null;
  page_number: number;
  filename: string;
  score: number;
  snippet: string;
  match_count: number;
}

// Folder APIs
export async function getFolders(): Promise<Folder[]> {
  return invoke('get_folders');
}

export async function createFolder(name: string, parentId?: number, storagePath?: string): Promise<Folder> {
  return invoke('create_folder', { name, parentId, storagePath });
}

export async function renameFolder(id: number, name: string, storagePath?: string): Promise<void> {
  return invoke('rename_folder', { id, name, storagePath });
}

export interface FolderDeleteInfo {
  folder_id: number;
  folder_name: string;
  /** 子树内已登记的 PDF 数量（含所有下级子目录） */
  pdf_count: number;
  /** 子树内子文件夹数量（含多级，不含自身） */
  subfolder_count: number;
  /** 子树内子文件夹最大嵌套深度（直接子文件夹为 1，无子文件夹为 0） */
  max_depth: number;
  /** 物理目录内文件数量（含未登记遗留文件） */
  disk_file_count: number;
  /** 物理目录内子目录数量（含多级） */
  disk_subfolder_count: number;
  /** 物理目录内子目录最大嵌套深度 */
  disk_max_depth: number;
  /** 是否存在任何文件或子文件夹（用于决定是否弹确认） */
  has_content: boolean;
}

/** 删除文件夹前检查内容概览（仅读取，不修改数据） */
export async function getFolderDeleteInfo(id: number): Promise<FolderDeleteInfo> {
  return invoke('get_folder_delete_info', { id });
}

/** 删除文件夹：non-empty 需 confirmed=true；内容移入 Windows 系统回收站 */
export async function deleteFolder(id: number, confirmed = false): Promise<void> {
  return invoke('delete_folder', { id, confirmed });
}

// PDF APIs
export async function addPdf(path: string, folderId?: number): Promise<PdfInfo> {
  return invoke('add_pdf', { path, folderId });
}

/** 导入本地已有 PDF 文件夹的结果 */
export interface FolderImportFailure {
  path: string;
  reason: string;
}

export interface FolderImportReport {
  folder_id: number;
  folder_name: string;
  total_pdfs: number;
  imported: number;
  skipped: string[];
  failed: FolderImportFailure[];
  created_folders: number;
  reused_folder: boolean;
}

/** 导入文件夹进度事件 */
export interface FolderImportProgress {
  current: number;
  total: number;
  filename: string;
  relative_dir: string;
}

/**
 * 导入本地已有 PDF 文件夹。
 * 顶级目录名使用所选文件夹的名称，子目录结构会一并镜像。
 */
export async function importPdfFolder(path: string, parentId?: number): Promise<FolderImportReport> {
  return invoke('import_pdf_folder', { path, parentId });
}

export async function getPdfList(folderId?: number): Promise<PdfInfo[]> {
  return invoke('get_pdf_list', { folderId });
}

export async function deletePdf(pdfId: number): Promise<void> {
  return invoke('delete_pdf', { pdfId });
}

// 批量移动
export interface MoveReport {
  moved: number[];
  skipped: Array<[number, string]>;
}

export async function movePdfs(pdfIds: number[], targetFolderId?: number): Promise<MoveReport> {
  return invoke('move_pdfs', { pdfIds, targetFolderId });
}

export async function getPdfDetail(pdfId: number): Promise<PdfDetail> {
  return invoke('get_pdf_detail', { pdfId });
}

// Search API
export async function search(query: string, folderId?: number): Promise<SearchResult[]> {
  return invoke('search', { query, folderId });
}

/** 覆盖度汇总（关键页优先索引） */
export interface IndexCoverage {
  pdf_id: number;
  filename: string;
  page_count: number;
  index_mode: string;
  index_state: string;
  analysis_version: number;
  total_pages: number;
  indexed_pages: number;
  native_pages: number;
  ocr_pages: number;
  skipped_pages: number;
  pending_scan_pages: number;
  needs_review_pages: number;
  unindexed_pages: number;
  key_pages: number;
  searchable_percent: number;
  ocr_coverage_percent: number;
  notice: string | null;
  /** 采购模式：是否定位到采购段（非采购模式为 null） */
  procurement_located?: boolean | null;
  /** 采购模式：是否因预算上限停止 */
  procurement_budget_limited?: boolean | null;
  /** 采购模式：当前生效的每份最多 OCR 页数（0=不限额） */
  procurement_max_pages?: number | null;
}

export interface IndexProgress {
  pdf_id: number;
  phase: string;
  current: number;
  total: number;
  processed_pages: number;
  total_pages: number;
  status: string;
  message: string | null;
}

export interface KeyPageInfo {
  page_number: number;
  role: string;
  key_score: number;
  reasons: string[];
  is_key: boolean;
  coverage_state: string;
  text_source: string;
  section_path: string | null;
  printed_page: number | null;
  char_count: number;
  preview: string | null;
}

export interface DocNodeInfo {
  id: number;
  parent_id: number | null;
  node_type: string;
  title: string;
  level: number;
  page_start: number | null;
  page_end: number | null;
  printed_page_start: number | null;
}

export interface ProcurementSegmentInfo {
  start_page: number;
  end_page: number;
  kind: string;
  kind_label: string;
  anchor_title: string;
  ocr_pages: number;
}

export interface KeyPageMap {
  pdf_id: number;
  filename: string;
  page_count: number;
  index_mode: string;
  index_state: string;
  coverage: IndexCoverage;
  pages: KeyPageInfo[];
  nodes: DocNodeInfo[];
  procurement_located: boolean | null;
  procurement_budget_limited: boolean | null;
  procurement_max_pages: number | null;
  procurement_segments: ProcurementSegmentInfo[];
}

export interface SupplementPage {
  pdf_id: number;
  page_number: number;
}

export interface ExpandedSearchResponse {
  results: SearchResult[];
  pending_scan_pages: SupplementPage[];
  scan_started: boolean;
  expanded_terms: string[];
  coverage_notice: string | null;
}

/** 启动关键页优先索引（异步，进度通过 index-progress 事件推送） */
export async function startIndex(
  pdfId: number,
  mode: 'auto' | 'key_page' | 'full' | 'procurement' = 'auto',
  force: boolean = false
): Promise<void> {
  return invoke('start_index', { pdfId, mode, force });
}

export async function getIndexCoverage(pdfId: number): Promise<IndexCoverage> {
  return invoke('get_index_coverage', { pdfId });
}

export async function getKeyPageMap(pdfId: number): Promise<KeyPageMap> {
  return invoke('get_key_page_map', { pdfId });
}

export async function setPageKey(pdfId: number, pageNumber: number, isKey: boolean): Promise<void> {
  return invoke('set_page_key', { pdfId, pageNumber, isKey });
}

export async function ocrPage(pdfId: number, pageNumber: number): Promise<void> {
  return invoke('ocr_page', { pdfId, pageNumber });
}

export async function cancelIndexJob(pdfId: number): Promise<boolean> {
  return invoke('cancel_index_job', { pdfId });
}

export async function searchWithExpansion(
  query: string,
  folderId?: number,
  pdfId?: number
): Promise<ExpandedSearchResponse> {
  return invoke('search_with_expansion', { query, folderId, pdfId });
}

export async function searchFilename(query: string, folderId?: number): Promise<PdfInfo[]> {
  return invoke('search_filename', { query, folderId });
}

/** 命中位置的归一化矩形（0~1，相对页面宽高）——搜索预览高亮 */
export interface MatchRect {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}

/** 获取某页命中关键字的归一化矩形（旧数据无坐标返回 []） */
export async function getPageMatches(
  pdfId: number,
  pageNumber: number,
  query: string
): Promise<MatchRect[]> {
  return invoke('get_page_matches', { pdfId, pageNumber, query });
}

/** 某页的识别质量信息 */
export interface PageOcrInfo {
  /** null = 该页还没有识别记录 */
  ocr_status: string | null;
  /** null = 升级前的旧数据，没有记录（不代表没丢字） */
  low_conf: number | null;
  /** 是否保存了可高亮的坐标（旧数据为 false） */
  has_regions: boolean;
}

export async function getPageOcrInfo(
  pdfId: number,
  pageNumber: number
): Promise<PageOcrInfo> {
  return invoke('get_page_ocr_info', { pdfId, pageNumber });
}

// OCR API
export interface OcrStatus {
  available: boolean;
  models_ready: boolean;
  missing_files: string[];
  models_dir: string;
  /** 当前启用的模型（null = 已禁用） */
  active_model: string | null;
}

export interface DownloadProgress {
  file: string;
  current: number;
  total: number;
}

export interface DownloadGuide {
  name: string;
  url: string;
  size: string;
}

export async function getOcrStatus(): Promise<OcrStatus> {
  return invoke('get_ocr_status');
}

export async function refreshOcrStatus(): Promise<OcrStatus> {
  return invoke('refresh_ocr_status');
}

export async function getOcrDownloadGuide(modelType?: string): Promise<DownloadGuide[]> {
  return invoke('get_ocr_download_guide', { modelType });
}

export async function downloadOcrModels(modelType?: string): Promise<void> {
  return invoke('download_ocr_models', { modelType });
}

// 模型管理面板
export interface ModelFileInfo {
  name: string;
  url: string;
  size: number;
  downloaded: boolean;
}

export interface ModelOverview {
  model_type: string;
  label: string;
  files: ModelFileInfo[];
  ready: boolean;
  is_active: boolean;
  models_dir: string;
}

export async function getModelOverview(): Promise<ModelOverview[]> {
  return invoke('get_model_overview');
}

/** 启用 modelType；传 null 禁用当前模型 */
export async function setActiveModel(modelType: string | null): Promise<OcrStatus> {
  return invoke('set_active_model', { modelType });
}

export async function cancelOcrDownload(): Promise<void> {
  return invoke('cancel_ocr_download');
}

export async function startOcr(pdfId: number, force: boolean = false): Promise<void> {
  return invoke('start_ocr', { pdfId, force });
}

// Queue API
export interface QueueStatus {
  current: number | null;
  pending: Array<{ pdf_id: number; created_at: string }>;
}

export async function getOcrQueueStatus(): Promise<QueueStatus> {
  return invoke('get_ocr_queue_status');
}

export async function cancelOcrTask(pdfId: number): Promise<boolean> {
  return invoke('cancel_ocr_task', { pdfId });
}

export interface MemoryInfo {
  total: number;
  available: number;
  used_percent: number;
}

export async function getMemoryInfo(): Promise<MemoryInfo> {
  return invoke('get_memory_info');
}

// Settings API
export type PreprocessMode = 'auto' | 'off' | 'on';

export interface AppSettings {
  data_dir: string;
  log_dir: string;
  pdf_reader_path: string | null;
  ocr_max_image_dimension: number;
  ocr_preprocess_mode: PreprocessMode;
}

export async function getSettings(): Promise<AppSettings> {
  return invoke('get_settings');
}

export interface DataDirMigrateProgress {
  phase: string;
  current_file: string | null;
  copied_files: number;
  total_files: number;
  copied_bytes: number;
  total_bytes: number;
  status: 'running' | 'done' | 'error' | string;
  message: string | null;
}

export async function setDataDir(path: string): Promise<void> {
  return invoke('set_data_dir', { path });
}

export async function resetDataDir(): Promise<string> {
  return invoke('reset_data_dir');
}

export async function setPdfReader(path: string | null): Promise<void> {
  return invoke('set_pdf_reader', { path });
}

export async function setOcrMaxImageDimension(dimension: number): Promise<void> {
  return invoke('set_ocr_max_image_dimension', { dimension });
}

export async function setOcrPreprocessMode(mode: PreprocessMode): Promise<void> {
  return invoke('set_ocr_preprocess_mode', { mode });
}

export async function openPdfExternally(pdfPath: string): Promise<void> {
  return invoke('open_pdf_externally', { pdfPath });
}

// PDF Preview API
export type PdfRenderFormat = 'png' | 'jpeg';

/**
 * 渲染指定页为 data URL。
 * maxDimension 按页面最长边限制（后端默认 2000，范围 512~3072），
 * format 默认 png 以保持文字清晰。
 */
export async function renderPdfPage(
  pdfId: number,
  pageNum: number,
  maxDimension?: number,
  format: PdfRenderFormat = 'png'
): Promise<string> {
  return invoke('render_pdf_page', { pdfId, pageNum, maxDimension, format });
}

// Watermark API（独立水印处理窗口使用）
export interface WatermarkCandidate {
  id: string;
  kind: 'text' | 'artifact' | 'annotation' | 'xobject' | 'image' | string;
  label: string;
  detail: string;
  pages: number[];
  occurrences: number;
  confidence: number;
  auto_selected: boolean;
  removable: boolean;
}

export interface WatermarkReport {
  pdf_id: number;
  filename: string;
  page_count: number;
  candidates: WatermarkCandidate[];
  ignored_count: number;
  notes: string[];
}

export interface IgnoredWatermark {
  pdf_id: number;
  candidate_id: string;
  kind: string;
  label: string;
  filename: string;
  created_at: string;
}

export interface WatermarkRemovalResult {
  pdf_id: number;
  removed_candidates: number;
  removed_occurrences: number;
  modified_pages: number;
  cleared_index_pages: number;
  warnings: string[];
}

export async function openWatermarkWindow(): Promise<void> {
  return invoke('open_watermark_window');
}

export async function detectWatermarks(pdfId: number): Promise<WatermarkReport> {
  return invoke('detect_watermarks', { pdfId });
}

export async function removeWatermarks(
  pdfId: number,
  candidateIds: string[]
): Promise<WatermarkRemovalResult> {
  return invoke('remove_watermarks', { pdfId, candidateIds });
}

export async function ignoreWatermark(
  pdfId: number,
  candidateId: string,
  kind: string,
  label: string
): Promise<void> {
  return invoke('ignore_watermark', { pdfId, candidateId, kind, label });
}

export async function unignoreWatermark(pdfId: number, candidateId: string): Promise<void> {
  return invoke('unignore_watermark', { pdfId, candidateId });
}

/** 忽略整个 PDF：以后扫描跳过该文件，不再提醒其中的任何水印 */
export async function ignoreWatermarkPdf(pdfId: number, label: string): Promise<void> {
  return invoke('ignore_watermark_pdf', { pdfId, label });
}

/** 恢复整个 PDF 的水印提醒（同时清除该 PDF 的候选忽略记录） */
export async function unignoreWatermarkPdf(pdfId: number): Promise<void> {
  return invoke('unignore_watermark_pdf', { pdfId });
}

export async function listIgnoredWatermarks(): Promise<IgnoredWatermark[]> {
  return invoke('list_ignored_watermarks');
}
