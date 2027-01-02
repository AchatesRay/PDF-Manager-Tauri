<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    detectWatermarks,
    getFolders,
    getPdfList,
    ignoreWatermark,
    ignoreWatermarkPdf,
    listIgnoredWatermarks,
    removeWatermarks,
    renderPdfPage,
    unignoreWatermark,
    unignoreWatermarkPdf,
  } from '../api';
  import type {
    Folder,
    IgnoredWatermark,
    WatermarkCandidate,
    WatermarkReport,
  } from '../api';
  import { getCurrentWindow } from '@tauri-apps/api/window';

  type CandidateRow = WatermarkCandidate & { checked: boolean };

  interface FileRow {
    pdfId: number;
    filename: string;
    folderPath: string;
    pageCount: number;
    candidates: CandidateRow[];
    notes: string[];
    expanded: boolean;
    processing: boolean;
    error: string;
    message: string;
  }

  interface ScanFailure {
    pdfId: number;
    filename: string;
    reason: string;
  }

  interface PreviewCandidate {
    id: string;
    kind: string;
    label: string;
    detail: string;
    pages: number[];
  }

  let rows: FileRow[] = [];
  let failures: ScanFailure[] = [];
  let scannedHints = 0;
  let scanning = false;
  let scanDone = false;
  let scanTotal = 0;
  let scanCurrent = 0;
  let scanCurrentName = '';
  let scanRun = 0;

  let processing = false;
  let processingText = '';
  let confirmOpen = false;

  let banner = '';
  let bannerKind: 'info' | 'success' | 'error' = 'info';
  let showFailures = false;

  let folderPathMap: Record<number, string> = {};

  // ===== 已忽略水印（持久化，以后扫描不再提醒） =====
  let ignoredList: IgnoredWatermark[] = [];
  let ignoredOpen = false;
  let restoringKey = '';
  let ignoringIds: Record<string, boolean> = {};
  let ignoringPdfIds: Record<number, boolean> = {};

  // ===== PDF 页面预览 =====
  let previewPdfId: number | null = null;
  let previewPdfName = '';
  let previewPage = 1;
  let previewPageCount = 0;
  let previewCandidate: PreviewCandidate | null = null;
  let previewImage: string | null = null;
  let previewLoading = false;
  let previewError = '';
  let previewSeq = 0;
  let lightboxOpen = false;

  const PREVIEW_CACHE_LIMIT = 12;
  const previewCache = new Map<string, string>();

  $: totalCandidates = rows.reduce((sum, row) => sum + row.candidates.length, 0);
  $: selectedCandidateCount = rows.reduce(
    (sum, row) => sum + row.candidates.filter((c) => c.checked).length,
    0
  );
  $: selectedFileCount = rows.filter((row) => row.candidates.some((c) => c.checked)).length;
  $: selectedRows = rows.filter((row) => row.candidates.some((c) => c.checked));

  function errText(e: unknown): string {
    if (typeof e === 'string') return e;
    if (e && typeof e === 'object' && 'message' in e) {
      return String((e as { message: unknown }).message);
    }
    return String(e);
  }

  function candidateKey(pdfId: number, candidateId: string): string {
    return `${pdfId}:${candidateId}`;
  }

  function isPdfIgnoreItem(item: IgnoredWatermark): boolean {
    return item.kind === 'pdf' || item.candidate_id === '__pdf__';
  }

  function ignoredItemKey(item: IgnoredWatermark): string {
    return isPdfIgnoreItem(item) ? `pdf:${item.pdf_id}` : candidateKey(item.pdf_id, item.candidate_id);
  }

  // ===== 预览缓存与渲染 =====
  function previewKey(pdfId: number, page: number): string {
    return `${pdfId}:${page}`;
  }

  function readPreviewCache(key: string): string | null {
    const hit = previewCache.get(key);
    if (hit === undefined) return null;
    previewCache.delete(key);
    previewCache.set(key, hit);
    return hit;
  }

  function writePreviewCache(key: string, data: string) {
    previewCache.delete(key);
    previewCache.set(key, data);
    while (previewCache.size > PREVIEW_CACHE_LIMIT) {
      const oldest = previewCache.keys().next().value;
      if (oldest === undefined) break;
      previewCache.delete(oldest);
    }
  }

  function resetPreview() {
    previewSeq += 1;
    previewPdfId = null;
    previewPdfName = '';
    previewPage = 1;
    previewPageCount = 0;
    previewCandidate = null;
    previewImage = null;
    previewLoading = false;
    previewError = '';
    lightboxOpen = false;
  }

  function syncPreviewWithRows() {
    if (previewPdfId === null) return;
    const row = rows.find((r) => r.pdfId === previewPdfId);
    if (!row) {
      resetPreview();
      return;
    }
    const pc = previewCandidate;
    if (pc && !row.candidates.some((c) => c.id === pc.id)) {
      previewCandidate = null;
    }
  }

  async function loadPreview(pdfId: number, page: number) {
    const seq = ++previewSeq;
    previewPage = page;
    previewLoading = true;
    previewError = '';
    const key = previewKey(pdfId, page);
    const cached = readPreviewCache(key);
    if (cached) {
      previewImage = cached;
      previewLoading = false;
      return;
    }
    previewImage = null;
    try {
      const data = await renderPdfPage(pdfId, page, 2000, 'jpeg');
      if (seq !== previewSeq) return;
      writePreviewCache(key, data);
      previewImage = data;
    } catch (e) {
      if (seq !== previewSeq) return;
      previewError = '预览渲染失败：' + errText(e);
    } finally {
      if (seq === previewSeq) {
        previewLoading = false;
      }
    }
  }

  function openPreview(row: FileRow, c: CandidateRow, page?: number) {
    if (processing || row.processing) return;
    const pages = c.pages && c.pages.length > 0 ? c.pages : [1];
    previewPdfId = row.pdfId;
    previewPdfName = row.filename;
    previewPageCount = Math.max(1, row.pageCount);
    previewCandidate = {
      id: c.id,
      kind: c.kind,
      label: c.label,
      detail: c.detail,
      pages,
    };
    const requested = page ?? pages[0] ?? 1;
    const target = Math.min(Math.max(1, requested), previewPageCount);
    void loadPreview(row.pdfId, target);
  }

  function goPreviewPage(page: number) {
    if (previewPdfId === null) return;
    const next = Math.min(Math.max(1, page), Math.max(1, previewPageCount));
    if (next === previewPage && previewImage) return;
    void loadPreview(previewPdfId, next);
  }

  function prevPreviewPage() {
    goPreviewPage(previewPage - 1);
  }

  function nextPreviewPage() {
    goPreviewPage(previewPage + 1);
  }

  // ===== 已忽略水印 =====
  async function loadIgnored() {
    try {
      ignoredList = await listIgnoredWatermarks();
    } catch {
      // 读取忽略列表失败不阻断扫描
    }
  }

  function openIgnoredModal() {
    if (processing) return;
    void loadIgnored();
    ignoredOpen = true;
  }

  async function ignoreCandidate(row: FileRow, c: CandidateRow) {
    if (processing || row.processing) return;
    const key = candidateKey(row.pdfId, c.id);
    if (ignoringIds[key]) return;
    ignoringIds = { ...ignoringIds, [key]: true };
    try {
      await ignoreWatermark(row.pdfId, c.id, c.kind, c.label);
      rows = rows
        .map((r) =>
          r.pdfId === row.pdfId
            ? { ...r, candidates: r.candidates.filter((x) => x.id !== c.id) }
            : r
        )
        .filter((r) => r.candidates.length > 0);
      if (previewPdfId === row.pdfId && previewCandidate?.id === c.id) {
        previewCandidate = null;
      }
      await loadIgnored();
      bannerKind = 'info';
      banner = `已忽略「${c.label || kindLabel(c.kind)}」：以后扫描不再提醒，可在摘要栏「已忽略 ${ignoredList.length}」中恢复。`;
    } catch (e) {
      bannerKind = 'error';
      banner = '忽略失败：' + errText(e);
    } finally {
      const next = { ...ignoringIds };
      delete next[key];
      ignoringIds = next;
    }
  }

  async function ignorePdf(row: FileRow) {
    if (processing || row.processing || scanning || ignoringPdfIds[row.pdfId]) return;
    ignoringPdfIds = { ...ignoringPdfIds, [row.pdfId]: true };
    try {
      const label = `整个 PDF（原 ${row.candidates.length} 个候选水印）`;
      await ignoreWatermarkPdf(row.pdfId, label);
      rows = rows.filter((r) => r.pdfId !== row.pdfId);
      if (previewPdfId === row.pdfId) {
        resetPreview();
      }
      await loadIgnored();
      bannerKind = 'info';
      banner = `已忽略整个 PDF「${row.filename}」：以后扫描不再提醒，可在摘要栏「已忽略 ${ignoredList.length}」中恢复。`;
    } catch (e) {
      bannerKind = 'error';
      banner = '忽略整个 PDF 失败：' + errText(e);
    } finally {
      const next = { ...ignoringPdfIds };
      delete next[row.pdfId];
      ignoringPdfIds = next;
    }
  }

  async function restoreIgnored(item: IgnoredWatermark) {
    const key = ignoredItemKey(item);
    if (restoringKey) return;
    restoringKey = key;
    const wholePdf = isPdfIgnoreItem(item);
    try {
      if (wholePdf) {
        await unignoreWatermarkPdf(item.pdf_id);
        ignoredList = ignoredList.filter((x) => x.pdf_id !== item.pdf_id);
      } else {
        await unignoreWatermark(item.pdf_id, item.candidate_id);
        ignoredList = ignoredList.filter(
          (x) => !(x.pdf_id === item.pdf_id && x.candidate_id === item.candidate_id)
        );
      }
      bannerKind = 'info';
      banner = wholePdf
        ? `已恢复整个 PDF「${item.filename || `PDF #${item.pdf_id}`}」的水印提醒，重新扫描时会再次列出。`
        : `已恢复「${item.label || kindLabel(item.kind)}」的提醒，重新扫描时会再次列出。`;
      if (scanDone && !scanning) {
        await recheckPdfAfterRestore(item.pdf_id);
      }
    } catch (e) {
      bannerKind = 'error';
      banner = '恢复失败：' + errText(e);
    } finally {
      restoringKey = '';
    }
  }

  async function recheckPdfAfterRestore(pdfId: number) {
    try {
      const report = await detectWatermarks(pdfId);
      if (report.candidates.length === 0) return;
      const existing = rows.find((r) => r.pdfId === pdfId);
      if (existing) {
        rows = rows.map((r) =>
          r.pdfId === pdfId
            ? {
                ...r,
                candidates: report.candidates.map((c) => ({ ...c, checked: c.auto_selected })),
                notes: report.notes ?? [],
                pageCount: report.page_count,
                expanded: true,
                error: '',
              }
            : r
        );
        return;
      }
      const pdfs = await getPdfList();
      const pdf = pdfs.find((p) => p.id === pdfId);
      if (!pdf) return;
      rows = [
        ...rows,
        reportToRow(report, pdf.id, pdf.filename, folderPathFor(pdf.folder_id)),
      ];
    } catch {
      // 重新检测失败不阻断恢复操作，用户可点重新扫描
    }
  }

  function buildFolderPaths(folders: Folder[]) {
    const map: Record<number, Folder> = {};
    for (const f of folders) map[f.id] = f;
    const cache: Record<number, string> = {};
    const resolvePath = (id: number | null | undefined, depth = 0): string => {
      if (id === null || id === undefined || depth > 32) return '';
      if (cache[id] !== undefined) return cache[id];
      const f = map[id];
      if (!f) return '';
      const parent = resolvePath(f.parent_id, depth + 1);
      const path = parent ? `${parent} / ${f.name}` : f.name;
      cache[id] = path;
      return path;
    };
    for (const f of folders) resolvePath(f.id);
    folderPathMap = cache;
  }

  function folderPathFor(folderId: number | null | undefined): string {
    if (folderId === null || folderId === undefined) return '根目录';
    return folderPathMap[folderId] ?? `文件夹 #${folderId}`;
  }

  function kindLabel(kind: string): string {
    switch (kind) {
      case 'text':
        return '文字水印';
      case 'artifact':
        return '水印图层';
      case 'annotation':
        return '批注 / 图章';
      case 'xobject':
        return '窗体水印';
      case 'image':
        return '图片水印';
      case 'pdf':
        return '整个 PDF';
      default:
        return '水印';
    }
  }

  function pagesSummary(pages: number[]): string {
    if (!pages || pages.length === 0) return '未记录页码';
    const shown = pages.slice(0, 6).join(', ');
    return pages.length > 6 ? `第 ${shown} 等 ${pages.length} 页` : `第 ${shown} 页`;
  }

  function confidenceLabel(confidence: number): string {
    if (confidence >= 0.9) return '高置信';
    if (confidence >= 0.75) return '较高';
    if (confidence >= 0.65) return '中等';
    return '建议复核';
  }

  function confidenceClass(confidence: number): string {
    if (confidence >= 0.9) return 'high';
    if (confidence >= 0.75) return 'mid';
    return 'low';
  }

  function reportToRow(report: WatermarkReport, pdfId: number, filename: string, folderPath: string): FileRow {
    return {
      pdfId,
      filename: report.filename || filename,
      folderPath,
      pageCount: report.page_count,
      candidates: report.candidates.map((c) => ({ ...c, checked: c.auto_selected })),
      notes: report.notes ?? [],
      expanded: true,
      processing: false,
      error: '',
      message: '',
    };
  }

  async function scanAll() {
    if (scanning || processing) return;
    scanRun += 1;
    const run = scanRun;
    scanning = true;
    scanDone = false;
    resetPreview();
    rows = [];
    failures = [];
    scannedHints = 0;
    banner = '';
    showFailures = false;
    scanTotal = 0;
    scanCurrent = 0;
    scanCurrentName = '';

    try {
      const [pdfs, folders] = await Promise.all([getPdfList(), getFolders()]);
      if (run !== scanRun) return;
      buildFolderPaths(folders);
      scanTotal = pdfs.length;
      if (pdfs.length === 0) {
        scanDone = true;
        return;
      }

      for (let i = 0; i < pdfs.length; i++) {
        if (run !== scanRun) return;
        const pdf = pdfs[i];
        scanCurrent = i;
        scanCurrentName = pdf.filename;
        try {
          const report = await detectWatermarks(pdf.id);
          if (run !== scanRun) return;
          if (report.candidates.length > 0) {
            rows = [
              ...rows,
              reportToRow(report, pdf.id, pdf.filename, folderPathFor(pdf.folder_id)),
            ];
          } else if (report.ignored_count === 0 && report.notes.some((n) => n.includes('大幅页面图像'))) {
            scannedHints += 1;
          }
        } catch (e) {
          if (run !== scanRun) return;
          failures = [
            ...failures,
            { pdfId: pdf.id, filename: pdf.filename, reason: errText(e) },
          ];
        }
        scanCurrent = i + 1;
      }
      scanCurrent = pdfs.length;
      scanDone = true;
      if (scannedHints > 0) {
        bannerKind = 'info';
        banner =
          `已扫描 ${pdfs.length} 个 PDF：列出 ${rows.length} 个带可删除水印的文档；` +
          `另有 ${scannedHints} 个文档检测到大幅页面图像，若水印已与扫描图片合并则只提示、不擦除。`;
      }
    } catch (e) {
      if (run !== scanRun) return;
      bannerKind = 'error';
      banner = '扫描失败：' + errText(e);
      scanDone = true;
    } finally {
      if (run === scanRun) {
        scanning = false;
        scanCurrentName = '';
      }
    }
  }

  function stopScan() {
    if (!scanning) return;
    scanRun += 1;
    scanning = false;
    scanDone = true;
    scanCurrentName = '';
    bannerKind = 'info';
    banner = `已停止扫描（已检查 ${scanCurrent}/${scanTotal} 个文件，已列出的结果保留）。`;
  }

  function toggleExpand(pdfId: number) {
    rows = rows.map((r) =>
      r.pdfId === pdfId ? { ...r, expanded: !r.expanded } : r
    );
  }

  function toggleCandidate(pdfId: number, candidateId: string) {
    if (processing) return;
    rows = rows.map((r) =>
      r.pdfId !== pdfId
        ? r
        : {
            ...r,
            candidates: r.candidates.map((c) =>
              c.id === candidateId ? { ...c, checked: !c.checked } : c
            ),
          }
    );
  }

  function toggleAllForRow(pdfId: number, checked: boolean) {
    if (processing) return;
    rows = rows.map((r) =>
      r.pdfId !== pdfId
        ? r
        : { ...r, candidates: r.candidates.map((c) => ({ ...c, checked })) }
    );
  }

  function onRowAllChange(pdfId: number, event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    toggleAllForRow(pdfId, input.checked);
  }

  function selectAll(checked: boolean) {
    if (processing) return;
    rows = rows.map((r) => ({
      ...r,
      candidates: r.candidates.map((c) => ({ ...c, checked })),
    }));
  }

  function rowAllChecked(row: FileRow): boolean {
    return row.candidates.length > 0 && row.candidates.every((c) => c.checked);
  }

  async function rescanRow(row: FileRow) {
    if (scanning || processing || row.processing) return;
    rows = rows.map((r) =>
      r.pdfId === row.pdfId ? { ...r, processing: true, error: '', message: '' } : r
    );
    try {
      const report = await detectWatermarks(row.pdfId);
      if (report.candidates.length === 0) {
        rows = rows.filter((r) => r.pdfId !== row.pdfId);
        bannerKind = 'info';
        banner = `${row.filename} 已未发现可删除的水印，已从列表移除。`;
        return;
      }
      rows = rows.map((r) =>
        r.pdfId === row.pdfId
          ? {
              ...r,
              candidates: report.candidates.map((c) => ({ ...c, checked: c.auto_selected })),
              notes: report.notes ?? [],
              pageCount: report.page_count,
              processing: false,
              error: '',
              message: '',
              expanded: true,
            }
          : r
      );
    } catch (e) {
      rows = rows.map((r) =>
        r.pdfId === row.pdfId
          ? { ...r, processing: false, error: '重新识别失败：' + errText(e) }
          : r
      );
    }
    syncPreviewWithRows();
  }

  function openConfirm() {
    if (scanning || processing || selectedCandidateCount === 0) return;
    banner = '';
    confirmOpen = true;
  }

  function closeConfirm() {
    if (!processing) confirmOpen = false;
  }

  async function confirmRemove() {
    if (processing) return;
    confirmOpen = false;
    processing = true;
    banner = '';

    const targets = rows
      .map((row) => ({
        pdfId: row.pdfId,
        filename: row.filename,
        ids: row.candidates.filter((c) => c.checked).map((c) => c.id),
      }))
      .filter((t) => t.ids.length > 0);

    let okFiles = 0;
    let failFiles = 0;
    let removedOccurrences = 0;
    let warningCount = 0;

    for (let i = 0; i < targets.length; i++) {
      const target = targets[i];
      processingText = `正在处理（${i + 1}/${targets.length}）：${target.filename}`;
      rows = rows.map((r) =>
        r.pdfId === target.pdfId ? { ...r, processing: true, error: '', message: '' } : r
      );

      try {
        const res = await removeWatermarks(target.pdfId, target.ids);
        okFiles += 1;
        removedOccurrences += res.removed_occurrences;
        warningCount += res.warnings.length;

        let report: WatermarkReport;
        try {
          report = await detectWatermarks(target.pdfId);
        } catch (re) {
          rows = rows.map((r) =>
            r.pdfId === target.pdfId
              ? {
                  ...r,
                  processing: false,
                  candidates: [],
                  error: `已删除 ${target.ids.length} 项，但复检失败：${errText(re)}。请点击“重新扫描”确认结果。`,
                }
              : r
          );
          continue;
        }

        if (report.candidates.length === 0) {
          rows = rows.filter((r) => r.pdfId !== target.pdfId);
        } else {
          const msg =
            `已删除 ${res.removed_occurrences} 处水印` +
            (res.cleared_index_pages > 0 ? `，已清理 ${res.cleared_index_pages} 页旧索引` : '') +
            (res.warnings.length > 0 ? `（${res.warnings.length} 条警告）` : '');
          rows = rows.map((r) =>
            r.pdfId === target.pdfId
              ? {
                  ...r,
                  candidates: report.candidates.map((c) => ({ ...c, checked: c.auto_selected })),
                  notes: report.notes ?? [],
                  pageCount: report.page_count,
                  processing: false,
                  message: msg,
                  error: '',
                  expanded: true,
                }
              : r
          );
        }
      } catch (e) {
        failFiles += 1;
        rows = rows.map((r) =>
          r.pdfId === target.pdfId
            ? {
                ...r,
                processing: false,
                error: '删除失败（原文件未改动）：' + errText(e),
              }
            : r
        );
      }
    }

    processing = false;
    processingText = '';
    bannerKind = failFiles > 0 ? 'info' : 'success';
    banner =
      `处理完成：成功 ${okFiles} 个文件，失败 ${failFiles} 个；共删除 ${removedOccurrences} 处水印` +
      (warningCount > 0 ? `，产生 ${warningCount} 条警告` : '') +
      '。';
    syncPreviewWithRows();
  }

  async function closeWindow() {
    if (processing) return;
    try {
      await getCurrentWindow().close();
    } catch {
      try {
        window.close();
      } catch {
        /* ignore */
      }
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key !== 'Escape') return;
    if (lightboxOpen) {
      lightboxOpen = false;
      return;
    }
    if (confirmOpen) {
      closeConfirm();
      return;
    }
    if (ignoredOpen && !restoringKey) {
      ignoredOpen = false;
    }
  }

  onMount(() => {
    void loadIgnored();
    void scanAll();
  });

  onDestroy(() => {
    scanRun += 1;
  });
</script>

<svelte:window on:keydown={handleKeydown} />

<div class="wm-page">
  <header class="wm-header">
    <div class="title-wrap">
      <div class="logo" aria-hidden="true">水</div>
      <div>
        <h1>水印处理</h1>
        <p>自动扫描文档库中的 PDF，仅显示检测到水印的文件；可先预览确认水印内容，再选择删除或忽略（忽略后不再提醒）。</p>
      </div>
    </div>
    <div class="header-actions">
      <button class="btn ghost" on:click={stopScan} disabled={!scanning}>停止扫描</button>
      <button class="btn primary" on:click={scanAll} disabled={scanning || processing}>
        {scanDone || rows.length > 0 ? '重新扫描' : '开始扫描'}
      </button>
    </div>
  </header>

  {#if scanning || scanTotal > 0}
    <section class="progress-box">
      <div class="progress-top">
        <span class="progress-label">
          {#if scanning}
            {scanCurrentName ? `正在检测：${scanCurrentName}` : '正在读取文档库…'}
          {:else}
            扫描完成：共检查 {scanTotal} 个 PDF
          {/if}
        </span>
        <span class="progress-num">{scanCurrent} / {scanTotal}</span>
      </div>
      <div class="progress-track">
        <div
          class="progress-bar"
          style="width: {scanTotal > 0 ? Math.round((scanCurrent / scanTotal) * 100) : 0}%"
        ></div>
      </div>
    </section>
  {/if}

  {#if banner}
    <div class="banner {bannerKind}" role="status">{banner}</div>
  {/if}

  <section class="summary-bar">
    <div class="chips">
      <span class="chip strong">带水印 PDF <b>{rows.length}</b></span>
      <span class="chip">候选水印 <b>{totalCandidates}</b></span>
      <span class="chip">已选 <b>{selectedCandidateCount}</b></span>
      {#if ignoredList.length > 0}
        <button class="chip link" on:click={openIgnoredModal} disabled={processing} title="查看并恢复已忽略的水印 / 整个 PDF">
          已忽略 <b>{ignoredList.length}</b>
        </button>
      {/if}
      {#if failures.length > 0}
        <button class="chip link" on:click={() => (showFailures = !showFailures)}>
          无法检测 <b>{failures.length}</b> {showFailures ? '▴' : '▾'}
        </button>
      {/if}
    </div>
    {#if rows.length > 0}
      <div class="select-actions">
        <button class="link-btn" on:click={() => selectAll(true)} disabled={processing}>全选</button>
        <span class="sep">|</span>
        <button class="link-btn" on:click={() => selectAll(false)} disabled={processing}>取消全选</button>
      </div>
    {/if}
  </section>

  {#if showFailures && failures.length > 0}
    <section class="failures-box">
      <div class="failures-title">以下文件无法检测（加密或解析失败），未列入处理范围：</div>
      {#each failures as f (f.pdfId)}
        <div class="failure-row">
          <span class="failure-name">{f.filename}</span>
          <span class="failure-reason">{f.reason}</span>
        </div>
      {/each}
    </section>
  {/if}

  <div class="wm-body">
  <main class="wm-list">
    {#if scanning && rows.length === 0}
      <div class="empty-card">
        <div class="spinner"></div>
        <h2>正在扫描文档库</h2>
        <p>逐个检查 PDF 的文字、图层、批注与窗体对象，请稍候…</p>
      </div>
    {:else if !scanning && scanDone && rows.length === 0}
      <div class="empty-card">
        <div class="empty-icon">✓</div>
        <h2>未发现带水印的 PDF</h2>
        <p>本次共检查 {scanTotal} 个 PDF。若水印已合并进扫描图片，本功能不会强行擦除。</p>
      </div>
    {:else if rows.length === 0 && !scanning}
      <div class="empty-card">
        <h2>准备就绪</h2>
        <p>点击“重新扫描”开始检测文档库中的水印。</p>
      </div>
    {/if}

    {#each rows as row (row.pdfId)}
      <article class="file-card" class:busy={row.processing}>
        <div class="file-head">
          <button
            class="expand-btn"
            on:click={() => toggleExpand(row.pdfId)}
            disabled={row.candidates.length === 0}
            aria-label="展开或收起"
          >{row.expanded ? '▾' : '▸'}</button>
          <input
            type="checkbox"
            class="pdf-check"
            checked={rowAllChecked(row)}
            disabled={processing || row.processing || row.candidates.length === 0}
            on:change={(e) => onRowAllChange(row.pdfId, e)}
            title="全选该文件的水印"
          />
          <div class="file-main">
            <div class="file-title-line">
              <span class="file-name" title={row.filename}>{row.filename}</span>
              <span class="folder-path" title={row.folderPath}>{row.folderPath}</span>
            </div>
            <div class="file-meta">
              <span>{row.pageCount} 页</span>
              <span>·</span>
              <span>{row.candidates.length} 个候选水印</span>
              {#if row.candidates.length > 0}
                <span>·</span>
                <span>已选 {row.candidates.filter((c) => c.checked).length} 项</span>
              {/if}
            </div>
          </div>
          <div class="file-actions">
            {#if row.processing}<span class="mini-spinner"></span>{/if}
            <button
              class="btn tiny"
              on:click={() => row.candidates.length > 0 && openPreview(row, row.candidates[0])}
              disabled={processing || row.processing || row.candidates.length === 0}
              title="预览首个候选水印所在页面"
            >预览</button>
            <button
              class="btn tiny ghost"
              on:click={() => ignorePdf(row)}
              disabled={scanning || processing || row.processing || !!ignoringPdfIds[row.pdfId]}
              title="忽略整个 PDF 的全部水印，以后扫描不再提醒（可在已忽略中恢复）"
            >{ignoringPdfIds[row.pdfId] ? '忽略中…' : '忽略此 PDF'}</button>
            <button
              class="btn tiny"
              on:click={() => rescanRow(row)}
              disabled={scanning || processing || row.processing}
            >重新识别</button>
          </div>
        </div>

        {#if row.error}
          <div class="row-msg error">⚠ {row.error}</div>
        {/if}
        {#if row.message}
          <div class="row-msg success">✓ {row.message}</div>
        {/if}

        {#if row.expanded && row.candidates.length > 0}
          <div class="candidate-list">
            {#each row.candidates as c (c.id)}
              <div
                class="candidate-row"
                class:disabled={processing || row.processing}
                class:active={previewPdfId === row.pdfId && previewCandidate?.id === c.id}
              >
                <input
                  type="checkbox"
                  checked={c.checked}
                  disabled={processing || row.processing}
                  on:change={() => toggleCandidate(row.pdfId, c.id)}
                />
                <div
                  class="candidate-body"
                  role="button"
                  tabindex="0"
                  title="点击预览该水印所在页面"
                  on:click={() => openPreview(row, c)}
                  on:keydown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      openPreview(row, c);
                    }
                  }}
                >
                  <div class="candidate-top">
                    <span class="kind-badge">{kindLabel(c.kind)}</span>
                    <span class="candidate-label" title={c.label}>{c.label || '未命名水印'}</span>
                    <span class="conf-badge {confidenceClass(c.confidence)}">{confidenceLabel(c.confidence)}</span>
                  </div>
                  <div class="candidate-detail">{c.detail}</div>
                  <div class="candidate-pages">{pagesSummary(c.pages)} · 共 {c.occurrences} 处</div>
                </div>
                <div class="candidate-actions">
                  <button
                    class="btn tiny"
                    on:click|stopPropagation={() => openPreview(row, c)}
                    disabled={processing || row.processing}
                    title="预览水印所在页面"
                  >预览</button>
                  <button
                    class="btn tiny ghost"
                    on:click|stopPropagation={() => ignoreCandidate(row, c)}
                    disabled={processing || row.processing || !!ignoringIds[candidateKey(row.pdfId, c.id)]}
                    title="忽略后，以后扫描不再提醒该水印（可在已忽略中恢复）"
                  >{ignoringIds[candidateKey(row.pdfId, c.id)] ? '忽略中…' : '忽略'}</button>
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if row.notes.length > 0}
          <div class="notes">
            {#each row.notes as note}
              <div>· {note}</div>
            {/each}
          </div>
        {/if}
      </article>
    {/each}
  </main>

  <aside class="preview-pane" aria-label="PDF 页面预览">
    <div class="preview-head">
      <div class="preview-title" title={previewPdfName}>{previewPdfName || 'PDF 预览'}</div>
      {#if previewCandidate}
        <div class="preview-cand">
          <span class="kind-badge">{kindLabel(previewCandidate.kind)}</span>
          <span class="preview-cand-label" title={previewCandidate.label}>{previewCandidate.label || '未命名水印'}</span>
        </div>
        {#if previewCandidate.detail}
          <div class="preview-cand-detail">{previewCandidate.detail}</div>
        {/if}
      {/if}
    </div>

    {#if previewPdfId === null}
      <div class="preview-empty">
        <div class="preview-empty-icon">◫</div>
        <p>点击候选水印或「预览」按钮，在这里查看水印所在页面，确认内容后再删除或忽略。</p>
      </div>
    {:else}
      <div class="preview-toolbar">
        <button class="pager-btn" on:click={prevPreviewPage} disabled={previewLoading || previewPage <= 1} title="上一页">‹</button>
        <span class="preview-page-num">第 <b>{previewPage}</b> / {previewPageCount} 页</span>
        <button class="pager-btn" on:click={nextPreviewPage} disabled={previewLoading || previewPage >= previewPageCount} title="下一页">›</button>
        <span class="preview-hint">点击图片放大</span>
      </div>
      {#if previewCandidate && previewCandidate.pages.length > 0}
        <div class="preview-jump">
          <span>水印页：</span>
          {#each previewCandidate.pages.slice(0, 10) as p}
            <button class="page-pill" class:active={p === previewPage} on:click={() => goPreviewPage(p)}>{p}</button>
          {/each}
          {#if previewCandidate.pages.length > 10}
            <span class="page-more">等 {previewCandidate.pages.length} 页</span>
          {/if}
        </div>
      {/if}
      <div class="preview-stage">
        {#if previewLoading}
          <div class="preview-loading">
            <span class="spinner"></span>
            <span>正在渲染页面…</span>
          </div>
        {:else if previewError}
          <div class="preview-error">⚠ {previewError}</div>
        {:else if previewImage}
          <img
            class="preview-image"
            src={previewImage}
            alt={`第 ${previewPage} 页预览`}
            on:click={() => (lightboxOpen = true)}
          />
        {/if}
      </div>
    {/if}
  </aside>
  </div>

  <footer class="wm-footer">
    <div class="footer-info">
      <div class="footer-count">已选择 <b>{selectedCandidateCount}</b> 个水印（{selectedFileCount} 个文件）</div>
      <div class="footer-warn">将直接修改原 PDF，不生成副本；失败时原文件保持不变。</div>
    </div>
    <div class="footer-actions">
      <button class="btn ghost" on:click={closeWindow} disabled={processing}>关闭</button>
      <button
        class="btn danger"
        on:click={openConfirm}
        disabled={scanning || processing || selectedCandidateCount === 0}
      >{processing ? '处理中…' : '确认处理选中项'}</button>
    </div>
  </footer>

  {#if processing && processingText}
    <div class="processing-toast">
      <span class="mini-spinner"></span>
      <span>{processingText}</span>
    </div>
  {/if}

  {#if confirmOpen}
    <div class="modal-backdrop" role="presentation" on:click|self={closeConfirm}>
      <div class="modal" role="dialog" aria-modal="true" aria-labelledby="confirm-title">
        <h2 id="confirm-title">确认删除水印？</h2>
        <p class="modal-lead">
          即将直接修改以下 <b>{selectedFileCount}</b> 个 PDF 的原文件（共 <b>{selectedCandidateCount}</b> 项水印），
          <b>不保留副本</b>。
        </p>
        <div class="modal-list">
          {#each selectedRows as r (r.pdfId)}
            <div class="modal-row">
              <span class="modal-file" title={r.filename}>{r.filename}</span>
              <span class="modal-count">已选 {r.candidates.filter((c) => c.checked).length} 项</span>
            </div>
          {/each}
        </div>
        <p class="modal-note">
          删除后，受影响页面的旧文本与搜索索引会被清理，后续可重新索引。已与扫描图片合并的水印不会被处理。
        </p>
        <div class="modal-actions">
          <button class="btn ghost" on:click={closeConfirm} disabled={processing}>取消</button>
          <button class="btn danger" on:click={confirmRemove}>确认处理</button>
        </div>
      </div>
    </div>
  {/if}

  {#if ignoredOpen}
    <div
      class="modal-backdrop"
      role="presentation"
      on:click|self={() => { if (!restoringKey) ignoredOpen = false; }}
    >
      <div class="modal modal-wide" role="dialog" aria-modal="true" aria-labelledby="ignored-title">
        <h2 id="ignored-title">已忽略的水印</h2>
        <p class="modal-lead">
          以下水印或整个 PDF 已设为不再提醒。点击「恢复提醒」后，下次扫描该 PDF 时会再次列出。
        </p>
        <div class="ignored-list">
          {#if ignoredList.length === 0}
            <div class="ignored-empty">暂无已忽略的水印。</div>
          {:else}
            {#each ignoredList as item (item.pdf_id + ':' + item.candidate_id)}
              <div class="ignored-row">
                <div class="ignored-main">
                  <div class="ignored-file" title={item.filename}>{item.filename || `PDF #${item.pdf_id}`}</div>
                  <div class="ignored-cand">
                    <span class="kind-badge">{isPdfIgnoreItem(item) ? '整个 PDF' : kindLabel(item.kind)}</span>
                    <span class="ignored-label" title={item.label}>{isPdfIgnoreItem(item) ? (item.label || '该 PDF 的全部水印') : (item.label || '未命名水印')}</span>
                  </div>
                </div>
                <button
                  class="btn tiny"
                  on:click={() => restoreIgnored(item)}
                  disabled={!!restoringKey}
                >{restoringKey === ignoredItemKey(item) ? '恢复中…' : '恢复提醒'}</button>
              </div>
            {/each}
          {/if}
        </div>
        <div class="modal-actions">
          <button class="btn ghost" on:click={() => (ignoredOpen = false)} disabled={!!restoringKey}>关闭</button>
        </div>
      </div>
    </div>
  {/if}

  {#if lightboxOpen && previewImage}
    <div
      class="lightbox"
      role="dialog"
      aria-modal="true"
      aria-label="页面大图预览"
      on:click={() => (lightboxOpen = false)}
    >
      <img src={previewImage} alt={`第 ${previewPage} 页大图`} on:click|stopPropagation />
      <button class="lightbox-close" on:click|stopPropagation={() => (lightboxOpen = false)} title="关闭">✕</button>
    </div>
  {/if}
</div>

<style>
  .wm-page {
    height: 100vh;
    display: flex;
    flex-direction: column;
    background: #f3f5f9;
    color: #1f2937;
    font-family: 'Noto Sans SC', 'Microsoft YaHei', 'PingFang SC', system-ui, -apple-system, sans-serif;
    font-size: 14px;
    line-height: 1.5;
    overflow: hidden;
  }

  .wm-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding: 16px 22px;
    background: #ffffff;
    border-bottom: 1px solid #e4e9f0;
    flex-shrink: 0;
  }

  .title-wrap {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
  }

  .logo {
    width: 38px;
    height: 38px;
    border-radius: 10px;
    background: linear-gradient(135deg, #2563eb, #4f8ef7);
    color: #fff;
    font-weight: 700;
    font-size: 18px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    box-shadow: 0 4px 10px rgba(37, 99, 235, 0.22);
  }

  h1 {
    font-size: 18px;
    font-weight: 700;
    color: #111827;
    margin: 0 0 2px;
  }

  .title-wrap p {
    margin: 0;
    color: #6b7280;
    font-size: 12.5px;
  }

  .header-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .btn {
    border: 1px solid transparent;
    border-radius: 8px;
    padding: 7px 14px;
    font-size: 13px;
    font-weight: 500;
    cursor: pointer;
    transition: background 0.15s, border-color 0.15s, color 0.15s, opacity 0.15s;
    font-family: inherit;
    white-space: nowrap;
  }

  .btn:disabled {
    opacity: 0.48;
    cursor: not-allowed;
  }

  .btn.primary {
    background: #2563eb;
    color: #fff;
  }

  .btn.primary:hover:not(:disabled) {
    background: #1d4ed8;
  }

  .btn.ghost {
    background: #fff;
    color: #374151;
    border-color: #d6dde8;
  }

  .btn.ghost:hover:not(:disabled) {
    background: #f3f6fb;
  }

  .btn.danger {
    background: #dc2626;
    color: #fff;
  }

  .btn.danger:hover:not(:disabled) {
    background: #b91c1c;
  }

  .btn.tiny {
    padding: 4px 10px;
    font-size: 12px;
    background: #fff;
    color: #374151;
    border-color: #d6dde8;
  }

  .btn.tiny:hover:not(:disabled) {
    background: #eef3fb;
    border-color: #b8c6db;
  }

  .progress-box {
    margin: 12px 20px 0;
    padding: 10px 14px;
    background: #fff;
    border: 1px solid #e4e9f0;
    border-radius: 10px;
    flex-shrink: 0;
  }

  .progress-top {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    margin-bottom: 6px;
    font-size: 12.5px;
    color: #4b5563;
  }

  .progress-label {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .progress-num {
    font-variant-numeric: tabular-nums;
    color: #6b7280;
    flex-shrink: 0;
  }

  .progress-track {
    height: 6px;
    border-radius: 999px;
    background: #e9eef6;
    overflow: hidden;
  }

  .progress-bar {
    height: 100%;
    border-radius: 999px;
    background: linear-gradient(90deg, #2563eb, #60a5fa);
    transition: width 0.2s ease;
  }

  .banner {
    margin: 10px 20px 0;
    padding: 9px 14px;
    border-radius: 9px;
    font-size: 13px;
    flex-shrink: 0;
    border: 1px solid transparent;
  }

  .banner.info {
    background: #eef4ff;
    color: #1e40af;
    border-color: #cdddfb;
  }

  .banner.success {
    background: #ecfdf3;
    color: #166534;
    border-color: #bbf7d0;
  }

  .banner.error {
    background: #fef2f2;
    color: #991b1b;
    border-color: #fecaca;
  }

  .summary-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 12px 20px 8px;
    flex-shrink: 0;
    flex-wrap: wrap;
  }

  .chips {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .chip {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 4px 10px;
    border-radius: 999px;
    background: #e9edf4;
    color: #4b5563;
    font-size: 12px;
  }

  .chip b {
    color: #111827;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }

  .chip.strong {
    background: #dbeafe;
    color: #1e40af;
  }

  .chip.strong b {
    color: #1e3a8a;
  }

  .chip.link {
    border: 1px solid #d6dde8;
    background: #fff;
    color: #374151;
    cursor: pointer;
    font-family: inherit;
  }

  .chip.link:hover {
    background: #f3f6fb;
  }

  .select-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12.5px;
  }

  .link-btn {
    border: none;
    background: transparent;
    color: #2563eb;
    cursor: pointer;
    font-size: 12.5px;
    padding: 2px 4px;
    font-family: inherit;
  }

  .link-btn:hover:not(:disabled) {
    text-decoration: underline;
  }

  .link-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .sep {
    color: #cbd5e1;
  }

  .failures-box {
    margin: 0 20px 8px;
    padding: 10px 14px;
    background: #fff;
    border: 1px solid #f1d4d4;
    border-radius: 10px;
    max-height: 150px;
    overflow-y: auto;
    flex-shrink: 0;
  }

  .failures-title {
    font-size: 12px;
    color: #7f1d1d;
    margin-bottom: 6px;
  }

  .failure-row {
    display: flex;
    gap: 10px;
    font-size: 12px;
    padding: 2px 0;
  }

  .failure-name {
    color: #374151;
    font-weight: 500;
    flex-shrink: 0;
    max-width: 45%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .failure-reason {
    color: #9ca3af;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .wm-body {
    flex: 1;
    display: flex;
    min-height: 0;
  }

  .wm-list {
    flex: 1;
    min-width: 0;
    overflow-y: auto;
    padding: 4px 20px 18px;
    min-height: 0;
  }

  /* ===== PDF 预览面板 ===== */
  .preview-pane {
    width: 44%;
    max-width: 560px;
    min-width: 340px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    min-height: 0;
    background: #fff;
    border-left: 1px solid #e4e9f0;
  }

  .preview-head {
    padding: 12px 16px 9px;
    border-bottom: 1px solid #eef2f7;
    flex-shrink: 0;
  }

  .preview-title {
    font-size: 13px;
    font-weight: 600;
    color: #111827;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .preview-cand {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-top: 6px;
    min-width: 0;
  }

  .preview-cand-label {
    font-size: 13px;
    font-weight: 600;
    color: #1f2937;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .preview-cand-detail {
    margin-top: 3px;
    font-size: 12px;
    color: #6b7280;
    line-height: 1.5;
    word-break: break-word;
    max-height: 54px;
    overflow-y: auto;
  }

  .preview-toolbar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 16px;
    border-bottom: 1px solid #eef2f7;
    flex-shrink: 0;
    font-size: 12.5px;
    color: #4b5563;
  }

  .pager-btn {
    width: 26px;
    height: 24px;
    border: 1px solid #d6dde8;
    background: #fff;
    border-radius: 6px;
    color: #374151;
    cursor: pointer;
    font-size: 15px;
    line-height: 1;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 0;
    font-family: inherit;
  }

  .pager-btn:hover:not(:disabled) {
    background: #eef3fb;
    border-color: #b8c6db;
  }

  .pager-btn:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }

  .preview-page-num b {
    color: #1d4ed8;
  }

  .preview-hint {
    margin-left: auto;
    font-size: 11.5px;
    color: #9ca3af;
    white-space: nowrap;
  }

  .preview-jump {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 5px;
    padding: 7px 16px;
    border-bottom: 1px solid #eef2f7;
    font-size: 12px;
    color: #6b7280;
    flex-shrink: 0;
    max-height: 66px;
    overflow-y: auto;
  }

  .page-pill {
    min-width: 24px;
    height: 22px;
    padding: 0 6px;
    border: 1px solid #d6dde8;
    background: #fff;
    border-radius: 999px;
    font-size: 11.5px;
    color: #374151;
    cursor: pointer;
    font-family: inherit;
  }

  .page-pill:hover {
    border-color: #93c5fd;
  }

  .page-pill.active {
    background: #2563eb;
    border-color: #2563eb;
    color: #fff;
  }

  .page-more {
    color: #9ca3af;
    font-size: 11.5px;
  }

  .preview-stage {
    flex: 1;
    min-height: 0;
    overflow: auto;
    background: #eef1f5;
    padding: 12px;
    display: flex;
    justify-content: center;
    align-items: flex-start;
  }

  .preview-image {
    max-width: 100%;
    height: auto;
    display: block;
    background: #fff;
    box-shadow: 0 2px 12px rgba(15, 23, 42, 0.14);
    border-radius: 3px;
    cursor: zoom-in;
  }

  .preview-loading,
  .preview-error {
    margin: auto;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    color: #6b7280;
    font-size: 12.5px;
    padding: 24px 12px;
    text-align: center;
  }

  .preview-error {
    color: #b91c1c;
  }

  .preview-empty {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    padding: 28px 26px;
    text-align: center;
    color: #6b7280;
    font-size: 13px;
    line-height: 1.7;
  }

  .preview-empty-icon {
    width: 44px;
    height: 44px;
    border-radius: 12px;
    background: #eef4ff;
    color: #2563eb;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 22px;
    margin-bottom: 10px;
  }

  .empty-card {
    margin: 36px auto 0;
    max-width: 460px;
    text-align: center;
    padding: 34px 24px;
    background: #fff;
    border: 1px dashed #d5dce8;
    border-radius: 14px;
    color: #6b7280;
  }

  .empty-card h2 {
    font-size: 16px;
    color: #374151;
    margin: 12px 0 6px;
  }

  .empty-card p {
    margin: 0;
    font-size: 13px;
  }

  .empty-icon {
    width: 42px;
    height: 42px;
    margin: 0 auto;
    border-radius: 50%;
    background: #dcfce7;
    color: #15803d;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 20px;
    font-weight: 700;
  }

  .spinner,
  .mini-spinner {
    display: inline-block;
    border-radius: 50%;
    border: 2px solid #cbd5e1;
    border-top-color: #2563eb;
    animation: spin 0.75s linear infinite;
  }

  .spinner {
    width: 28px;
    height: 28px;
    border-width: 3px;
  }

  .mini-spinner {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  .file-card {
    background: #fff;
    border: 1px solid #e1e7f0;
    border-radius: 12px;
    margin-bottom: 12px;
    box-shadow: 0 1px 2px rgba(15, 23, 42, 0.04);
    overflow: hidden;
  }

  .file-card.busy {
    opacity: 0.78;
  }

  .file-head {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 12px 14px;
  }

  .expand-btn {
    border: none;
    background: transparent;
    color: #64748b;
    font-size: 14px;
    cursor: pointer;
    width: 22px;
    height: 24px;
    flex-shrink: 0;
    padding: 0;
  }

  .expand-btn:disabled {
    opacity: 0.35;
    cursor: default;
  }

  .pdf-check,
  .candidate-row input[type='checkbox'] {
    width: 16px;
    height: 16px;
    accent-color: #2563eb;
    cursor: pointer;
    flex-shrink: 0;
    margin-top: 2px;
  }

  .file-main {
    flex: 1;
    min-width: 0;
  }

  .file-title-line {
    display: flex;
    align-items: baseline;
    gap: 10px;
    flex-wrap: wrap;
  }

  .file-name {
    font-weight: 600;
    color: #111827;
    font-size: 14px;
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .folder-path {
    font-size: 12px;
    color: #6b7280;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 45%;
  }

  .file-meta {
    margin-top: 3px;
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    font-size: 12px;
    color: #6b7280;
  }

  .file-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .row-msg {
    margin: 0 14px 8px 44px;
    padding: 6px 10px;
    border-radius: 7px;
    font-size: 12.5px;
  }

  .row-msg.error {
    background: #fef2f2;
    color: #b91c1c;
    border: 1px solid #fecaca;
  }

  .row-msg.success {
    background: #ecfdf3;
    color: #166534;
    border: 1px solid #bbf7d0;
  }

  .candidate-list {
    border-top: 1px solid #edf1f7;
    background: #fafbfd;
    padding: 6px 14px 8px;
  }

  .candidate-row {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 9px 8px;
    border-radius: 8px;
    cursor: default;
    transition: background 0.12s;
  }

  .candidate-row:hover {
    background: #eef3fb;
  }

  .candidate-row.active {
    background: #e6efff;
    box-shadow: inset 2px 0 0 #2563eb;
  }

  .candidate-row.disabled {
    cursor: default;
  }

  .candidate-body {
    flex: 1;
    min-width: 0;
    cursor: pointer;
    border-radius: 6px;
    outline: none;
  }

  .candidate-body:hover .candidate-label,
  .candidate-body:focus-visible .candidate-label {
    color: #1d4ed8;
  }

  .candidate-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
    padding-top: 1px;
  }

  .btn.tiny.ghost {
    background: transparent;
    color: #4b5563;
  }

  .candidate-top {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .kind-badge {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: 5px;
    background: #e0e7ff;
    color: #3730a3;
    flex-shrink: 0;
  }

  .candidate-label {
    font-weight: 600;
    color: #1f2937;
    font-size: 13.5px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 420px;
  }

  .conf-badge {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: 999px;
    flex-shrink: 0;
  }

  .conf-badge.high {
    background: #dcfce7;
    color: #166534;
  }

  .conf-badge.mid {
    background: #fef3c7;
    color: #92400e;
  }

  .conf-badge.low {
    background: #fee2e2;
    color: #991b1b;
  }

  .candidate-detail {
    margin-top: 2px;
    font-size: 12.5px;
    color: #4b5563;
  }

  .candidate-pages {
    margin-top: 1px;
    font-size: 12px;
    color: #7b8798;
  }

  .notes {
    padding: 6px 16px 10px 44px;
    font-size: 12px;
    color: #7b8798;
    line-height: 1.6;
  }

  .wm-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding: 12px 22px;
    background: #fff;
    border-top: 1px solid #e4e9f0;
    flex-shrink: 0;
    box-shadow: 0 -2px 8px rgba(15, 23, 42, 0.03);
  }

  .footer-info {
    min-width: 0;
  }

  .footer-count {
    font-size: 13px;
    color: #374151;
  }

  .footer-count b {
    color: #1d4ed8;
  }

  .footer-warn {
    font-size: 12px;
    color: #9ca3af;
    margin-top: 1px;
  }

  .footer-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }

  .processing-toast {
    position: fixed;
    left: 50%;
    bottom: 76px;
    transform: translateX(-50%);
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 16px;
    background: #111827;
    color: #f9fafb;
    border-radius: 999px;
    font-size: 12.5px;
    box-shadow: 0 8px 24px rgba(15, 23, 42, 0.25);
    z-index: 20;
  }

  .modal-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(15, 23, 42, 0.46);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
    z-index: 30;
  }

  .modal {
    width: 100%;
    max-width: 480px;
    background: #fff;
    border-radius: 14px;
    padding: 22px 24px 18px;
    box-shadow: 0 20px 50px rgba(15, 23, 42, 0.3);
  }

  .modal h2 {
    font-size: 17px;
    color: #111827;
    margin: 0 0 10px;
  }

  .modal-lead {
    margin: 0 0 12px;
    font-size: 13.5px;
    color: #374151;
    line-height: 1.7;
  }

  .modal-lead b {
    color: #b91c1c;
  }

  .modal-list {
    max-height: 170px;
    overflow-y: auto;
    border: 1px solid #e5eaf2;
    border-radius: 9px;
    padding: 4px 10px;
    margin-bottom: 12px;
    background: #fafbfd;
  }

  .modal-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    padding: 6px 0;
    border-bottom: 1px solid #eef2f7;
    font-size: 13px;
  }

  .modal-row:last-child {
    border-bottom: none;
  }

  .modal-file {
    color: #1f2937;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .modal-count {
    color: #6b7280;
    font-size: 12px;
    flex-shrink: 0;
  }

  .modal-note {
    margin: 0 0 16px;
    font-size: 12.5px;
    color: #6b7280;
    line-height: 1.65;
  }

  .modal-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }

  .modal.modal-wide {
    max-width: 620px;
  }

  .ignored-list {
    max-height: 300px;
    overflow-y: auto;
    border: 1px solid #e5eaf2;
    border-radius: 9px;
    padding: 4px 10px;
    margin-bottom: 14px;
    background: #fafbfd;
  }

  .ignored-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 0;
    border-bottom: 1px solid #eef2f7;
  }

  .ignored-row:last-child {
    border-bottom: none;
  }

  .ignored-main {
    min-width: 0;
    flex: 1;
  }

  .ignored-file {
    font-size: 13px;
    color: #1f2937;
    font-weight: 500;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .ignored-cand {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-top: 3px;
    min-width: 0;
  }

  .ignored-label {
    font-size: 12.5px;
    color: #4b5563;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .ignored-empty {
    padding: 18px 8px;
    text-align: center;
    color: #6b7280;
    font-size: 13px;
  }

  .lightbox {
    position: fixed;
    inset: 0;
    z-index: 50;
    background: rgba(15, 23, 42, 0.82);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 28px;
    cursor: zoom-out;
  }

  .lightbox img {
    max-width: 96vw;
    max-height: 94vh;
    object-fit: contain;
    background: #fff;
    box-shadow: 0 12px 48px rgba(0, 0, 0, 0.5);
    border-radius: 4px;
    cursor: default;
  }

  .lightbox-close {
    position: fixed;
    top: 16px;
    right: 20px;
    width: 34px;
    height: 34px;
    border-radius: 50%;
    border: none;
    background: rgba(255, 255, 255, 0.16);
    color: #fff;
    font-size: 16px;
    cursor: pointer;
  }

  .lightbox-close:hover {
    background: rgba(255, 255, 255, 0.28);
  }

  @media (max-width: 920px) {
    .wm-body {
      flex-direction: column;
    }
    .preview-pane {
      width: 100%;
      max-width: none;
      min-width: 0;
      height: 46vh;
      border-left: none;
      border-top: 1px solid #e4e9f0;
    }
  }

  @media (max-width: 720px) {
    .wm-header {
      flex-direction: column;
      align-items: stretch;
    }
    .header-actions {
      justify-content: flex-end;
    }
    .candidate-label {
      max-width: 220px;
    }
    .wm-footer {
      flex-direction: column;
      align-items: stretch;
    }
    .footer-actions {
      justify-content: flex-end;
    }
  }
</style>
