<script lang="ts">
  import { onDestroy } from 'svelte';
  import {
    showKeyPageMap,
    keyPageMapPdfId,
    indexProgress,
    indexRevision,
    selectedPdfId,
    jumpToPage,
  } from '../stores';
  import {
    getKeyPageMap,
    setPageKey,
    ocrPage,
    startIndex,
    cancelIndexJob,
  } from '../api';
  import type { KeyPageMap, KeyPageInfo, ProcurementSegmentInfo } from '../api';

  let map: KeyPageMap | null = null;
  let selected: KeyPageInfo | null = null;
  let loading = false;
  let error = '';
  let notice = '';
  let lastPdfId = -1;
  let lastRevision = -1;

  $: currentProgress = map ? $indexProgress.get(map.pdf_id) : undefined;

  $: if ($showKeyPageMap && $keyPageMapPdfId !== null) {
    const pid = $keyPageMapPdfId;
    const rev = $indexRevision;
    if (pid !== lastPdfId || rev !== lastRevision) {
      if (pid !== lastPdfId) {
        // 切换 PDF：清掉上一个文档的选中页与内容，避免闪旧数据
        selected = null;
        map = null;
        notice = '';
      }
      lastPdfId = pid;
      lastRevision = rev;
      void load(pid);
    }
  }

  async function load(pdfId: number) {
    loading = true;
    error = '';
    try {
      const res = await getKeyPageMap(pdfId);
      map = res;
      if (selected) {
        selected = res.pages.find(p => p.page_number === selected!.page_number) ?? null;
      }
    } catch (e) {
      error = String(e);
      map = null;
    } finally {
      loading = false;
    }
  }

  function close() {
    showKeyPageMap.set(false);
    // 下次打开同一 PDF 也重新拉取（期间可能有补扫/索引完成）
    lastPdfId = -1;
    lastRevision = -1;
  }

  function selectPage(page: KeyPageInfo) {
    selected = page;
    notice = '';
  }

  async function toggleKey() {
    if (!map || !selected) return;
    try {
      await setPageKey(map.pdf_id, selected.page_number, !selected.is_key);
      notice = selected.is_key ? `已取消第 ${selected.page_number} 页的关键页标记` : `已标记第 ${selected.page_number} 页为关键页`;
      await load(map.pdf_id);
    } catch (e) {
      notice = '更新失败: ' + e;
    }
  }

  async function scanSelected() {
    if (!map || !selected) return;
    try {
      await ocrPage(map.pdf_id, selected.page_number);
      notice = `已提交第 ${selected.page_number} 页补扫，完成后地图自动刷新`;
    } catch (e) {
      notice = '补扫失败: ' + e;
    }
  }

  async function start(mode: 'auto' | 'key_page' | 'full' | 'procurement', force: boolean) {
    if (!map) return;
    try {
      await startIndex(map.pdf_id, mode, force);
      notice =
        mode === 'full'
          ? '已启动全量索引（后台执行）'
          : mode === 'procurement'
            ? '已启动采购内容索引（后台执行）'
            : '已启动自动索引（后台执行）';
    } catch (e) {
      notice = '启动失败: ' + e;
    }
  }

  function selectSegment(seg: ProcurementSegmentInfo) {
    if (!map) return;
    const page =
      map.pages.find(
        p => p.page_number >= seg.start_page && p.page_number <= seg.end_page && p.coverage_state === 'ocr'
      ) ?? map.pages.find(p => p.page_number === seg.start_page);
    if (page) selectPage(page);
  }

  async function cancel() {
    if (!map) return;
    try {
      const ok = await cancelIndexJob(map.pdf_id);
      notice = ok ? '已请求取消，将在当前页处理完成后停止' : '当前没有运行中的索引任务';
    } catch (e) {
      notice = '取消失败: ' + e;
    }
  }

  function jumpTo(page: KeyPageInfo) {
    if (!map) return;
    selectedPdfId.set(map.pdf_id);
    jumpToPage.set(page.page_number);
    showKeyPageMap.set(false);
  }

  function coverageLabel(state: string): string {
    switch (state) {
      case 'native': return '原生文本';
      case 'ocr': return 'OCR 已识别';
      case 'pending_scan': return '待补扫';
      case 'skipped': return '已跳过';
      case 'needs_review': return '需复核';
      default: return '未索引';
    }
  }

  function stateLabel(state: string): string {
    switch (state) {
      case 'not_started': return '未开始';
      case 'analyzing': return '分析中';
      case 'key_pages_processing': return '关键页处理中';
      case 'key_pages_ready': return '关键页就绪';
      case 'procurement_processing': return '采购内容处理中';
      case 'procurement_ready': return '采购内容就绪';
      case 'procurement_unlocated': return '未定位采购段';
      case 'full_processing': return '全量处理中';
      case 'full_ready': return '全量就绪';
      case 'partial_error': return '部分完成';
      case 'cancelled': return '已取消';
      default: return state;
    }
  }

  function modeLabel(mode: string): string {
    switch (mode) {
      case 'full': return '全量';
      case 'procurement': return '采购内容（按段）';
      default: return '关键页优先';
    }
  }

  function phaseLabel(phase: string): string {
    switch (phase) {
      case 'procurement_processing': return '采购内容定位/识别';
      case 'key_pages_processing': return '关键页处理';
      case 'full_processing': return '全量处理';
      case 'supplement': return '单页补扫';
      default: return phase;
    }
  }

  function reasonLabel(reason: string): string {
    switch (reason) {
      case 'procurement_budget_cap': return '已达采购预算上限';
      case '非采购页': return '非采购页（采购模式）';
      case '采购段待补扫': return '采购段待补扫';
      default:
        if (reason.startsWith('采购段:')) return '采购段：' + reason.slice(4);
        if (reason.startsWith('锚点:')) return '锚点：' + reason.slice(3);
        return reason;
    }
  }

  function roleLabel(role: string): string {
    switch (role) {
      case 'cover': return '封面';
      case 'toc': return '目录';
      case 'body': return '正文';
      case 'signature': return '签章';
      case 'attachment': return '附件';
      case 'appendix': return '附录';
      default: return '未知';
    }
  }

  function formatPercent(v: number): string {
    return `${Math.round(v * 10) / 10}%`;
  }

  onDestroy(() => {
    map = null;
    selected = null;
  });
</script>

{#if $showKeyPageMap}
  <div class="map-overlay" role="presentation" on:click|self={close}>
    <div class="map-dialog" role="dialog" aria-modal="true" aria-label="关键页地图">
      <div class="map-head">
        <div>
          <h3>关键页地图</h3>
          {#if map}
            <div class="map-sub">
              <span class="filename" title={map.filename}>{map.filename}</span>
              <span class="state-tag">{stateLabel(map.index_state)}</span>
              <span class="state-tag">{modeLabel(map.index_mode)}</span>
            </div>
          {/if}
        </div>
        <div class="head-actions">
          <button class="btn" on:click={() => start('auto', false)}>自动索引</button>
          <button class="btn" on:click={() => start('full', true)}>全量重索引</button>
          <button class="btn warn" on:click={cancel}>取消任务</button>
          <button class="btn close" on:click={close}>关闭</button>
        </div>
      </div>

      {#if loading}
        <div class="map-empty">加载中...</div>
      {:else if error}
        <div class="map-empty error">{error}</div>
      {:else if map}
        <div class="coverage-bar">
          <div class="cov-item"><b>{map.coverage.indexed_pages}/{map.coverage.total_pages}</b><span>可搜索页</span></div>
          <div class="cov-item"><b>{formatPercent(map.coverage.searchable_percent)}</b><span>覆盖率</span></div>
          <div class="cov-item native"><b>{map.coverage.native_pages}</b><span>原生文本</span></div>
          <div class="cov-item ocr"><b>{map.coverage.ocr_pages}</b><span>OCR 已识别</span></div>
          <div class="cov-item pending"><b>{map.coverage.pending_scan_pages}</b><span>待补扫</span></div>
          <div class="cov-item skipped"><b>{map.coverage.skipped_pages}</b><span>已跳过</span></div>
          <div class="cov-item key"><b>{map.coverage.key_pages}</b><span>关键页</span></div>
        </div>

        {#if map.coverage.notice}
          <div class="notice">{map.coverage.notice}</div>
        {/if}
        {#if map.index_mode === 'procurement' && map.index_state === 'procurement_unlocated'}
          <div class="notice procurement-banner">
            <span>未定位到采购内容段（报价/清单表或技术规范），扫描页尚未 OCR。可直接全量 OCR，或先在左侧页面“标记关键页”再逐页补扫。</span>
            <div class="banner-actions">
              <button class="btn primary" on:click={() => start('full', false)}>全量 OCR</button>
              <button class="btn" on:click={() => start('procurement', false)}>重新定位采购段</button>
            </div>
          </div>
        {:else if map.index_mode === 'procurement' && map.procurement_budget_limited && map.coverage.pending_scan_pages > 0}
          <div class="notice procurement-banner">
            <span>已识别 {map.procurement_segments.length} 个采购段；受每份最多 {map.procurement_max_pages ?? '—'} 页预算限制，仍有 {map.coverage.pending_scan_pages} 个扫描页待补扫。</span>
            <div class="banner-actions">
              <button class="btn primary" on:click={() => start('procurement', false)}>继续识别剩余页面</button>
              <button class="btn" on:click={() => start('full', true)}>全量重索引</button>
            </div>
          </div>
        {/if}
        {#if currentProgress && (currentProgress.status === 'processing' || currentProgress.status === 'analyzing')}
          <div class="progress-line">
            {phaseLabel(currentProgress.phase)} · {currentProgress.current}/{currentProgress.total} · 已可搜索 {currentProgress.processed_pages}/{currentProgress.total_pages}
          </div>
        {/if}
        {#if notice}
          <div class="notice action-notice">{notice}</div>
        {/if}

        <div class="map-body">
          <div class="pages-pane">
            {#if map.index_mode === 'procurement' && map.procurement_segments.length > 0}
              <div class="pane-title">采购段（{map.procurement_segments.length}）</div>
              <div class="segments-list">
                {#each map.procurement_segments as seg}
                  <button class="segment-row" on:click={() => selectSegment(seg)} title={seg.anchor_title}>
                    <span class="seg-kind">{seg.kind_label}</span>
                    <span class="seg-title">{seg.anchor_title}</span>
                    <span class="seg-range">p.{seg.start_page}–{seg.end_page} · {seg.ocr_pages} 页</span>
                  </button>
                {/each}
              </div>
            {/if}
            <div class="pane-title">页面覆盖度（{map.pages.length} 页）</div>
            <div class="page-grid">
              {#each map.pages as page (page.page_number)}
                <button
                  class="page-chip cov-{page.coverage_state}"
                  class:is-key={page.is_key}
                  class:selected={selected?.page_number === page.page_number}
                  title={`第 ${page.page_number} 页 · ${roleLabel(page.role)} · ${coverageLabel(page.coverage_state)}${page.is_key ? ' · 关键页' : ''}`}
                  on:click={() => selectPage(page)}
                >
                  {page.page_number}
                </button>
              {/each}
            </div>

            {#if map.nodes.length > 0}
              <div class="pane-title nodes-title">章节结构（{map.nodes.length}）</div>
              <div class="nodes-list">
                {#each map.nodes as node (node.id)}
                  <div class="node-row" style="padding-left: {Math.min(node.level, 5) * 12 + 8}px">
                    <span class="node-title">{node.title}</span>
                    {#if node.page_start}
                      <span class="node-page">p.{node.page_start}</span>
                    {/if}
                  </div>
                {/each}
              </div>
            {/if}
          </div>

          <div class="detail-pane">
            {#if selected}
              <div class="detail-title">第 {selected.page_number} 页</div>
              <div class="detail-row"><span>角色</span><b>{roleLabel(selected.role)}</b></div>
              <div class="detail-row"><span>覆盖度</span><b>{coverageLabel(selected.coverage_state)}</b></div>
              <div class="detail-row"><span>文字来源</span><b>{selected.text_source === 'none' ? '无' : selected.text_source === 'native' ? '原生文本' : 'OCR'}</b></div>
              <div class="detail-row"><span>关键页</span><b>{selected.is_key ? '是' : '否'}</b></div>
              <div class="detail-row"><span>重要度</span><b>{Math.round(selected.key_score)}</b></div>
              {#if selected.printed_page}
                <div class="detail-row"><span>印刷页码</span><b>{selected.printed_page}</b></div>
              {/if}
              {#if selected.section_path}
                <div class="detail-row"><span>章节</span><b>{selected.section_path}</b></div>
              {/if}
              {#if selected.reasons.length > 0}
                <div class="detail-row"><span>原因</span><b>{selected.reasons.map(reasonLabel).join('、')}</b></div>
              {/if}
              <div class="detail-row"><span>字数</span><b>{selected.char_count}</b></div>
              {#if selected.preview}
                <div class="preview">{selected.preview}{selected.char_count > 120 ? '…' : ''}</div>
              {/if}
              <div class="detail-actions">
                <button class="btn" on:click={() => jumpTo(selected)}>查看此页</button>
                <button class="btn" on:click={toggleKey}>{selected.is_key ? '取消关键页' : '标记关键页'}</button>
                {#if selected.coverage_state !== 'native' && selected.coverage_state !== 'ocr'}
                  <button class="btn primary" on:click={scanSelected}>补扫此页</button>
                {/if}
              </div>
            {:else}
              <div class="detail-empty">点击左侧页面方块查看详情、标记关键页或按需补扫。</div>
            {/if}
          </div>
        </div>
      {/if}
    </div>
  </div>
{/if}

<style>
  .map-overlay {
    position: fixed;
    inset: 0;
    background: rgba(15, 23, 42, 0.45);
    z-index: 1000;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
  }

  .map-dialog {
    width: min(1080px, 96vw);
    height: min(760px, 92vh);
    background: var(--bg-secondary, #fff);
    border-radius: 10px;
    box-shadow: 0 20px 50px rgba(15, 23, 42, 0.3);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .map-head {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: 12px;
    padding: 14px 16px;
    border-bottom: 1px solid var(--border, #e5e7eb);
  }

  .map-head h3 {
    font-size: 15px;
    margin-bottom: 4px;
  }

  .map-sub {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 11px;
    color: var(--text-secondary, #6b7280);
  }

  .map-sub .filename {
    max-width: 380px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .state-tag {
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--bg-tertiary, #f5f7f9);
    border: 1px solid var(--border, #e5e7eb);
  }

  .head-actions {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    justify-content: flex-end;
  }

  .btn {
    padding: 5px 10px;
    border-radius: 6px;
    border: 1px solid var(--border, #e5e7eb);
    background: var(--bg-secondary, #fff);
    color: var(--text-primary, #1f2937);
    font-size: 11px;
    cursor: pointer;
  }

  .btn:hover {
    border-color: var(--accent, #3b82f6);
    color: var(--accent, #3b82f6);
  }

  .btn.primary {
    background: var(--accent, #3b82f6);
    border-color: var(--accent, #3b82f6);
    color: #fff;
  }

  .btn.warn {
    color: #b45309;
  }

  .coverage-bar {
    display: flex;
    flex-wrap: wrap;
    gap: 0;
    padding: 8px 16px;
    border-bottom: 1px solid var(--border-light, #f3f4f6);
    background: var(--bg-primary, #fafbfc);
  }

  .cov-item {
    display: flex;
    flex-direction: column;
    min-width: 84px;
    padding: 2px 12px 2px 0;
    font-size: 11px;
    color: var(--text-secondary, #6b7280);
  }

  .cov-item b {
    font-size: 14px;
    color: var(--text-primary, #1f2937);
  }

  .cov-item.native b { color: #047857; }
  .cov-item.ocr b { color: #1d4ed8; }
  .cov-item.pending b { color: #b45309; }
  .cov-item.skipped b { color: #6b7280; }
  .cov-item.key b { color: #7c3aed; }

  .notice {
    padding: 6px 16px;
    font-size: 11px;
    color: #92400e;
    background: #fffbeb;
    border-bottom: 1px solid #fde68a;
  }

  .action-notice {
    color: #1e40af;
    background: #eff6ff;
    border-bottom-color: #bfdbfe;
  }

  .procurement-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
    color: #92400e;
    background: #fffbeb;
  }

  .banner-actions {
    display: flex;
    gap: 6px;
    flex-shrink: 0;
  }

  .segments-list {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-bottom: 12px;
  }

  .segment-row {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    padding: 5px 8px;
    border: 1px solid var(--border, #e5e7eb);
    border-radius: 6px;
    background: var(--bg-secondary, #fff);
    color: var(--text-primary, #1f2937);
    font-size: 11px;
    text-align: left;
    cursor: pointer;
  }

  .segment-row:hover {
    border-color: var(--accent, #3b82f6);
  }

  .seg-kind {
    flex-shrink: 0;
    padding: 1px 6px;
    border-radius: 999px;
    background: #dbeafe;
    color: #1e40af;
  }

  .seg-title {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .seg-range {
    flex-shrink: 0;
    color: var(--text-muted, #6b7280);
  }

  .progress-line {
    padding: 6px 16px;
    font-size: 11px;
    color: #1d4ed8;
    background: #eff6ff;
    border-bottom: 1px solid #bfdbfe;
  }

  .map-body {
    flex: 1;
    min-height: 0;
    display: flex;
  }

  .pages-pane {
    flex: 1;
    min-width: 0;
    overflow-y: auto;
    padding: 12px 16px;
    border-right: 1px solid var(--border, #e5e7eb);
  }

  .pane-title {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-primary, #1f2937);
    margin-bottom: 8px;
  }

  .nodes-title {
    margin-top: 16px;
  }

  .segments-list + .pane-title {
    margin-top: 2px;
  }

  .page-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
  }

  .page-chip {
    width: 34px;
    height: 26px;
    border-radius: 4px;
    border: 1px solid transparent;
    font-size: 10px;
    cursor: pointer;
    color: #374151;
    background: #f3f4f6;
  }

  .page-chip.cov-native { background: #d1fae5; color: #065f46; }
  .page-chip.cov-ocr { background: #dbeafe; color: #1e40af; }
  .page-chip.cov-pending_scan { background: #fef3c7; color: #92400e; }
  .page-chip.cov-skipped { background: #f3f4f6; color: #6b7280; }
  .page-chip.cov-needs_review { background: #fee2e2; color: #991b1b; }
  .page-chip.is-key { border-color: #7c3aed; font-weight: 700; box-shadow: inset 0 0 0 1px #7c3aed; }
  .page-chip.selected { outline: 2px solid var(--accent, #3b82f6); outline-offset: 1px; }

  .nodes-list {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .node-row {
    display: flex;
    justify-content: space-between;
    gap: 8px;
    font-size: 11px;
    padding: 3px 0;
    border-bottom: 1px dashed var(--border-light, #f3f4f6);
  }

  .node-title {
    color: var(--text-primary, #1f2937);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .node-page {
    color: var(--text-muted, #9ca3af);
    flex-shrink: 0;
  }

  .detail-pane {
    width: 300px;
    flex-shrink: 0;
    padding: 12px 16px;
    overflow-y: auto;
    font-size: 12px;
  }

  .detail-title {
    font-size: 14px;
    font-weight: 600;
    margin-bottom: 10px;
  }

  .detail-row {
    display: flex;
    justify-content: space-between;
    gap: 10px;
    padding: 4px 0;
    border-bottom: 1px solid var(--border-light, #f3f4f6);
    color: var(--text-secondary, #6b7280);
  }

  .detail-row b {
    color: var(--text-primary, #1f2937);
    font-weight: 500;
    text-align: right;
    word-break: break-all;
  }

  .preview {
    margin-top: 10px;
    padding: 8px;
    border-radius: 6px;
    background: var(--bg-tertiary, #f5f7f9);
    font-size: 11px;
    line-height: 1.6;
    color: var(--text-secondary, #6b7280);
    max-height: 150px;
    overflow-y: auto;
    white-space: pre-wrap;
  }

  .detail-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 12px;
  }

  .detail-empty, .map-empty {
    padding: 30px 16px;
    text-align: center;
    color: var(--text-muted, #9ca3af);
    font-size: 12px;
  }

  .map-empty.error {
    color: var(--error, #ef4444);
  }
</style>
