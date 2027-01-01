<script lang="ts">
  import { renderPdfPage, getPageOcrInfo, type PageOcrInfo } from '../api';
  import { selectedPdfId, jumpToPage, pageHighlight, indexRevision } from '../stores';
  import { onMount, tick } from 'svelte';

  export let pdfPath: string | null = null;
  export let pageCount: number = 0;

  let currentPage = 1;
  let imageSrc: string | null = null;
  let isLoading = false;
  let error: string | null = null;
  let scale = 1.0;
  let fitToWidth = true;
  let containerWidth = 800;
  let imageWidth = 2480;
  let imageHeight = 3508;
  let contentElement: HTMLElement;
  let resizeObserver: ResizeObserver;
  let pendingJumpPage: number | null = null;
  let lastLoadedPdfId: number | null = null;

  // ===== 页面预览缓存（按字节上限 LRU）=====
  // key = pdfId:page:renderDimension；值为 data URL。
  // base64 字符串长度近似字节数（4/3 膨胀），上限 64M 字符 ≈ 64MB 内存。
  const pageCache = new Map<string, string>();
  const PAGE_CACHE_CHAR_LIMIT = 64 * 1024 * 1024;
  let pageCacheChars = 0;

  function pageCacheKey(pdfId: number, page: number, dimension: number): string {
    return `${pdfId}:${page}:${dimension}`;
  }

  function cachePage(key: string, data: string) {
    // LRU：命中已存在则先删再插，维持插入顺序为最近使用
    const existing = pageCache.get(key);
    if (existing !== undefined) {
      pageCacheChars -= existing.length;
      pageCache.delete(key);
    }
    pageCache.set(key, data);
    pageCacheChars += data.length;
    while (pageCacheChars > PAGE_CACHE_CHAR_LIMIT && pageCache.size > 1) {
      const oldest = pageCache.keys().next().value;
      if (oldest === undefined) break;
      const oldValue = pageCache.get(oldest);
      pageCache.delete(oldest);
      if (oldValue !== undefined) pageCacheChars -= oldValue.length;
    }
  }

  // 请求尺寸：容器宽 × DPR × 缩放，256 对齐提升缓存命中，限制在 [1024, 2560]。
  // 后端 max_dimension 约束页面最长边；A4 纵向宽约为最长边的 0.707，故乘 1.4 余量避免发虚。
  function computeRenderDimension(): number {
    const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1;
    const baseWidth = containerWidth > 0 ? containerWidth : 800;
    const zoom = fitToWidth ? 1 : Math.max(scale, 0.5);
    const desired = baseWidth * zoom * dpr * 1.4;
    const quantized = Math.ceil(desired / 256) * 256;
    return Math.max(1024, Math.min(2560, quantized));
  }

  // 渲染请求序号：快速翻页/切文档时丢弃过期响应，避免旧图覆盖当前页
  let renderRequestSeq = 0;
  let lastRequestedDimension = 0;
  let resizeReloadTimer: ReturnType<typeof setTimeout> | null = null;

  $: if ($jumpToPage !== null && $jumpToPage >= 1) {
    pendingJumpPage = $jumpToPage;
    jumpToPage.set(null);
  }

  $: if (pendingJumpPage !== null && pageCount > 0 && pendingJumpPage <= pageCount) {
    currentPage = pendingJumpPage;
    loadPage(currentPage);
    pendingJumpPage = null;
  }

  $: if ($selectedPdfId && $selectedPdfId !== lastLoadedPdfId && pageCount > 0 && pendingJumpPage === null) {
    currentPage = 1;
    // 缓存按字节 LRU 全局管理，切文档不再整份清空，回来后仍可命中
    loadPage(currentPage);
  }

  $: currentScale = fitToWidth && containerWidth > 0 && imageWidth > 0
    ? containerWidth / imageWidth
    : scale;

  function handleImageLoad(e: Event) {
    const img = e.target as HTMLImageElement;
    imageWidth = img.naturalWidth;
    imageHeight = img.naturalHeight;
  }

  function updateContainerWidth() {
    if (contentElement) {
      const newWidth = contentElement.clientWidth - 40;
      if (newWidth > 0 && newWidth !== containerWidth) {
        containerWidth = newWidth;
      }
    }
  }

  onMount(() => {
    updateContainerWidth();

    resizeObserver = new ResizeObserver(() => {
      updateContainerWidth();
      // 视口尺寸变化后按新渲染尺寸重载当前页（防抖，命中缓存则零开销）
      if (fitToWidth && $selectedPdfId) {
        if (resizeReloadTimer) clearTimeout(resizeReloadTimer);
        resizeReloadTimer = setTimeout(() => {
          resizeReloadTimer = null;
          if (computeRenderDimension() !== lastRequestedDimension) {
            void loadPage(currentPage);
          }
        }, 200);
      }
    });

    if (contentElement) {
      resizeObserver.observe(contentElement);
    }

    return () => {
      if (resizeObserver) {
        resizeObserver.disconnect();
      }
      if (resizeReloadTimer) {
        clearTimeout(resizeReloadTimer);
        resizeReloadTimer = null;
      }
    };
  });

  async function loadPage(page: number) {
    if (!$selectedPdfId || page < 1 || page > pageCount) return;

    const pdfId = $selectedPdfId!;
    const dimension = computeRenderDimension();
    const key = pageCacheKey(pdfId, page, dimension);
    const seq = ++renderRequestSeq;

    // 命中缓存：直接展示，不重复调用后端渲染
    const cached = pageCache.get(key);
    if (cached) {
      cachePage(key, cached);
      imageSrc = cached;
      isLoading = false;
      error = null;
      lastLoadedPdfId = pdfId;
      lastRequestedDimension = dimension;
      await tick();
      updateContainerWidth();
      return;
    }

    isLoading = true;
    error = null;
    lastLoadedPdfId = pdfId;
    lastRequestedDimension = dimension;

    try {
      const rendered = await renderPdfPage(pdfId, page, dimension);
      // 期间用户可能已翻页/切文档/再次缩放：丢弃过期响应
      if (seq !== renderRequestSeq) return;
      cachePage(key, rendered);
      imageSrc = rendered;
      await tick();
      if (seq !== renderRequestSeq) return;
      updateContainerWidth();
    } catch (e) {
      if (seq !== renderRequestSeq) return;
      error = '加载页面失败: ' + e;
      imageSrc = null;
    } finally {
      if (seq === renderRequestSeq) {
        isLoading = false;
      }
    }
  }

  /** 本页识别质量（低置信丢弃行数 / 是否存有坐标）；失败静默，不影响预览 */
  let pageOcrInfo: PageOcrInfo | null = null;
  // 以 pdfId:page:indexRevision 为 key 缓存：翻回旧页/未重索引时不重复请求，重索引后自动失效
  const pageOcrInfoCache = new Map<string, PageOcrInfo>();
  const PAGE_OCR_INFO_CACHE_LIMIT = 400;
  let pageOcrInfoRequestSeq = 0;

  function pageOcrInfoKey(pdfId: number, page: number, revision: number): string {
    return `${pdfId}:${page}:${revision}`;
  }

  function readCachedPageOcrInfo(key: string): PageOcrInfo | null {
    const cached = pageOcrInfoCache.get(key);
    if (cached === undefined) return null;
    // LRU 提升
    pageOcrInfoCache.delete(key);
    pageOcrInfoCache.set(key, cached);
    return cached;
  }

  function cachePageOcrInfo(key: string, info: PageOcrInfo) {
    if (pageOcrInfoCache.has(key)) pageOcrInfoCache.delete(key);
    pageOcrInfoCache.set(key, info);
    while (pageOcrInfoCache.size > PAGE_OCR_INFO_CACHE_LIMIT) {
      const oldest = pageOcrInfoCache.keys().next().value;
      if (oldest === undefined) break;
      pageOcrInfoCache.delete(oldest);
    }
  }

  async function refreshPageOcrInfo(revision: number, pdfId: number, page: number) {
    const key = pageOcrInfoKey(pdfId, page, revision);
    const cached = readCachedPageOcrInfo(key);
    if (cached) {
      pageOcrInfo = cached;
      return;
    }

    const seq = ++pageOcrInfoRequestSeq;
    if (pdfId === $selectedPdfId && page === currentPage) {
      pageOcrInfo = null;
    }
    try {
      const info = await getPageOcrInfo(pdfId, page);
      // 期间用户可能已经翻页，丢弃过期响应
      if (seq !== pageOcrInfoRequestSeq) return;
      cachePageOcrInfo(key, info);
      if (pdfId === $selectedPdfId && page === currentPage) {
        pageOcrInfo = info;
      }
    } catch (e) {
      if (seq !== pageOcrInfoRequestSeq) return;
      console.warn('获取页面识别信息失败:', e);
      if (pdfId === $selectedPdfId && page === currentPage) {
        pageOcrInfo = null;
      }
    }
  }

  // 识别质量信息与渲染解耦：页/文档/索引版本变化时刷新（同 key 直接命中缓存）
  $: if ($indexRevision, $selectedPdfId && pageCount > 0 && currentPage >= 1) {
    void refreshPageOcrInfo($indexRevision, $selectedPdfId, currentPage);
  }

  // 识别质量提示（可能漏字）——只统计本次升级后识别过的页
  $: lowConfHint =
    pageOcrInfo && (pageOcrInfo.low_conf ?? 0) > 0
      ? `本页有 ${pageOcrInfo.low_conf} 行文字因识别质量过低未收录，搜索可能搜不到这些文字；可对该文件重新识别`
      : null;

  // 旧数据没有保存文字位置：命中发生在别的页时翻到这里会看不到任何高亮，必须说明原因
  $: noCoordHint =
    pageOcrInfo &&
    pageOcrInfo.ocr_status === 'done' &&
    !pageOcrInfo.has_regions &&
    $pageHighlight &&
    $pageHighlight.pdfId === $selectedPdfId &&
    $pageHighlight.page === currentPage &&
    $pageHighlight.rects.length === 0
      ? '这个文件是较早识别的，没有保存文字位置，预览无法标出命中处；重新识别该文件后即可高亮'
      : null;

  function prevPage() {
    if (currentPage > 1) {
      currentPage--;
      loadPage(currentPage);
    }
  }

  function nextPage() {
    if (currentPage < pageCount) {
      currentPage++;
      loadPage(currentPage);
    }
  }

  function zoomIn() {
    fitToWidth = false;
    scale = Math.min(scale + 0.25, 3.0);
  }

  function zoomOut() {
    fitToWidth = false;
    scale = Math.max(scale - 0.25, 0.25);
  }

  function resetZoom() {
    fitToWidth = false;
    scale = 1.0;
  }

  function fitWidth() {
    fitToWidth = true;
    updateContainerWidth();
  }

  // ===== 搜索预览高亮 =====
  let highlightLayer: HTMLElement | null = null;

  // 仅当高亮数据属于当前展示的 pdf+页时渲染（手动翻页离开命页 → 隐藏，翻回 → 恢复）
  $: activeHighlight =
    $pageHighlight &&
    $pageHighlight.pdfId === $selectedPdfId &&
    $pageHighlight.page === currentPage &&
    $pageHighlight.rects.length > 0
      ? $pageHighlight
      : null;

  // 焦点索引钳位：snippet 计数与区域框数极端不一致时，焦点落到最后一框
  $: activeIdx = activeHighlight
    ? Math.min(Math.max(activeHighlight.activeIndex, 0), activeHighlight.rects.length - 1)
    : -1;

  // 焦点跟随：高亮数据或页变化后，把当前命中框滚入视野
  $: if (activeHighlight, imageSrc) {
    scrollToActiveHighlight(activeHighlight, activeIdx);
  }

  async function scrollToActiveHighlight(hl: typeof activeHighlight, idx: number) {
    if (!hl || idx < 0) return;
    await tick();
    const el = highlightLayer?.querySelector(`.hit[data-idx="${idx}"]`) as HTMLElement | null;
    if (el) {
      el.scrollIntoView({ behavior: 'smooth', block: 'center', inline: 'nearest' });
    }
  }
</script>

<div class="pdf-viewer">
  {#if !pdfPath}
    <div class="placeholder">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
        <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/>
        <polyline points="14 2 14 8 20 8"/>
      </svg>
      <p>选择PDF文件预览</p>
    </div>
  {:else}
    <div class="toolbar">
      <div class="nav">
        <button class="nav-btn" on:click={prevPage} disabled={currentPage <= 1 || isLoading}>
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="15 18 9 12 15 6"/>
          </svg>
        </button>
        <span class="page-info">
          {currentPage} / {pageCount}
        </span>
        <button class="nav-btn" on:click={nextPage} disabled={currentPage >= pageCount || isLoading}>
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="9 18 15 12 9 6"/>
          </svg>
        </button>
      </div>
      <div class="zoom">
        <button class="zoom-btn" on:click={zoomOut} title="缩小">−</button>
        <span class="zoom-level">{Math.round(currentScale * 100)}%</span>
        <button class="zoom-btn" on:click={zoomIn} title="放大">+</button>
        <button class="zoom-btn" on:click={resetZoom} title="100%">100%</button>
        <button class="zoom-btn fit" class:active={fitToWidth} on:click={fitWidth} title="适应窗口">适应</button>
      </div>
    </div>

    {#if lowConfHint || noCoordHint}
      <div class="ocr-hints">
        {#if lowConfHint}
          <p class="hint warn">{lowConfHint}</p>
        {/if}
        {#if noCoordHint}
          <p class="hint info">{noCoordHint}</p>
        {/if}
      </div>
    {/if}

    <div class="content" bind:this={contentElement}>
      {#if isLoading}
        <div class="loading">
          <div class="spinner"></div>
          <p>正在加载页面 {currentPage}...</p>
        </div>
      {:else if error}
        <div class="error">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
            <circle cx="12" cy="12" r="10"/>
            <line x1="12" y1="8" x2="12" y2="12"/>
            <line x1="12" y1="16" x2="12.01" y2="16"/>
          </svg>
          <p>{error}</p>
        </div>
      {:else if imageSrc}
        <div class="image-container">
          <div class="img-wrap">
            <img
              src={imageSrc}
              alt="PDF Page {currentPage}"
              style="width: {imageWidth * currentScale}px;"
              on:load={handleImageLoad}
            />
            {#if activeHighlight}
              <div class="highlight-layer" bind:this={highlightLayer}>
                {#each activeHighlight.rects as rect, i (i)}
                  <div
                    class="hit"
                    class:active={i === activeIdx}
                    data-idx={i}
                    style="left: {rect.x0 * 100}%; top: {rect.y0 * 100}%; width: {(rect.x1 - rect.x0) * 100}%; height: {(rect.y1 - rect.y0) * 100}%;"
                  ></div>
                {/each}
              </div>
            {/if}
          </div>
        </div>
      {:else}
        <div class="placeholder">
          <p>点击PDF文件开始预览</p>
        </div>
      {/if}
    </div>
  {/if}
</div>

<style>
  .pdf-viewer {
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    background: #374151;
  }

  .placeholder, .loading, .error {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    color: #9ca3af;
  }

  .placeholder svg {
    width: 40px;
    height: 40px;
    margin-bottom: 10px;
    opacity: 0.4;
  }

  .placeholder p {
    font-size: 13px;
  }

  .toolbar {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 8px 12px;
    background: #1f2937;
    flex-shrink: 0;
    flex-wrap: wrap;
    gap: 6px;
  }

  .nav {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .ocr-hints {
    flex-shrink: 0;
    padding: 6px 12px;
    background: #1f2937;
    border-top: 1px solid #374151;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .hint {
    margin: 0;
    font-size: 12px;
    line-height: 1.5;
    padding-left: 8px;
    border-left: 3px solid #6b7280;
    color: #d1d5db;
  }

  .hint.warn {
    border-left-color: #f59e0b;
    color: #fcd34d;
  }

  .hint.info {
    border-left-color: #3b82f6;
    color: #bfdbfe;
  }

  .nav-btn {
    width: 26px;
    height: 26px;
    background: #4b5563;
    color: #e5e7eb;
    border: none;
    border-radius: 5px;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    transition: background 0.15s;
    flex-shrink: 0;
  }

  .nav-btn:hover:not(:disabled) {
    background: #6b7280;
  }

  .nav-btn:disabled {
    background: #374151;
    cursor: not-allowed;
    opacity: 0.5;
  }

  .nav-btn svg {
    width: 14px;
    height: 14px;
  }

  .page-info {
    color: #e5e7eb;
    font-size: 12px;
    font-weight: 500;
    min-width: 50px;
    text-align: center;
  }

  .zoom {
    display: flex;
    align-items: center;
    gap: 4px;
    flex-wrap: wrap;
  }

  .zoom-btn {
    padding: 5px 8px;
    background: #4b5563;
    color: #e5e7eb;
    border: none;
    border-radius: 5px;
    font-size: 11px;
    cursor: pointer;
    transition: all 0.15s;
    flex-shrink: 0;
  }

  .zoom-btn:hover {
    background: #6b7280;
  }

  .zoom-btn.active {
    background: var(--accent, #3b82f6);
    color: white;
  }

  .zoom-level {
    color: #9ca3af;
    font-size: 11px;
    min-width: 40px;
    text-align: center;
  }

  .content {
    flex: 1;
    overflow: auto;
    display: flex;
    justify-content: center;
    background: #374151;
  }

  .image-container {
    display: flex;
    justify-content: center;
    align-items: flex-start;
    padding: 20px;
    min-height: 100%;
  }

  .image-container img {
    box-shadow: 0 4px 16px rgba(0,0,0,0.4);
    border-radius: 4px;
  }

  /* 搜索预览高亮：img-wrap 与图片同尺寸，命中超按百分比绝对定位（缩放自动跟随） */
  .img-wrap {
    position: relative;
    display: inline-block;
    line-height: 0;
  }

  .highlight-layer {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }

  .hit {
    position: absolute;
    background: rgba(250, 204, 21, 0.35);   /* 普通命中：半透明黄 */
    border: 1.5px solid rgba(250, 204, 21, 0.9);
    border-radius: 2px;
    box-sizing: border-box;
    transition: background 0.15s, border-color 0.15s;
  }

  .hit.active {
    background: rgba(249, 115, 22, 0.4);    /* 当前命中：橙色加重 */
    border: 2.5px solid #f97316;
    box-shadow: 0 0 6px rgba(249, 115, 22, 0.7);
    z-index: 1;
  }

  .loading {
    background: #374151;
  }

  .spinner {
    width: 28px;
    height: 28px;
    border: 3px solid #4b5563;
    border-top-color: var(--accent, #3b82f6);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
    margin-bottom: 10px;
  }

  @keyframes spin {
    to { transform: rotate(360deg); }
  }

  .error {
    color: #f87171;
    background: #374151;
  }

  .error svg {
    width: 28px;
    height: 28px;
    margin-bottom: 6px;
  }
</style>