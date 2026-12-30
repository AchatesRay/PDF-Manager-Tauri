import { writable, derived } from 'svelte/store';
import type { Folder, PdfInfo, SearchResult, OcrStatus, DownloadProgress, QueueStatus, MatchRect, IndexProgress } from '../api';

export const selectedFolderId = writable<number | null>(null);
export const folders = writable<Folder[]>([]);
export const pdfList = writable<PdfInfo[]>([]);
export const selectedPdfId = writable<number | null>(null);
export const selectedPdfPath = writable<string | null>(null);
export const selectedPdfPageCount = writable<number>(0);
export const searchResults = writable<SearchResult[]>([]);
export const searchQuery = writable('');
// 搜索提交计数：每次执行搜索 +1。SearchResults 据此重置导航并拉取新高亮，
// 替代旧的「结果条数变化」判断（同条数/零结果的新搜索不会刷新的缺陷）
export const searchRevision = writable(0);
export const isLoading = writable(false);
export const showSearchResults = writable(false);

// 搜索结果 → PDF 文件列表的定位请求：置为 pdf id 后，列表滚动到该文件并短暂高亮
// 消费方（PdfList）处理后立即置回 null。
export const revealPdfId = writable<number | null>(null);

// 搜索模式
export type SearchMode = 'content' | 'filename';
export const searchMode = writable<SearchMode>('content');
export const filenameSearchResults = writable<PdfInfo[]>([]);

// 搜索结果跳转页码
export const jumpToPage = writable<number | null>(null);

// 搜索预览高亮：当前搜索在预览页上的命中矩形（0~1 归一化）
// null = 无搜索/已清除；pdfId/page 标识命中所在页，rects 按阅读顺序，
// activeIndex = 结果列表的页内序号（导航切换焦点）
export const pageHighlight = writable<{
  pdfId: number;
  page: number;
  query: string;
  rects: MatchRect[];
  activeIndex: number;
} | null>(null);

// OCR 进度
export interface OcrProgress {
  pdf_id: number;
  current: number;
  total: number;
  status: string;
}
export const ocrProgress = writable<Map<number, OcrProgress>>(new Map());

// 关键页优先索引进度（index-progress 事件）
export const indexProgress = writable<Map<number, IndexProgress>>(new Map());
// 索引状态/覆盖度变化计数：关键页地图等视图据此刷新
export const indexRevision = writable(0);

// 关键页地图弹窗
export const showKeyPageMap = writable(false);
export const keyPageMapPdfId = writable<number | null>(null);

// 搜索覆盖度提示（未扫页导致的漏检风险）
export const searchCoverageNotice = writable<string | null>(null);

// OCR 任务队列
export const ocrQueue = writable<QueueStatus>({ current: null, pending: [] });

// OCR 模型状态
export const ocrModelStatus = writable<OcrStatus | null>(null);
export const ocrDownloadProgress = writable<DownloadProgress | null>(null);
export const isDownloading = writable(false);

export const filteredPdfList = derived(
  [pdfList, selectedFolderId],
  ([$pdfList, $selectedFolderId]) => {
    if ($selectedFolderId === null) {
      return $pdfList;
    }
    return $pdfList.filter(pdf => pdf.folder_id === $selectedFolderId);
  }
);


// 是否显示下载对话框
export const showDownloadDialog = writable(false);

// 统一设置弹窗：开关 + 当前页签
// 开关由 FolderTree 的 ⚙ 按钮驱动，弹窗挂在 App 根部，必须用 store 跨组件传递
export const showSettings = writable(false);
export type SettingsTab = 'general' | 'model' | 'about';
export const settingsTab = writable<SettingsTab>('general');