# 旧版 OCR 数据修复与索引重启问题整改方案（2026-12-30）

## 背景与证据

对已安装旧版（exe 1.2.0，构建于 2026-10-27）的真实数据目录（`F:\03投标资料\合同盖章扫描件\pdf-manager`）
做只读分析后确认以下问题（证据截图在 `.qagent/output/pdf-data-analysis-20261230/`）：

1. **启动阻断（P0）**：`SCHEMA` 在 `MIGRATIONS` 之前执行
   `CREATE INDEX ... ON pdfs(index_state)` / `pdf_pages(coverage_state)`。旧库没有这两列，
   `init_database` 在 SCHEMA 阶段返回 Err，Tauri setup 失败，新版无法启动；且此前 `doc_nodes`
   等新表已建，库停在半升级态（已在旧库副本上复现 `no such column: index_state`）。
2. **旧数据字段未回填（P0）**：v7 迁移只做了 `ALTER TABLE ... DEFAULT`，旧 OCR 页仍是
   `coverage_state='unindexed'`、`text_source='none'`；`pdfs.index_state='not_started'`、
   `indexed_pages=0`，覆盖度/关键页地图显示 0%。
3. **WAL 落盘（P1）**：退出应用或备份时未 checkpoint，`pdf-manager.db-wal` 约 4 MB；
   只复制主库会丢失 `id=124` 的 66 页（28/94）并复活已删除的 `id=135`。
4. **OCR 分辨率与分块失效（P1）**：默认 `DEFAULT_OCR_MAX_IMAGE_DIMENSION=1000`，
   且 `recognize_with_tiling` 先按 max_dimension 把整页缩到约 707×1000 再分 1200 横带，
   永远只有 1 块；小字体/证书/表格页漏识严重。
5. **可疑页无兜底（P1）**：证书插图（`id=172` p661-682）、侧转页（`id=193` p30）、
   彩色封面（`id=133` p1）、密集截图页文本产量接近 0，但页面明显有墨迹内容。
6. **文字型 PDF 重复 OCR（P1）**：7 个 text 型 PDF 的 1444 页全部跑了 OCR；
   `detect_type` 依赖 `pdf-extract`，遇到 CMap 断言/panic 回退为 `scanned`，造成 13 个文件误判；
   索引管线在已有旧 OCR 页时优先复用 OCR 文本，不会切换为原生文本。

## 整改范围（严格按用户指定顺序）

### 1. 修复启动阻断
- 从 `SCHEMA` 移除依赖 v7 新列的 `idx_pdfs_index_state`、`idx_pages_coverage`；
- 将两个索引移到 `MIGRATIONS` 末尾（在全部 `ALTER TABLE` 之后执行）；
- 抽出 `db::run_schema_and_migrations` 供 `init_database` 与升级回归测试共用。

### 2. 补齐旧数据迁移
- 迁移中回填旧 OCR 页：`ocr_status='done'` 且仍为默认值（`coverage_state='unindexed'`、
  `text_source='none'`）→ `text_source='ocr'`、`coverage_state='ocr'`；
- 回填 PDF 索引状态（仅 `index_state='not_started'` 且有 done 页的旧数据）：
  - `indexed_pages` = 非空 OCR 文本页数；
  - 全部页 `ocr_status='done'` → `index_state='full_ready'`、`status='done'`；
  - 部分 done → `partial_error`；无 done 页保持 `not_started`；
- 回填 SQL 均带“旧默认值”守卫，重复启动幂等。

### 3. WAL checkpoint
- `db` 增加 `checkpoint_wal(&Connection)`（`PRAGMA wal_checkpoint(TRUNCATE)`，
  busy 时记录告警不阻断退出）；
- `lib.rs` 的 Tauri `RunEvent::Exit` 中获取 `Db` 状态并 checkpoint；
- `set_data_dir` 迁移复制前复用同一 helper（原有行为保留）。

### 4. OCR 默认分辨率 + 先分块再缩放
- `DEFAULT_OCR_MAX_IMAGE_DIMENSION`：1000 → 2000（前端占位提示同步为 2000）；
- `recognize_with_tiling`：先按**原始渲染尺寸**计算全宽横带，再裁剪每个分块，
  仅当分块超过 `max_dimension` 时对分块缩放；坐标仍按整页归一化；
- 小图路径同样遵守 `max_dimension` 上限（仅缩小，不放大）；
- 保留 m14 口径：只做全宽横带、向上取整、圆整重叠、去重大框胜出。

### 5. 可疑页兜底（低文本 + 有墨迹）
- 在 OCR 服务中新增：
  - `measure_visual_signal`（缩到 320px 宽，与应用视觉体检同口径统计墨迹/红章占比）；
  - 判据：非空白字符数 < 24 且 `ink_ratio >= 0.00025`（纯空白/仅红章不触发）；
  - 方向探测：先用 0° 结果，可疑时依次尝试 90°/180°/270° 旋转，取有效字符最多者，
    并把区域坐标反变换回原页面方向；
  - 高分辨率重识别：可疑页在内存允许时以 2400~3000px 重渲染，用最佳角度重识别，
    仅当有效字符数提升时替换结果；高分辨率失败只告警，不使整页失败；低内存时跳过高分辨率。
- `commands/index.rs::ocr_page_core` 与旧全量路径 `commands/ocr.rs::process_page` 共用该兜底。

### 6. 文字型 PDF 原生文本优先 + 修正类型
- `PdfService::detect_type` 改用 pdfium 文档分析（逐页 `NativeTextMetrics.usable`）：
  `usable >= 50%` → text；`>0` → mixed；否则 scanned；分析失败仍回退 scanned（不 panic）；
- 索引管线 `run_index_job_inner`：
  - 原生文本可用时**覆盖**旧 OCR 文本（本页标记为待写原生文本），不再走 OCR；
  - 依据原生可用页占比重新判定并写回 `pdfs.pdf_type`；
  - 旧扫描件中已有 OCR 文本的页仍直接复用，避免重复 OCR；
- 全量 `force` 重索引文字型 PDF 时，原生可用页只写原生文本、不调用 OCR。

## 验证计划

- 新增 Rust 单测（本机无 Rust/MSVC 工具链，仅落盘，待有工具链机器执行）：
  - `db::tests`：模拟旧版 v6 库（含 done OCR 页、无 v7 列）执行 `run_schema_and_migrations`，
    断言不报错、v7 列/索引存在、旧数据回填正确、二次执行幂等；
  - `ocr_service::tests`：分块方案先分块后缩放（1414×2000 + max 1000 得到多块且每块 ≤1000）、
    旋转区域坐标反变换、可疑判据（空白/红章不触发）、文本评分；
  - `pdf_service::tests`：`classify_pdf_type` 阈值（text/mixed/scanned）；
  - `index.rs` 现有测试保持通过（legacy done 页仍被识别为已索引）。
- 前端：`npm run build`、`npx tsc --noEmit`（如项目配置支持）。
- 真实旧库回归（有工具链机器）：拷贝真实数据目录副本 → 启动/初始化 → 查询覆盖度与关键页地图 →
  验证 `pdf-manager.db-wal` 在退出后清空、重索引文字型 PDF 不再重复 OCR。

## 风险与回滚

- 迁移只改写仍是旧默认值的行，不覆盖 v7 新数据；
- 可疑页兜底仅针对“低文本且页面有墨迹”的页，正常页不增加 OCR 次数；高分辨率重识别受低内存保护；
- `detect_type` 改为 pdfium 后，若 pdfium 不可用则回退扫描型，与旧行为一致；
- 回滚点：本次改动合并为单个提交，必要时 `git revert`。

## 本次实际验证记录（2026-12-30）

- `npm run build`：通过（66 modules，仅有项目原有 Svelte a11y 警告）。
- `npx tsc --noEmit`：通过，无输出。
- 修改的 9 个 Rust 文件：脚本做括号/字符串/注释平衡检查，全部通过。
- SQL 迁移模拟（Python sqlite3，按 `schema.rs` 实际 SQL 执行）：
  - 全新库：`SCHEMA` + 25 条 `MIGRATIONS` 执行不阻断，两个 v7 索引存在，二次执行幂等；
  - 旧版 v6 表结构 + 样本行：升级无未预期错误，旧 done 页回填为 `ocr/ocr`，
    pending 页保持 `none/unindexed`，全量完成 PDF 回填 `full_ready` + 非空页计数，
    部分完成 PDF 回填 `partial_error`，二次执行不改写；
  - 真实旧库副本（`F:\03投标资料\合同盖章扫描件\pdf-manager`，3810 页 / 71 PDF）：
    升级成功，v7 索引创建；`pdf_pages` 3810 页全部回填 `ocr/ocr`；
    `pdfs` 71 个全部回填 `full_ready`，`indexed_pages` 合计 3713（97 个空文本页不计入可搜索）；
    抽样 `id=172`：712 页全 `ocr`，可搜索 711 页。
- 未执行项（本机无 Rust/MSVC 工具链，m18）：`cargo check`、`cargo test`、
  真实 Tauri 应用启动/退出 checkpoint/真实 OCR 识别回归。需在有工具链机器上补跑。
- 合并远端 `4a94514`（关键页改造的编译错误与单测缺陷修复）后，重新执行前端构建、
  `tsc`、括号平衡检查与 `git diff --check`，均通过；代码以变基后的提交为准。
