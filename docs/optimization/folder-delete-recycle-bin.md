# 目录删除改造：非空确认 + 移入系统回收站

日期：2027-01-02
状态：已确认，按方案 A（Windows 系统回收站）实施

## 需求

删除文件夹时：

1. 文件夹下存在文件或子目录（含多级嵌套）时，先提示确认，并说明内容数量与嵌套层级；用户确认后继续删除。
2. 空目录直接删除。
3. 被删内容进入 Windows 系统回收站，而非永久删除。
4. 同步清理应用内的 PDF 记录、搜索索引与缩略图缓存，避免残留。

## 行为口径

| 场景 | 改造前 | 改造后 |
| --- | --- | --- |
| 空目录 | 弹确认后删除 | 直接删除，不弹确认 |
| 有文件/子目录 | 后端直接报错拒绝 | 先弹确认框（文件数、子目录数、最大嵌套层数），确认后整棵目录删除 |
| 物理文件 | `remove_dir_all` 永久删除 | 通过 `SHFileOperationW`（`FOF_ALLOWUNDO`）移入系统回收站 |
| 下级目录 | 不允许存在子目录 | 递归删除所有下级目录 |
| 应用数据 | 只删除该文件夹记录 | 事务内清理子树内 PDF 及其页/队列/结构/分块/分析作业/视觉缓存/已忽略水印，并删除搜索索引、缩略图 |
| 前端状态 | 只刷新文件夹列表 | 同步刷新 PDF 列表；清掉搜索/预览中已删文件的缓存；选中项在被删子树内时切回“全部文件” |

## 接口设计

- `get_folder_delete_info(id) -> FolderDeleteInfo`
  - 返回：文件夹名、子树内 PDF 数、子目录数、最大嵌套深度、物理目录内文件数/子目录数/最大深度、`has_content`。
  - 物理目录扫描使用 `walkdir`，覆盖未登记的遗留文件，避免误删不提示。
- `delete_folder(id, confirmed)` 
  - `confirmed=false` 时若检测到任何文件或子目录，后端再次拦截并返回错误（防绕过前端确认）。
  - 校验物理路径位于存储根目录内，且不与子树外的其他文件夹路径重合。
  - 先将物理目录移入系统回收站；失败则不清理数据库，原记录保持可重试。
  - 再在单事务内清理数据库子树记录；随后清理搜索索引和缩略图。
  - 若个别 PDF 的物理文件不在目标目录内（历史数据/无物理路径），单独移入回收站。

## 系统回收站实现

新增 `src-tauri/src/services/recycle_bin.rs`：

- Windows 下直接调用 `shell32!SHFileOperationW`：`FO_DELETE | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING`。
- 调用前用 `GetDriveTypeW` 确认位于本地固定磁盘；网络位置/可移动磁盘等不支持回收站的情形直接返回错误，不永久删除。
- 路径以双 NUL 结尾的 UTF-16 传入；返回码非 0 或 `fAnyOperationsAborted != 0` 或原路径仍存在时视为失败。
- 非 Windows 平台返回不支持错误（项目目标平台为 Windows）。

## 风险与边界

- 文件夹内文件被其他程序占用时，`SHFileOperationW` 失败，数据库不删除，前端提示失败原因。
- 从系统回收站还原后，应用内目录/OCR 索引记录不会自动恢复，需要重新导入；属于方案 A 的已知取舍。
- 缩略图属于可再生缓存，随删除永久清理，不进入回收站。
- 搜索索引删除失败只记录告警，不阻止物理删除和数据库清理（与现有 `delete_pdf` 行为一致）。

## 改动文件

- `src-tauri/src/services/recycle_bin.rs`（新增）
- `src-tauri/src/services/mod.rs`
- `src-tauri/src/commands/folder.rs`
- `src-tauri/src/lib.rs`
- `src/lib/api/index.ts`
- `src/lib/components/FolderTree.svelte`
- `docs/optimization/folder-delete-recycle-bin.md`（本文件）
- `TODO.md`、`.qagent/MEMORY.md`

## 验证

- 后端单测：子树收集、PDF 子树收集、删除事务清理（全部关联表）、磁盘统计、路径冲突校验（共 6 个，位于 `commands/folder.rs`）。
- `npx tsc --noEmit`、`npm run build` 本地通过；GitHub Actions CI run `53250576401` 通过 `cargo test --lib` 与 release 构建。
- 实机验收（待用户）：空目录直接删；非空目录弹确认并显示数量/层级；确认后物理目录进入 Windows 回收站；取消不删除。
