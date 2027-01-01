<script lang="ts">
  import { open } from '@tauri-apps/plugin-dialog';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';
  import { safeConfirm } from '../dialog';
  import { getSettings, setDataDir, resetDataDir, setPdfReader, setOcrMaxImageDimension, setOcrPreprocessMode } from '../api';
  import { onDestroy, onMount } from 'svelte';
  import type { AppSettings, DataDirMigrateProgress, PreprocessMode } from '../api';

  let settings: AppSettings | null = null;
  let ocrDimensionInput: string = '';
  let preprocessMode: PreprocessMode = 'auto';
  let migrating = false;
  let migrateProgress: DataDirMigrateProgress | null = null;
  let unlistenMigrate: UnlistenFn | null = null;

  $: migratePercent =
    migrateProgress && migrateProgress.total_bytes > 0
      ? Math.min(100, Math.round((migrateProgress.copied_bytes / migrateProgress.total_bytes) * 100))
      : 0;

  function phaseLabel(phase: string): string {
    switch (phase) {
      case 'checking': return '正在检查目录与空间';
      case 'copying_db': return '正在复制数据库';
      case 'copying_files': return '正在复制 PDF / 缩略图 / 索引';
      case 'verifying': return '正在校验数据完整性';
      case 'promoting': return '正在移入目标目录';
      case 'done': return '迁移完成';
      case 'error': return '迁移失败';
      default: return phase;
    }
  }

  function formatBytes(bytes: number): string {
    if (!bytes || bytes <= 0) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB'];
    let value = bytes;
    let i = 0;
    while (value >= 1024 && i < units.length - 1) {
      value /= 1024;
      i += 1;
    }
    return `${value.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
  }

  onMount(() => {
    loadSettings();
    listen<DataDirMigrateProgress>('data-dir-migrate-progress', (event) => {
      migrateProgress = event.payload;
    }).then((unlisten) => {
      unlistenMigrate = unlisten;
    }).catch((e) => {
      console.warn('监听数据目录迁移进度失败:', e);
    });
  });

  onDestroy(() => {
    unlistenMigrate?.();
    unlistenMigrate = null;
  });

  async function loadSettings() {
    try {
      settings = await getSettings();
      if (settings) {
        ocrDimensionInput = settings.ocr_max_image_dimension.toString();
        preprocessMode = settings.ocr_preprocess_mode;
      }
    } catch (e) {
      console.error('Failed to load settings:', e);
    }
  }

  async function selectDataDir() {
    if (migrating) return;
    const selected = await open({
      directory: true,
      multiple: false,
      title: '选择数据存储目录',
    });

    if (selected) {
      migrating = true;
      migrateProgress = {
        phase: 'checking',
        current_file: null,
        copied_files: 0,
        total_files: 0,
        copied_bytes: 0,
        total_bytes: 0,
        status: 'running',
        message: '正在准备迁移…',
      };
      try {
        await setDataDir(selected as string);
        await loadSettings();
        alert('数据目录已更新，重启应用后生效');
      } catch (e) {
        alert('设置失败: ' + e);
      } finally {
        migrating = false;
      }
    }
  }

  async function handleResetDataDir() {
    if (migrating) return;
    const confirmed = await safeConfirm('确定重置数据目录为默认值？', {
      title: '确认重置',
      kind: 'warning',
    });

    if (confirmed) {
      try {
        await resetDataDir();
        await loadSettings();
        alert('数据目录已重置，重启应用后生效');
      } catch (e) {
        alert('重置失败: ' + e);
      }
    }
  }

  async function selectPdfReader() {
    const selected = await open({
      multiple: false,
      filters: [{ name: '可执行文件', extensions: ['exe'] }],
      title: '选择PDF阅读器',
    });

    if (selected) {
      try {
        await setPdfReader(selected as string);
        await loadSettings();
        alert('PDF阅读器已设置');
      } catch (e) {
        alert('设置失败: ' + e);
      }
    }
  }

  async function clearPdfReader() {
    const confirmed = await safeConfirm('确定清除PDF阅读器设置？将使用系统默认程序打开PDF。', {
      title: '确认清除',
      kind: 'warning',
    });

    if (confirmed) {
      try {
        await setPdfReader(null);
        await loadSettings();
        alert('PDF阅读器设置已清除');
      } catch (e) {
        alert('清除失败: ' + e);
      }
    }
  }

  async function saveOcrDimension() {
    const dimension = parseInt(ocrDimensionInput, 10);
    // 与后端校验一致：MIN/MAX = 500/2000（原实现写 500-4000 会放行到后端被拒）
    if (isNaN(dimension) || dimension < 500 || dimension > 2000) {
      alert('请输入 500-2000 之间的数字');
      return;
    }
    try {
      await setOcrMaxImageDimension(dimension);
      await loadSettings();
      alert('OCR 图像尺寸已保存');
    } catch (e) {
      alert('保存失败: ' + e);
    }
  }

  async function savePreprocessMode() {
    try {
      await setOcrPreprocessMode(preprocessMode);
      await loadSettings();
      alert('预处理模式已保存，对下一个 OCR 任务生效');
    } catch (e) {
      alert('保存失败: ' + e);
      await loadSettings();
    }
  }
</script>

<div class="settings-panel">
  <div class="settings-title">存储设置</div>
  <div class="settings-item">
    <span class="settings-label">数据目录</span>
    <div class="settings-path">{settings?.data_dir || '加载中...'}</div>
    <div class="settings-actions">
      <button on:click={selectDataDir} disabled={migrating}>{migrating ? '迁移中…' : '选择目录'}</button>
      <button class="secondary-btn" on:click={handleResetDataDir} disabled={migrating}>重置</button>
    </div>
    {#if migrateProgress}
      <div class="migrate-progress" class:migrate-error={migrateProgress.status === 'error'} class:migrate-done={migrateProgress.status === 'done'}>
        <div class="migrate-phase">
          {phaseLabel(migrateProgress.phase)}
          {#if migrateProgress.status === 'running' && migrateProgress.total_files > 0}
            <span class="migrate-percent">{migratePercent}%</span>
          {/if}
        </div>
        {#if migrateProgress.total_bytes > 0 && migrateProgress.status === 'running'}
          <div class="migrate-bar">
            <div class="migrate-fill" style="width: {migratePercent}%"></div>
          </div>
          <div class="migrate-detail">
            {migrateProgress.copied_files}/{migrateProgress.total_files} 个文件 ·
            {formatBytes(migrateProgress.copied_bytes)}/{formatBytes(migrateProgress.total_bytes)}
            {#if migrateProgress.current_file} · {migrateProgress.current_file}{/if}
          </div>
        {:else if migrateProgress.message}
          <div class="migrate-detail">{migrateProgress.message}</div>
        {/if}
      </div>
    {/if}
  </div>
  <div class="settings-item">
    <span class="settings-label">日志目录</span>
    <div class="settings-path">{settings?.log_dir || '加载中...'}</div>
    <div class="settings-hint">日志与 OCR 模型固定存放在安装目录，选数据目录只搬 PDF 库，不会移动它们。</div>
  </div>
  <div class="settings-divider"></div>
  <div class="settings-title">PDF阅读器</div>
  <div class="settings-item">
    <span class="settings-label">外部阅读器</span>
    <div class="settings-path">{settings?.pdf_reader_path || '使用系统默认'}</div>
    <div class="settings-actions">
      <button on:click={selectPdfReader}>选择阅读器</button>
      {#if settings?.pdf_reader_path}
        <button class="secondary-btn" on:click={clearPdfReader}>清除</button>
      {/if}
    </div>
  </div>
  <div class="settings-divider"></div>
  <div class="settings-title">OCR 设置</div>
  <div class="settings-item">
    <label for="ocr-max-image-dimension">最大图像尺寸 (像素)</label>
    <div class="settings-hint">控制 OCR 处理时的图像大小，默认 2000（先分块再缩放，较小值可减少内存占用）。范围: 500-2000</div>
    <div class="settings-row">
      <input
        id="ocr-max-image-dimension"
        type="number"
        min="500"
        max="2000"
        bind:value={ocrDimensionInput}
        placeholder="2000"
      />
      <button on:click={saveOcrDimension}>保存</button>
    </div>
  </div>
  <div class="settings-item">
    <label for="ocr-preprocess-mode">图像预处理</label>
    <div class="settings-hint">
      自动=按图像质量增强（推荐）；关闭=原图直出（识别异常时可排除预处理干扰）；强制增强=总是做对比度拉伸
    </div>
    <div class="settings-row">
      <select id="ocr-preprocess-mode" bind:value={preprocessMode} on:change={savePreprocessMode}>
        <option value="auto">自动</option>
        <option value="off">关闭</option>
        <option value="on">强制增强</option>
      </select>
    </div>
  </div>
</div>

<style>
  .settings-panel {
    padding: 14px 16px;
    font-size: 12px;
  }

  .settings-title {
    font-weight: 600;
    color: var(--text-primary, #1f2937);
    margin-bottom: 10px;
    font-size: 11px;
    text-transform: uppercase;
    letter-spacing: 0.3px;
  }

  .settings-item {
    margin-bottom: 10px;
  }

  .settings-item label,
  .settings-item .settings-label {
    display: block;
    color: var(--text-secondary, #6b7280);
    margin-bottom: 4px;
    font-size: 11px;
  }

  .settings-path {
    background: var(--bg-secondary, #ffffff);
    padding: 6px 10px;
    border-radius: 6px;
    word-break: break-all;
    margin-bottom: 6px;
    font-size: 11px;
    color: var(--text-primary, #1f2937);
    border: 1px solid var(--border-light, #f3f4f6);
  }

  .settings-actions {
    display: flex;
    gap: 6px;
  }

  .settings-actions button {
    padding: 5px 10px;
    border: none;
    border-radius: 5px;
    cursor: pointer;
    font-size: 11px;
    background: var(--accent, #3b82f6);
    color: white;
    transition: background 0.15s;
  }

  .settings-actions button:hover {
    background: #2563eb;
  }

  .settings-actions button:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .settings-actions .secondary-btn {
    background: var(--text-muted, #9ca3af);
  }

  .migrate-progress {
    margin-top: 8px;
    padding: 8px 10px;
    border-radius: 6px;
    background: var(--bg-tertiary, #f5f7f9);
    border: 1px solid var(--border-light, #e5e7eb);
  }

  .migrate-progress.migrate-error {
    border-color: var(--error, #ef4444);
    background: rgba(239, 68, 68, 0.06);
  }

  .migrate-progress.migrate-done {
    border-color: var(--success, #10b981);
    background: rgba(16, 185, 129, 0.06);
  }

  .migrate-phase {
    display: flex;
    justify-content: space-between;
    font-size: 11px;
    font-weight: 600;
    color: var(--text-primary, #1f2937);
  }

  .migrate-percent {
    color: var(--accent, #3b82f6);
  }

  .migrate-bar {
    margin-top: 6px;
    height: 6px;
    border-radius: 3px;
    background: var(--border, #e5e7eb);
    overflow: hidden;
  }

  .migrate-fill {
    height: 100%;
    background: var(--accent, #3b82f6);
    transition: width 0.15s linear;
  }

  .migrate-detail {
    margin-top: 5px;
    font-size: 10px;
    color: var(--text-secondary, #6b7280);
    word-break: break-all;
  }

  .settings-divider {
    height: 1px;
    background: var(--border, #e5e7eb);
    margin: 12px 0;
  }

  .settings-hint {
    font-size: 10px;
    color: var(--text-muted, #9ca3af);
    margin-bottom: 6px;
  }

  .settings-row {
    display: flex;
    gap: 6px;
    align-items: center;
  }

  .settings-row input,
  .settings-row select {
    flex: 1;
    padding: 5px 10px;
    border: 1px solid var(--border, #e5e7eb);
    border-radius: 5px;
    font-size: 11px;
    background: var(--bg-secondary, #ffffff);
  }

  .settings-row input:focus,
  .settings-row select:focus {
    outline: none;
    border-color: var(--accent, #3b82f6);
  }

  .settings-row button {
    padding: 5px 10px;
    border: none;
    border-radius: 5px;
    cursor: pointer;
    font-size: 11px;
    background: var(--accent, #3b82f6);
    color: white;
    transition: background 0.15s;
  }

  .settings-row button:hover {
    background: #2563eb;
  }
</style>
