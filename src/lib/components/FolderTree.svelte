<script lang="ts">
  import { open } from '@tauri-apps/plugin-dialog';
  import { safeConfirm } from '../dialog';
  import {
    folders,
    selectedFolderId,
    isLoading,
    pdfList,
    selectedPdfId,
    selectedPdfPath,
    selectedPdfPageCount,
    searchResults,
    filenameSearchResults,
    pageHighlight,
  } from '../stores';
  import { getFolders, getPdfList, createFolder, deleteFolder, getFolderDeleteInfo } from '../api';
  import { onMount, tick } from 'svelte';
  import FolderNode from './FolderNode.svelte';
  import { showSettings } from '../stores';
  import type { Folder, FolderDeleteInfo } from '../api';
  import { buildFolderIndex, computeFolderStats, computeAllPdfStats } from '../folderIndex';

  interface TreeNode extends Folder {
    children: TreeNode[];
  }

  let newFolderName = '';
  let showNewFolder = false;
  let newFolderParentId: number | null = null;
  let selectedStoragePath: string | null = null;
  let newFolderInput: HTMLInputElement;

  // 展开的文件夹 ID 集合
  let expandedFolders = new Set<number>();

  function toggleFolderExpand(folderId: number) {
    const newSet = new Set(expandedFolders);
    if (newSet.has(folderId)) {
      newSet.delete(folderId);
    } else {
      newSet.add(folderId);
    }
    expandedFolders = newSet; // 创建新的 Set 实例触发响应式更新
  }

  function expandFolder(folderId: number) {
    const newSet = new Set(expandedFolders);
    newSet.add(folderId);
    expandedFolders = newSet;
  }

  $: treeNodes = buildTree($folders);
  // 目录索引与统计一次预计算，避免每个节点/每次目录切换重复递归扫描。
  $: folderIndex = buildFolderIndex($folders);
  $: folderStats = computeFolderStats(folderIndex, $pdfList);
  $: allStats = computeAllPdfStats($pdfList);

  // 选中项变化时自动展开其所有祖先（如导入文件夹后程序化选中新分类），
  // 否则新分类位于折叠的父目录下时，树中看不到当前选中项。
  $: if ($selectedFolderId !== null) {
    const toExpand = new Set(expandedFolders);
    let current = folderIndex.byId.get($selectedFolderId);
    let changed = false;

    while (current && current.parent_id != null) {
      const parentId: number = current.parent_id;
      if (!toExpand.has(parentId)) {
        toExpand.add(parentId);
        changed = true;
      }
      current = folderIndex.byId.get(parentId);
    }

    if (changed) {
      expandedFolders = toExpand;
    }
  }

  onMount(async () => {
    try {
      // 只加载 folders，pdfList 由 PdfList 负责加载；设置面板自管设置加载
      folders.set(await getFolders());
    } catch (e) {
      console.error('Failed to load folders:', e);
    }
  });

  function buildTree(folderList: Folder[]): TreeNode[] {
    const map = new Map<number, TreeNode>();
    const roots: TreeNode[] = [];

    folderList.forEach(f => {
      map.set(f.id, { ...f, children: [] });
    });

    folderList.forEach(f => {
      const node = map.get(f.id)!;
      if (f.parent_id && map.has(f.parent_id)) {
        map.get(f.parent_id)!.children.push(node);
      } else {
        roots.push(node);
      }
    });

    const sortChildren = (nodes: TreeNode[]) => {
      nodes.sort((a, b) => a.name.localeCompare(b.name, 'zh'));
      nodes.forEach(n => sortChildren(n.children));
    };
    sortChildren(roots);

    return roots;
  }

  async function selectDirectory() {
    const selected = await open({
      directory: true,
      multiple: false,
      title: '选择存储目录',
    });

    if (selected) {
      selectedStoragePath = selected as string;
    }
  }

  function handleAddClick() {
    newFolderParentId = null;
    newFolderName = '';
    selectedStoragePath = null;
    showNewFolder = true;
    tick().then(() => {
      newFolderInput?.focus();
    });
  }

  function handleAddSubfolder(parentId: number) {
    newFolderParentId = parentId;
    newFolderName = '';
    selectedStoragePath = null;
    showNewFolder = true;
  }

  async function handleCreate() {
    if (newFolderName.trim()) {
      try {
        await createFolder(
          newFolderName.trim(),
          newFolderParentId ?? undefined,
          selectedStoragePath ?? undefined
        );
        folders.set(await getFolders());
        // 如果是创建子文件夹，展开父文件夹
        if (newFolderParentId !== null) {
          expandFolder(newFolderParentId);
        }
        resetNewFolder();
      } catch (e) {
        alert('创建失败: ' + e);
      }
    }
  }

  function resetNewFolder() {
    newFolderName = '';
    showNewFolder = false;
    newFolderParentId = null;
    selectedStoragePath = null;
  }

  function handleCancel() {
    resetNewFolder();
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') {
      handleCreate();
    } else if (e.key === 'Escape') {
      handleCancel();
    }
  }

  /** 删除目录后同步清理搜索/预览中已删 PDF 的缓存视图 */
  function purgeDeletedPdfsFromViews(ids: number[]) {
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    searchResults.update(rs => rs.filter(r => !idSet.has(r.pdf_id)));
    filenameSearchResults.update(rs => rs.filter(r => !idSet.has(r.id)));
    pageHighlight.update(h => (h && idSet.has(h.pdfId) ? null : h));
    if ($selectedPdfId !== null && idSet.has($selectedPdfId)) {
      selectedPdfId.set(null);
      selectedPdfPath.set(null);
      selectedPdfPageCount.set(0);
    }
  }

  async function handleDelete(id: number) {
    const folder = folderIndex.byId.get(id);
    const folderName = folder?.name || '此文件夹';

    let info: FolderDeleteInfo;
    try {
      info = await getFolderDeleteInfo(id);
    } catch (e) {
      alert('检查目录内容失败: ' + e);
      return;
    }

    // 空目录直接删除；只要有文件或任意层级子目录，先列出数量与层数让用户确认
    if (info.has_content) {
      const fileCount = Math.max(info.pdf_count, info.disk_file_count);
      const subfolderCount = Math.max(info.subfolder_count, info.disk_subfolder_count);
      const depth = Math.max(info.max_depth, info.disk_max_depth);
      const summary: string[] = [];
      if (fileCount > 0) summary.push(`${fileCount} 个文件`);
      if (subfolderCount > 0) summary.push(`${subfolderCount} 个子文件夹（最多 ${depth} 层）`);
      const detail = summary.length > 0 ? summary.join('、') : '文件或子文件夹';
      const confirmed = await safeConfirm(
        `文件夹 "${info.folder_name || folderName}" 中包含 ${detail}。\n\n确认后，整个文件夹（含所有下级子文件夹和文件）将移入 Windows 系统回收站。\n应用内的目录、PDF 记录和检索索引会同步清理；如需恢复文件，可在系统回收站中还原后重新导入。`,
        { title: '确认删除非空目录', kind: 'warning' }
      );
      if (!confirmed) return;
    }

    // 删除前记录被删子树与其中的 PDF，便于删除后同步清理前端选中/搜索/预览状态
    const deletedSubtreeIds = folderIndex.getSubtreeIds(id);
    const deletedPdfIds = $pdfList
      .filter(p => p.folder_id != null && deletedSubtreeIds.has(p.folder_id))
      .map(p => p.id);

    try {
      await deleteFolder(id, info.has_content);
      folders.set(await getFolders());
      pdfList.set(await getPdfList());
      if ($selectedFolderId !== null && deletedSubtreeIds.has($selectedFolderId)) {
        selectedFolderId.set(null);
      }
      purgeDeletedPdfsFromViews(deletedPdfIds);
      if (expandedFolders.size > 0) {
        const next = new Set(expandedFolders);
        let changed = false;
        for (const sid of deletedSubtreeIds) {
          if (next.delete(sid)) changed = true;
        }
        if (changed) expandedFolders = next;
      }
    } catch (e) {
      alert('删除失败: ' + e);
    }
  }

  function selectFolder(id: number | null) {
    selectedFolderId.set(id);
  }

  function handleAllFilesKeydown(e: KeyboardEvent) {
    if (e.target !== e.currentTarget) return;
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      selectFolder(null);
    }
  }

  $: showNewFolderAtRoot = showNewFolder && newFolderParentId === null;
</script>

<div class="folder-tree">
  <div class="panel-header">
    <h3>文件夹</h3>
    <div class="header-actions">
      <button class="icon-btn settings-btn" on:click={() => showSettings.set(!$showSettings)} title="设置">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <circle cx="12" cy="12" r="3"/>
          <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1 0 2.83 2 2 0 0 1-2.83 0l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-2 2 2 2 0 0 1-2-2v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83 0 2 2 0 0 1 0-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1-2-2 2 2 0 0 1 2-2h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 0-2.83 2 2 0 0 1 2.83 0l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 2-2 2 2 0 0 1 2 2v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 0 2 2 0 0 1 0 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 2 2 2 2 0 0 1-2 2h-.09a1.65 1.65 0 0 0-1.51 1z"/>
        </svg>
      </button>
      <button class="icon-btn add-btn" on:click={handleAddClick} title="新建文件夹">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <line x1="12" y1="5" x2="12" y2="19"/>
          <line x1="5" y1="12" x2="19" y2="12"/>
        </svg>
      </button>
    </div>
  </div>

  <ul class="folder-list">
      <li
        class="folder-item"
        class:active={$selectedFolderId === null}
        role="treeitem"
        aria-selected={$selectedFolderId === null}
        tabindex="0"
        on:click={() => selectFolder(null)}
        on:keydown={handleAllFilesKeydown}
      >
      <svg class="folder-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
        <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>
      </svg>
      <span class="folder-name">全部文件</span>
      <span class="folder-count" class:completed={allStats.ocrCount === allStats.totalCount && allStats.totalCount > 0}>
        {allStats.ocrCount}/{allStats.totalCount}
      </span>
    </li>

    {#each treeNodes as node}
      <FolderNode
        {node}
        level={0}
        onDelete={handleDelete}
        onAddSubfolder={handleAddSubfolder}
        {folderStats}
        newFolderParentId={newFolderParentId}
        newFolderName={newFolderName}
        {selectedStoragePath}
        onCreateFolder={handleCreate}
        onCancelFolder={handleCancel}
        onSelectDirectory={selectDirectory}
        onNewFolderNameChange={(v) => newFolderName = v}
        expandedFolders={expandedFolders}
        {toggleFolderExpand}
      />
    {/each}

    <!-- 根目录新建文件夹输入框 -->
    {#if showNewFolderAtRoot}
      <li class="new-folder-item">
        <div class="new-folder-inline">
          <input
            type="text"
            bind:this={newFolderInput}
            placeholder="文件夹名称"
            bind:value={newFolderName}
            on:keydown={handleKeydown}
          />
          <button class="path-btn" on:click={selectDirectory} title="选择存储目录">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>
            </svg>
          </button>
          <button class="inline-btn cancel" on:click={handleCancel} title="取消">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <line x1="18" y1="6" x2="6" y2="18"/>
              <line x1="6" y1="6" x2="18" y2="18"/>
            </svg>
          </button>
          <button class="inline-btn confirm" on:click={handleCreate} title="确定">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <polyline points="20 6 9 17 4 12"/>
            </svg>
          </button>
        </div>
      </li>
      {#if selectedStoragePath}
        <li class="selected-path-item">
          <span class="selected-path">{selectedStoragePath}</span>
        </li>
      {/if}
    {/if}
  </ul>
</div>

<style>
  .folder-tree {
    width: 100%;
    height: 100%;
    background: var(--bg-secondary, #ffffff);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .panel-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 10px;
    border-bottom: 1px solid var(--border-light, #f3f4f6);
    flex-shrink: 0;
  }

  .panel-header h3 {
    font-size: 11px;
    font-weight: 600;
    color: var(--text-secondary, #6b7280);
    text-transform: uppercase;
    letter-spacing: 0.5px;
    margin: 0;
  }

  .header-actions {
    display: flex;
    gap: 4px;
  }

  .icon-btn {
    width: 24px;
    height: 24px;
    border: none;
    background: var(--bg-tertiary, #f5f7f9);
    border-radius: 5px;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    transition: all 0.15s ease;
  }

  .icon-btn:hover {
    background: var(--accent-soft, #eff6ff);
    color: var(--accent, #3b82f6);
  }

  .icon-btn svg {
    width: 14px;
    height: 14px;
  }

  .folder-list {
    flex: 1;
    overflow-y: auto;
    padding: 6px;
    list-style: none;
    margin: 0;
  }

  .folder-item {
    display: flex;
    align-items: center;
    padding: 6px 8px;
    border-radius: 6px;
    cursor: pointer;
    transition: all 0.15s ease;
    margin-bottom: 1px;
  }

  .folder-item:hover {
    background: var(--bg-tertiary, #f5f7f9);
  }

  .folder-item.active {
    background: var(--accent-soft, #eff6ff);
  }

  .folder-item.active .folder-name {
    color: var(--accent, #3b82f6);
    font-weight: 500;
  }

  .folder-item.active .folder-icon {
    color: var(--accent, #3b82f6);
  }

  .folder-icon {
    width: 16px;
    height: 16px;
    margin-right: 8px;
    color: var(--text-muted, #9ca3af);
    flex-shrink: 0;
  }

  .folder-name {
    font-size: 12px;
    color: var(--text-primary, #1f2937);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    flex: 1;
    min-width: 0;
  }

  .folder-count {
    font-size: 10px;
    color: var(--text-muted, #9ca3af);
    background: var(--bg-tertiary, #f5f7f9);
    padding: 1px 5px;
    border-radius: 3px;
    flex-shrink: 0;
    margin-left: auto;
    font-variant-numeric: tabular-nums;
    min-width: 32px;
    text-align: right;
  }

  .folder-count.completed {
    background: #dcfce7;
    color: #16a34a;
  }

  .new-folder-item {
    display: flex;
    align-items: center;
    padding: 2px 8px;
    margin-bottom: 1px;
    list-style: none;
  }

  .new-folder-inline {
    display: flex;
    align-items: center;
    gap: 3px;
    flex: 1;
    background: var(--bg-tertiary, #f5f7f9);
    padding: 3px 6px;
    border-radius: 4px;
    border: 1px dashed var(--accent, #3b82f6);
    min-width: 0;
  }

  .new-folder-inline input {
    flex: 1;
    border: none;
    background: transparent;
    font-size: 11px;
    outline: none;
    min-width: 60px;
  }

  .path-btn {
    width: 18px;
    height: 18px;
    border: 1px solid var(--border, #e5e7eb);
    background: var(--bg-secondary, #ffffff);
    border-radius: 3px;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    transition: all 0.15s;
  }

  .path-btn:hover {
    border-color: var(--accent, #3b82f6);
    color: var(--accent, #3b82f6);
  }

  .path-btn svg {
    width: 10px;
    height: 10px;
  }

  .inline-btn {
    width: 18px;
    height: 18px;
    border: none;
    border-radius: 3px;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    transition: all 0.15s;
  }

  .inline-btn svg {
    width: 10px;
    height: 10px;
  }

  .inline-btn.cancel {
    background: transparent;
    color: var(--text-muted, #9ca3af);
  }

  .inline-btn.cancel:hover {
    color: var(--error, #ef4444);
  }

  .inline-btn.confirm {
    background: var(--success, #10b981);
    color: white;
  }

  .inline-btn.confirm:hover {
    background: #059669;
  }

  .selected-path-item {
    list-style: none;
    padding: 0 8px 4px;
  }

  .selected-path {
    font-size: 10px;
    color: var(--text-muted, #9ca3af);
    word-break: break-all;
  }
</style>