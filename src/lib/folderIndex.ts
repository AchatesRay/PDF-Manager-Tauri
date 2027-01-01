import type { Folder, PdfInfo } from './api';

export interface FolderStats {
  ocrCount: number;
  totalCount: number;
}

export interface FolderIndex {
  byId: Map<number, Folder>;
  parentById: Map<number, number | null>;
  childrenByParent: Map<number | null, number[]>;
  /** 返回该文件夹及其全部后代的 id 集合（含自身），结果做缓存。 */
  getSubtreeIds: (folderId: number) => Set<number>;
}

/**
 * 一次遍历构建目录索引，替代各组件里反复 $folders.filter / .find 的 O(F) 递归。
 * 约定：parent_id 指向不存在文件夹的节点视为根节点，与 FolderTree.buildTree 一致。
 */
export function buildFolderIndex(folders: Folder[]): FolderIndex {
  const byId = new Map<number, Folder>();
  const parentById = new Map<number, number | null>();
  const childrenByParent = new Map<number | null, number[]>();

  for (const folder of folders) {
    byId.set(folder.id, folder);
    parentById.set(folder.id, folder.parent_id ?? null);
  }

  for (const folder of folders) {
    const pid = folder.parent_id;
    const parentKey: number | null = pid != null && byId.has(pid) ? pid : null;
    const children = childrenByParent.get(parentKey);
    if (children) {
      children.push(folder.id);
    } else {
      childrenByParent.set(parentKey, [folder.id]);
    }
  }

  const subtreeCache = new Map<number, Set<number>>();
  function getSubtreeIds(folderId: number): Set<number> {
    const cached = subtreeCache.get(folderId);
    if (cached) return cached;

    const ids = new Set<number>();
    const stack: number[] = [folderId];
    while (stack.length > 0) {
      const id = stack.pop()!;
      if (ids.has(id) || !byId.has(id)) continue;
      ids.add(id);
      const children = childrenByParent.get(id);
      if (children) {
        for (const child of children) stack.push(child);
      }
    }
    // 由同一 Map 承载，后续重复查询 O(1)；
    // 若调用方误改 Set 会影响缓存，约定只读。
    subtreeCache.set(folderId, ids);
    return ids;
  }

  return { byId, parentById, childrenByParent, getSubtreeIds };
}

/**
 * 计算每个文件夹（含全部子文件夹）的 PDF 总数与已完成 OCR 数。
 * 复杂度 O(F + P + 目录深度)，避免每个节点各自扫描整张 PDF 表。
 */
export function computeFolderStats(
  index: FolderIndex,
  pdfs: PdfInfo[]
): Map<number, FolderStats> {
  const ownOcr = new Map<number, number>();
  const ownTotal = new Map<number, number>();

  for (const pdf of pdfs) {
    const fid = pdf.folder_id;
    if (fid == null || !index.byId.has(fid)) continue;
    ownTotal.set(fid, (ownTotal.get(fid) ?? 0) + 1);
    if (pdf.status === 'done') {
      ownOcr.set(fid, (ownOcr.get(fid) ?? 0) + 1);
    }
  }

  const result = new Map<number, FolderStats>();
  const visiting = new Set<number>();

  function compute(id: number): FolderStats {
    const cached = result.get(id);
    if (cached) return cached;
    if (visiting.has(id)) return { ocrCount: 0, totalCount: 0 };

    visiting.add(id);
    let ocrCount = ownOcr.get(id) ?? 0;
    let totalCount = ownTotal.get(id) ?? 0;
    for (const child of index.childrenByParent.get(id) ?? []) {
      const childStats = compute(child);
      ocrCount += childStats.ocrCount;
      totalCount += childStats.totalCount;
    }
    visiting.delete(id);

    const stats = { ocrCount, totalCount };
    result.set(id, stats);
    return stats;
  }

  for (const id of index.byId.keys()) {
    compute(id);
  }
  return result;
}

/** 「全部文件」根统计：按整个 PDF 列表统计，包含未归入任何文件夹的根级文档。 */
export function computeAllPdfStats(pdfs: PdfInfo[]): FolderStats {
  let ocrCount = 0;
  for (const pdf of pdfs) {
    if (pdf.status === 'done') ocrCount++;
  }
  return { ocrCount, totalCount: pdfs.length };
}
