# 水印入口、预览与忽略改造

> 日期：2027-01-02
> 状态：方案已落盘，按此实施

## 1. 背景与问题

1. 水印入口原先放在应用原生菜单「工具 → 水印处理」。Windows 窗口最大化时菜单栏贴边被裁切，只露出半个「具」字；且单独一条菜单栏在界面中显得多余。
2. 水印窗口只列出候选水印的文字说明，无法直接看到 PDF 页面，用户无法确认检测到的水印内容是否真实、位置是否对应。
3. 检测到的部分水印用户不需要处理，但每次打开窗口都会再次列出提醒，缺少「不再提醒」能力。

## 2. 改造目标

### 2.1 主界面入口（去掉菜单栏）

- 移除 `src-tauri/src/lib.rs` 中 `app.set_menu(...)` 与 `on_menu_event(...)`，程序不再显示原生菜单栏。
- 在 `src/lib/components/PdfList.svelte` 顶部操作区「✓ 模型已就绪」右侧新增「水印处理」按钮（带水滴图标）。
- 点击后调用新命令 `open_watermark_window`：若窗口已存在则还原并聚焦，否则创建独立窗口 `watermark`（默认 1240×800，最小 900×620）。
- 独立窗口布局与交互不变，仍不修改主界面布局。

### 2.2 水印窗口 PDF 预览

- 水印窗口改为左右分栏：左侧候选列表，右侧固定预览面板。
- 每个候选水印行新增「预览」按钮，点击候选文字区域也会打开预览；默认定位到该水印的首个涉及页。
- 预览通过已有 `render_pdf_page` 命令渲染（jpeg，最长边 2000px），复用唯一 pdfium worker，不新增渲染线程。
- 预览面板能力：
  - 显示文件名、当前候选类型/标签/说明；
  - 文档页码「上一页 / 下一页」自由翻页；
  - 「水印涉及页」快捷跳转按钮；
  - 点击图片打开大图灯箱（Esc 或点击关闭）；
  - 前端按 `pdfId:page` 缓存最近 12 张图，翻回不重复渲染。
- 切换预览/翻页用请求序号防竞态，过期响应直接丢弃。

### 2.3 忽略水印（以后不再提醒）

- 每个候选水印行新增「忽略」按钮；点击后：
  - 调用新命令 `ignore_watermark(pdf_id, candidate_id, kind, label)` 写入数据库；
  - 立即从当前列表移除该候选；该文件无剩余候选时整行移除；
  - 提示「已忽略……以后扫描不再提醒，可在已忽略中恢复」。
- 持久化：SCHEMA 新增表
  `ignored_watermarks(id, pdf_id, candidate_id, kind, label, created_at, UNIQUE(pdf_id, candidate_id))`，
  旧库启动执行 `CREATE TABLE IF NOT EXISTS` 自动建表，无需 ALTER 迁移。
- 检测过滤：`detect_watermarks` 读取该 PDF 的已忽略 candidate_id 集合，返回前过滤，并在 `WatermarkReport.ignored_count` 中返回过滤数量。
- 候选 ID 由水印文本/样式哈希、对象号或批注签名生成，同一 PDF 内容不变时跨次扫描稳定，保证忽略可持续生效。
- 管理恢复：摘要栏新增「已忽略 N」入口，打开弹窗列出已忽略水印（文件名、类型、标签），每条可「恢复」；恢复后调用 `unignore_watermark`，并立即重新检测该 PDF，若仍有候选则重新出现在列表中。
- 联动清理：删除 PDF 时在同一事务内 `DELETE FROM ignored_watermarks WHERE pdf_id = ?1`，不留孤儿记录。

## 3. 涉及文件

| 模块 | 文件 | 改动 |
| --- | --- | --- |
| 后端入口 | `src-tauri/src/lib.rs` | 删除原生菜单与菜单事件；注册 4 个新命令 |
| 后端命令 | `src-tauri/src/commands/watermark.rs` | 新增 `open_watermark_window`、`ignore_watermark`、`unignore_watermark`、`list_ignored_watermarks`；`detect_watermarks` 过滤已忽略 |
| 后端命令 | `src-tauri/src/commands/pdf.rs` | `delete_pdf` 事务内清理 `ignored_watermarks` |
| 后端模型 | `src-tauri/src/models/watermark.rs` | `WatermarkReport` 增加 `ignored_count`；新增 `IgnoredWatermark` |
| 数据库 | `src-tauri/src/db/schema.rs` | SCHEMA 增加 `ignored_watermarks` 表与索引 |
| 前端 API | `src/lib/api/index.ts` | 新增类型与 4 个 invoke 封装 |
| 主界面 | `src/lib/components/PdfList.svelte` | 模型状态旁新增「水印处理」按钮 |
| 水印窗口 | `src/lib/components/WatermarkApp.svelte` | 预览分栏、候选预览/忽略按钮、已忽略弹窗与恢复 |
| 文档 | `README.md`、`TODO.md` | 更新入口说明与待办交接 |

## 4. 风险与边界

- 忽略记录只影响水印检测提示，不修改 PDF、不影响搜索与 OCR。
- 预览依赖现有 `render_pdf_page`，仅渲染当前页，不缓存整本 PDF 到磁盘。
- 已忽略候选若因文件内容大改导致候选 ID 变化，会重新提示，不会误隐藏新水印；可在「已忽略」中手动恢复任何条目。
- 不涉及 OCR 主路径、二值化开关或搜索索引逻辑。

## 5. 验证

1. 前端：`npx tsc --noEmit`、`npm run build`。
2. 后端：推送后由 GitHub Actions 执行 `cargo test --lib` 与 release 构建；本机无 Rust/MSVC 工具链，不宣称本地 cargo 通过。
3. 实机：安装 CI 产物后验证：主界面无菜单栏、模型状态旁有水印处理按钮、打开窗口可预览并翻页/放大、点忽略后重新扫描不再出现、已忽略弹窗可恢复、重启后忽略记录仍生效。
