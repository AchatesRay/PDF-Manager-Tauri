# PDF 水印识别与原地删除

> 日期：2027-01-01
> 状态：已实现（前端 `tsc`/`build` 通过；后端待带 Rust/MSVC 工具链机器编译与实测）

## 1. 目标

在 PDF Manager 中增加独立的「水印处理」窗口：

1. 不修改主界面布局与现有交互。
2. 自动扫描文档库中的 PDF，仅列出检测到水印的文档。
3. 展示每个候选水印的类型、文字/说明、涉及页数，由用户勾选确认。
4. 确认后直接修改原 PDF（不生成副本、不新增文档记录）。
5. 处理完成后同步清理受影响的旧索引内容，避免继续搜索到已删除的水印文字。

## 2. 范围

### 支持（PDF 图层水印）

- 文字水印：旋转、浅色、半透明、大字号、页内重复、多页重复、常见水印关键词。
- 批注/图章水印：`/Subtype /Watermark`，或水印关键词/外观文本匹配的 Stamp / FreeText 批注。
- 明确标记的水印内容：`/Artifact` + `/Subtype /Watermark`、OCG 名称含 Watermark/水印 的标记内容块。
- 窗体/图片 XObject：被标记为水印、资源名含 Watermark/水印、内含水印文字特征，或页内/多页重复绘制的小图片对象。

### 不支持（只提示，不强行处理）

- 已经和页面扫描图片合并在一起的水印（图像修复不可逆，容易损伤正文）。
- 加密 PDF：提示先解密。

## 3. 入口与界面

- 入口：应用菜单「工具 → 水印处理」，打开独立窗口 `watermark`。
- 主界面 `App.svelte`、`PdfList.svelte`、`PdfListItem.svelte`、`PdfViewer.svelte`、`stores/index.ts` 不改。
- 独立前端入口：`watermark.html` + `src/watermark.ts` + `src/lib/components/WatermarkApp.svelte`。
- 交互流程：
  1. 窗口打开后自动扫描文档库（可停止/重新识别）。
  2. 扫描结果只展示带水印的 PDF，显示扫描进度与失败列表。
  3. 每个 PDF 下展示候选水印及复选框（按 `auto_selected` 默认勾选高置信项，低置信项需手动勾选），可展开/收起。
  4. 点击「确认处理选中项」→ 二次确认（明确提示直接修改原文件、不保留副本）。
  5. 逐个 PDF 原地处理；成功后重新检测该 PDF，仍有剩余水印则保留在列表，否则移除。

## 4. 后端设计

### 4.1 模块

- `src-tauri/src/models/watermark.rs`：候选水印、检测报告、删除结果数据结构。
- `src-tauri/src/services/watermark_service.rs`：
  - 加载 PDF（加密拒绝）。
  - 解析每页内容流、资源、字体编码、图形状态（颜色/透明度/CTM/文本矩阵）。
  - 识别文字、批注、Artifact/OCG、XObject、图片水印并生成稳定候选 ID。
  - 按候选 ID 复检并删除对应操作/批注/XObject 引用。
  - 写入同目录临时文件并验证页数、目标水印已消失，再替换原文件。
- `src-tauri/src/commands/watermark.rs`：
  - `detect_watermarks(pdf_id)`：返回候选水印清单（`spawn_blocking`，不阻塞 IPC）。
  - `remove_watermarks(pdf_id, candidate_ids)`：原地删除、校验替换、清理受影响页缓存与搜索索引、更新文件大小。

### 4.2 识别规则（保守 + 可人工复核）

- 显式水印：Artifact Watermark / Watermark 批注 / OCG 水印名称，置信度最高。
- 文字水印：
  - 关键词（机密/保密/内部/仅供/严禁/样本/草稿/watermark/confidential/draft/sample 等）
    + 旋转/浅色/半透明/重复/大字号之一。
  - 非水平（旋转角明显）+ 浅色/半透明/页内重复/多页重复/大字号之一。
  - 多页重复短文本 + 页内重复 + 浅色/半透明/旋转。
  - 过滤正常正文：长段落、过小字号、普通深色水平页眉页脚不进入候选。
- XObject：
  - 资源名/对象名含 Watermark/水印 等关键词。
  - 内部内容含显式水印或识别出的水印文字特征。
  - 图片对象小尺寸、低透明度且页内/多页重复绘制。
- 所有候选都带 `confidence`、`detail`、`pages`、`occurrences`、`auto_selected`，前端按 `auto_selected` 默认勾选高置信项，最终由用户确认。

### 4.3 删除与安全

- 只删除用户勾选的候选；删除前对源 PDF 重新检测并匹配 ID，避免前端列表过期造成误删。
- 按页重写内容流：移除选中文本对象范围 / Artifact 块 / XObject Do 操作；批注从页 Annots 中移除。
- 原文件写入流程：
  1. 在同目录写唯一临时文件。
  2. `lopdf` 重新加载校验页数与原文件一致。
  3. 重新检测临时文件，确认选中候选 ID 不再出现。
  4. 原文件改名为临时回滚名 → 临时文件改为原文件名 → 删除回滚名；任一步失败恢复原文件。
- 不保留长期副本。
- 处理完成后：
  - 更新 `pdfs.file_size`、`updated_at`。
  - 对实际修改过的页（`affected_pages`）清空 OCR/原生文本缓存与坐标，重置 `ocr_status='pending'`、`text_source='none'`、`coverage_state='unindexed'`、`content_hash=NULL`，等待后续重新索引。
  - 删除该 PDF 的 `doc_chunks` / `doc_nodes` / `pdf_visual_cache` 与视觉缓存指纹，避免旧文本残留。
  - 用剩余可搜索页重建该 PDF 的 Tantivy 搜索索引，避免搜索命中已删水印文字。
  - 更新 `pdfs.indexed_pages` 为实际仍可搜索页数；若为 0 则重置为 `status='pending'`、`index_state='not_started'`，否则标记 `index_state='partial_error'`。

## 5. 前端设计

- `src/lib/api/index.ts`：增加 `WatermarkCandidate`、`WatermarkReport`、`WatermarkRemovalResult` 类型及 `detectWatermarks`、`removeWatermarks`。
- `src/lib/components/WatermarkApp.svelte`：
  - 顶部：标题、说明、开始/停止扫描、进度。
  - 列表：仅带水印 PDF；展开查看候选水印、勾选、全选/取消。
  - 底部：已选统计、确认处理按钮、处理结果提示。
  - 二次确认弹窗：明确「直接修改原文件、不保留副本」。
- `watermark.html`、`src/watermark.ts`：独立窗口入口。
- `vite.config.ts`：多页面构建输入 `index.html` 与 `watermark.html`。
- `src-tauri/capabilities/default.json`：窗口白名单加入 `watermark`。
- `src-tauri/src/lib.rs`：注册命令；创建「工具 → 水印处理」菜单；在独立线程创建/聚焦独立窗口，避免 Windows WebView2 同步创建死锁。

## 6. 验证计划

- Rust 单元测试（`watermark_service.rs`）：
  - 合成 PDF：旋转浅色文字水印可识别，删除后正文保留、水印消失。
  - 合成 PDF：Watermark 批注可识别并移除。
  - 合成 PDF：Artifact Watermark 块可识别并移除。
  - 合成 PDF：多页重复窗体/图片 XObject 可识别。
  - 临时文件校验失败时原文件保持不变。
- 前端：`npx tsc --noEmit`、`npm run build`。
- 后端编译与测试需在带 Rust/MSVC 工具链的机器执行：
  `cargo check`、`cargo test --lib watermark`。
- 本机无 Rust/MSVC 工具链时，不宣称后端编译或运行时验收通过。

## 7. 风险与边界

- 误判：通过人工勾选、保守阈值、正文过滤降低风险。
- 复杂 PDF（压缩/对象流/非标准字体）：识别可能漏检；无法无损判断的扫描件水印只提示。
- 文件被占用：替换失败时返回明确错误，原文件保持不变。
- 旧索引：只清受影响页；其余 OCR 数据保留，减少重复识别成本。
