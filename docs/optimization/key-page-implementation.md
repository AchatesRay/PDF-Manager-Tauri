# 关键页优先索引改造 — 实施与验收记录

> 对应方案：[key-page-selective-ocr-redesign.md](./key-page-selective-ocr-redesign.md)
> 实施日期：2026-12-30
> 实施方式：按 Phase 0 → Phase 3 分阶段推进，每阶段完成即记录可验证证据。

---

## Phase 0 — 环境确认、基线与测试口径

### 0.1 构建环境实测

| 项目 | 结果 | 说明 |
| --- | --- | --- |
| `cargo` / `rustc` | 不可用 | PATH 中不存在；`%USERPROFILE%\.cargo\bin\cargo.exe` 不存在 |
| VS 2022 BuildTools `vcvars64.bat` | 不可用 | 两个候选安装路径均不存在 |
| Node.js / npm | 可用 | Node v24.13.0，npm 11.6.2 |
| `npm run build` | 可用（前端） | Vite 5 + Svelte 4，作为本机前端验证手段 |
| 仓库内 PDF 样本 | 无 | 递归查找 `*.pdf` 为空；真实合同基准集需由使用方另行提供 |

**结论**：本机可以对前端做构建验证；`src-tauri` 的 `cargo check` / `cargo test` 以及
真实 PDF 的端到端验收，必须在具备 Rust + MSVC 工具链的机器上执行。此限制与
`.qagent/MEMORY.md` m18 一致，不因本次改造而改变。

### 0.2 既有测试基线（源文件静态统计）

| 测试文件 | 既有测试数（静态） |
| --- | --- |
| `services/ocr_service.rs` | 19 |
| `services/search_service.rs` | 20 |
| `services/pdf_service.rs` | 11 |
| `services/memory_monitor.rs` | 5 |
| `db/tests.rs` | 6 |
| `services/task_queue.rs` | 8 |
| `services/text_postprocess.rs` | 10 |
| `commands/settings.rs` | 9 |
| `commands/ocr.rs` | 3 |

> 该表是源文件 `#[test]` 静态统计口径；本次无法本机执行 `cargo test`，不伪造通过结果。
> 有工具链机器应在合并前执行完整 `cargo test`。

### 0.3 既有链路核对（改动前事实）

- `start_ocr` → 工作线程 `run_queue_loop` → `for page_num in 1..=page_count` 无条件 OCR；
  `pdf_type` 仅入库、不驱动分流；`detect_type` 在导入时调用整本 `pdf-extract`（有 panic 风险，已由 `catch_unwind` 兜底）。
- 检索为页级整页文本，Tantivy schema 版本 `6`（jieba 整词 + 单字 + bigram），
  版本升级后由 `refill_index_from_db` 从 `pdf_pages.ocr_text` 回填。
- 页面状态只有 `pending/done/error`，无“原生文本 / 已 OCR / 跳过 / 待补扫 / 需复核”来源语义。
- `pdfium` 全进程唯一 worker 线程（`PdfService`）是硬约束：新增原生文本、书签、视觉体检
  必须并入同一 worker 请求通道，不能新起线程 `Pdfium::new`。

### 0.4 Phase 0 验收口径

- [x] 构建环境、测试基线、PDF 样本可得性已实测入档；
- [x] 改动前关键链路已核对；
- [x] 无工具链限制与替代验证路径已明确；
- [ ] 有工具链机器补齐 `cargo check` / `cargo test` 与真实合同基准集（Phase 3 交付时作为外部验收项列出）。

---

## Phase 1 — 原生文本优先 · 关键页路由 · schema v7 · 覆盖度

> 状态：代码已落盘，前端/静态验证通过；Rust 编译与真实 PDF 实测待有工具链机器执行。

### 1.1 Schema v7 与数据模型

- `src-tauri/src/db/schema.rs`
  - `pdfs` 新增：`index_mode`、`index_state`、`indexed_pages`、`key_pages`、`analysis_version`；
  - `pdf_pages` 新增：`text_source`、`page_role`、`is_key`、`key_score`、`key_reasons`、
    `coverage_state`、`coverage_note`、`section_path`、`content_hash`、`pipeline_version`、`printed_page`；
  - 新表：`doc_nodes`、`doc_chunks`、`analysis_jobs`、`analysis_job_pages` 及索引；
  - `MIGRATIONS` 补齐 16 条 ALTER（老库升级路径）；`ocr_status` CHECK 约束保持
    `pending/processing/done/error`，跳过页用 `coverage_state='skipped'` 表达，绝不写 `done`。
- `src-tauri/src/models/indexing.rs`：`IndexMode / IndexState / CoverageState / TextSource / PageRole`
  与 `IndexProgress / IndexCoverage / KeyPageInfo / DocNodeInfo / KeyPageMap / SupplementPage /
  ExpandedSearchResponse`。

### 1.2 原生文本体检与关键页路由（纯函数服务）

- `services/native_text.rs`：`analyze_native_text`（可用性信号）、`clean_native_text`、
  `extract_printed_page_number`。
- `services/contract_roles.rs`：条款锚点、页面角色分类、关键页角色与硬条款判定、`looks_like_toc`。
- `services/page_selector.rs`：`plan_pages`
  - ≤12 页或显式 `full` → 全量；>12 页 → 关键页优先；
  - 预算 `max(6, min(ceil(8% × N), 24))`；必选硬规则页（封面、手动关键页、硬条款、
    续页闭合、无文本尾页签章保护）不占预算；
  - 原生可用/已索引页不进入 OCR 候选；未选中 OCR 候选按分数落为 `pending_scan` 或 `skipped`。
- 内存估算：`commands/index.rs` 在 `plan_pages` 之后按 **`plan.ocr_pages.len()` 实际选中页数**
  调用 `estimate_task_memory`，不再按总页数估算；低内存时沿用 `current_render_dimension` 降分辨率。

### 1.3 pdfium 文档级分析（仍走唯一渲染线程）

- `services/pdf_service.rs`：`RenderRequest` 升级为 `PdfWorkerRequest` 枚举：
  `Render { .. }` / `AnalyzeDocument { .. }`，两条路径共用全进程唯一 pdfium 线程与 panic 熔断计数。
- `analyze_document(path, include_visual)`：逐页原生文本体检 + 书签 + 可选 320px 低分辨率视觉体检；
  视觉体检只对无可用原生文本的页执行；单页文本/渲染失败不中断整本。
- 书签层级：按 `first_child / next_sibling` 递归 DFS 计算真实 level（避免 `parent()` 链只返回一层的问题），
  并限制深度 16 / 条目 1000 防止畸形书签环。
- 单测：`measure_visual_pixels` RGBA/BGRA 红章识别、`label`/书签 API 编译期核对。

### 1.4 关键页索引管线与新命令

- `src-tauri/src/commands/index.rs`（新增）
  - 命令：`start_index`、`get_index_coverage`、`get_key_page_map`、`set_page_key`、
    `ocr_page`、`search_with_expansion`、`cancel_index_job`；
  - `start_index` 同步命令只校验/占槽/清理后立即返回；`force=true` 先删 DB 页/结构并同步
    `SearchService::delete_pdf`（m4），再启动独立工作线程；
  - 工作线程 13 步：建 `analysis_jobs` → 读已有页（增量复用）→ 文档分析 → 构建页级信号 →
    扫描件探测（封面/目录候选/尾页）→ 目录/书签锚点 → `plan_pages` → 写原生页 → 关键页 OCR →
    页级元数据回写（失败/跳过/待补扫如实记录）→ 章节树与父子分块落库 → `replace_pages` 回写检索 →
    汇总最终状态与事件；
  - 取消：`IndexRuntime` 协作式取消，页边界生效，最终落 `index_state='cancelled'`；
  - 异常兜底：工作线程 `catch_unwind`，失败/panic 均更新 `pdfs` 与 `analysis_jobs` 并推送错误事件（m12）；
  - 重启恢复：启动时收集 `analysis_jobs.status='running'` 的 PDF 并后台续跑
    （`collect_interrupted_index_jobs` / `resume_interrupted_index_jobs`），已落库页面复用实现页级续跑；
  - 并发互斥：主索引与单页补扫互斥（`IndexRuntime::try_begin` 检查 `has_active_supplement`），
    且 `start_index` 先占槽再做 force 清理，避免并发时半清空数据库。
- `commands/ocr.rs::process_page`：旧全量管线同步写新列（`text_source='ocr'`、`coverage_state='ocr'`、
  `content_hash`、`pipeline_version=7`），UPDATE 优先 + INSERT fallback。
- `commands/mod.rs`、`lib.rs`：注册 7 条命令并 `app.manage(IndexRuntime)`。
- `services/search_service.rs`：索引版本 `6 → 7`；版本不匹配备份重建后由既有
  `refill_index_from_db` 从 DB 回填（m15）。

### 1.5 前端覆盖度与状态

- `src/lib/api/index.ts`：新增全部 TS 类型与 7 个 API 函数，`PdfInfo` 增补索引字段。
- `src/lib/stores/index.ts`：`indexProgress`、`indexRevision`、`showKeyPageMap`、`keyPageMapPdfId`、
  `searchCoverageNotice`。
- `PdfList.svelte`：批量入口改用 `startIndex`、监听 `index-progress`、取消优先 `cancelIndexJob`、
  增加“地图”入口；`PdfListItem.svelte` 展示索引状态（如“关键页 8/60”）与地图按钮；
- `SearchBar.svelte` 改用 `searchWithExpansion`；`SearchResults.svelte` 展示覆盖度提示条。

### 1.6 本阶段改动文件

```
src-tauri/src/commands/index.rs        (新增)
src-tauri/src/commands/mod.rs
src-tauri/src/commands/ocr.rs
src-tauri/src/db/schema.rs
src-tauri/src/db/tests.rs
src-tauri/src/lib.rs
src-tauri/src/models/indexing.rs       (新增)
src-tauri/src/models/mod.rs
src-tauri/src/models/pdf.rs
src-tauri/src/commands/pdf.rs
src-tauri/src/commands/search.rs
src-tauri/src/services/native_text.rs  (新增)
src-tauri/src/services/contract_roles.rs (新增)
src-tauri/src/services/page_selector.rs  (新增)
src-tauri/src/services/pdf_service.rs
src-tauri/src/services/search_service.rs
src-tauri/src/services/index_job.rs    (新增)
src-tauri/src/services/mod.rs
src/lib/api/index.ts
src/lib/stores/index.ts
src/lib/components/PdfList.svelte
src/lib/components/PdfListItem.svelte
src/lib/components/SearchBar.svelte
src/lib/components/SearchResults.svelte
src/lib/components/App.svelte
```

---

## Phase 2 — 目录解析 · 章节树 · 父子分块 · 查询补扫 · 关键页地图

> 状态：代码已落盘，前端/静态验证通过；Rust 编译与真实 PDF 实测待有工具链机器执行。

### 2.1 目录解析与章节结构

- `services/toc_parser.rs`：`parse_toc_line / parse_toc_text / parse_toc_pages`（点线/空格目录行、
  页码提取）、`estimate_page_offset`（页脚页码与目录末页校准偏移）、`resolve_toc`（映射到物理页）。
- `services/structure_builder.rs`：`build_structure` 以“书签 > 目录 > 标题启发式”生成章节节点树与
  每页 `section_path`；书签非空即启用（不再要求 ≥2 条）。
- `services/chunk_service.rs`：`build_chunks` 生成父子分块（section 父块 + 子块，带 `node_id`、
  `parent_chunk_id`、`section_path`、`content_hash`、`token_count`、`role`）。
- 落库：`doc_nodes`、`doc_chunks` 每次索引幂等重建，回填 `pdf_pages.section_path`。

### 2.2 检索增强与查询时补扫

- `services/query_expander.rs`：意图识别（金额/付款/交付/违约/验收等）、查询扩展词、建议页角色、
  检索词提取。
- `commands/index.rs::search_with_expansion`
  - 先原查询检索（limit 50）；结果 <5 条时合并扩展词结果（最多 6 个、各 20 条），按 `page_id`
    去重后按分数排序截断 50；
  - 同一 SQL 统计 `pending_scan` 总数并返回最多 8 个候选项，按查询意图/角色/文件名/章节路径重排；
  - 结果 <3 条且存在候选项时，后台自动补扫最多 3 页（跳过正在主索引的 PDF、按 (pdf_id,page)
    去重）；
  - 响应携带 `pending_scan_pages`、`scan_started`、`expanded_terms`、`coverage_notice`；无结果时明确
    提示“仍有 N 个高价值页面尚未 OCR 扫描”，避免静默漏检。
- 单页补扫：`ocr_page` / `spawn_supplement_page` / `run_supplement_page`
  - 渲染 → OCR → 写 `pdf_pages` → `replace_pages` 增量写检索 → 刷新 `pdfs.indexed_pages` → 推送
    `supplement` 进度事件；
  - 与主索引互斥、同页去重；低内存降分辨率。

### 2.3 关键页地图 UI

- `src/lib/components/KeyPageMapDialog.svelte`（新增，挂载于 `App.svelte`）
  - 顶部：文件名、索引状态、模式；操作：关键页索引 / 全量重索引 / 取消任务 / 关闭；
  - 覆盖度条：可搜索页、覆盖率、原生文本、OCR、待补扫、已跳过、关键页数；
  - 页面网格：按 `coverage_state` 着色、关键页角标；章节树；
  - 选中页详情：角色、分数、原因、章节路径、印刷页码、字符数、预览；
  - 操作：标记/取消关键页、单页补扫、跳转查看此页；
  - 监听 `indexRevision` 自动刷新；切换 PDF / 关闭重开均重新拉取，避免显示旧数据；
  - 运行中显示实时阶段与进度。

### 2.4 本阶段改动文件

```
src-tauri/src/services/toc_parser.rs       (新增)
src-tauri/src/services/structure_builder.rs (新增)
src-tauri/src/services/chunk_service.rs    (新增)
src-tauri/src/services/query_expander.rs   (新增)
src-tauri/src/commands/index.rs            (补扫/扩展搜索)
src/lib/components/KeyPageMapDialog.svelte (新增)
src/lib/components/App.svelte
```

---

## Phase 3 — 测试、回归红线与验收

> 状态：单元测试与静态门禁已补齐；本地无 Rust/MSVC 工具链（m18），
> `cargo check` / `cargo test` 与真实 PDF 端到端验收**尚未执行**，不伪造通过结果。
>
> 完整测试计划（D1–D13 夹具、44 个单元测试盘点、A–F 组 36 个集成/端到端/性能用例、红线追踪、
> 执行记录模板）见：[key-page-test-plan.md](./key-page-test-plan.md)。

### 3.1 新增/补齐的测试（源文件静态统计）

| 模块 | `#[test]` 数 | 覆盖点 |
| --- | --- | --- |
| `services/native_text.rs` | 6 | 文本质量判定、清洗、印刷页码提取 |
| `services/contract_roles.rs` | 4 | 角色分类、条款锚点、硬条款、目录特征 |
| `services/page_selector.rs` | 6 | 短文档全量、预算、必选不占预算、续页闭合、跳过语义 |
| `services/toc_parser.rs` | 5 | 目录行/页解析、偏移估算、物理页解析 |
| `services/structure_builder.rs` | 3 | 书签优先、目录降级、章节路径 |
| `services/chunk_service.rs` | 3 | 父子分块、token、哈希 |
| `services/query_expander.rs` | 3 | 意图、扩展词、角色建议 |
| `services/index_job.rs` | 3 | 主任务互斥、补扫互斥、取消语义 |
| `commands/index.rs` | 7 | 模式解析、覆盖度诚实统计、手动关键页理由、旧 OCR 兼容、
待补扫排序、检索过滤、中断任务收集 |
| `db/tests.rs` | 7 | schema v7 表/列门禁、跳过页不得写 `done` 约束回归（含原有 6 个） |
| `services/pdf_service.rs` | 13 | 含新增视觉信号 2 个；渲染线程 panic/熔断回归保留 |
| `services/memory_monitor.rs` | 6 | 新增“内存估算与实际选中页数/2 页峰值一致” |

合计新增 44 个测试用例（新增模块 40 个 + 既有模块补充 4 个，按 `#[test]` 静态计数）。

### 3.2 本机可执行的验证（已通过）

| 验证 | 结果 | 证据 |
| --- | --- | --- |
| `npx tsc --noEmit` | 通过（exit 0） | 全前端 TypeScript 类型检查无报错 |
| `npm run build` | 通过 | `✓ 66 modules transformed`，`dist/assets/index-*.js` 130.80 kB，3.58s；STDERR 仅既有/新增 a11y 警告 |
| Rust 括号/字符串平衡静态检查 | 通过 | 16 个改动/新增 Rust 文件（含 `lib.rs`、`memory_monitor.rs`）全部 OK |
| `cargo check` / `cargo test` | **未执行** | 本机无 `cargo`/`rustc`/MSVC BuildTools（Phase 0.1、m18） |
| 真实 PDF 基准与端到端 | **未执行** | 仓库内无 PDF 样本 |

### 3.3 回归红线代码级核对

| 红线 | 核对结论 | 证据 |
| --- | --- | --- |
| m1 不默认启用二值化/Sauvola | 未改预处理默认路径 | `PreprocessMode::default()` 仍为 `Auto`，未新增二值化调用 |
| m3 部分页失败/跳过不得标 `done` | 已遵守 | 步骤 10 以“本次实际 OCR 成功页集合”写覆盖度：失败→`pending_scan`、跳过→`skipped`，不再信任旧 `native/ocr` 残值；schema 约束测试 |
| m4 `force` 必须删 Tantivy 索引 | 已遵守 | `start_index(force=true)` 清 DB 后调用 `SearchService::delete_pdf` |
| m11 热路径不用 `pdf-extract` | 已遵守 | 新管线仅用 `PdfService::analyze_document`（pdfium）；`pdf-extract` 仍只在既有 `extract_text` |
| m12 同步命令不跑完整管线 | 已遵守 | `start_index` 立即返回，独立工作线程 + `catch_unwind` + 失败状态回写 |
| m13 pdfium 全进程唯一线程 | 已遵守 | 新增 `PdfWorkerRequest::AnalyzeDocument` 复用唯一 worker；全仓仅 `with_pdfium` 内一处 `Pdfium::new` |
| m15 索引版本升级须从 DB 回填 | 已遵守 | `current_version="7"` + 既有 `refill_index_from_db` 启动回填 |
| m10 持锁不回调重取同锁 | 代码级核对 | 新管线锁段内不调用会重取同一 Mutex 的回调/命令；回调前释放 DB/Tantivy 锁 |
| 单 OCR 实例/单 worker | 已遵守 | 唯一 `Mutex<OcrService>`；补扫线程串行争用该实例 |
| 内存估算按实际选中页数 | 已遵守 | `index.rs` 使用 `plan.ocr_pages.len()`；`memory_monitor` 新增回归测试 |

### 3.4 已知偏差与后续项（如实列出）

1. **查询时自动补扫上限为 3 页**（方案 §13 建议单次最多 8 页）：响应返回前 8 个候选页，
   但后台自动启动限 3 页，避免多线程同时争用唯一 OCR 实例与内存峰值；其余候选由用户在
   关键页地图中手动补扫。后续可改为单 worker 补扫队列以支持 ≥8 页顺序补扫。
2. **`needs_review` 质量闸门尚未接入主流程**：schema/覆盖度/UI 已支持 `needs_review`，但 OCR
   空文本、低置信、乱码比例的自动判级尚未实现；空文本 OCR 页当前写 `coverage_state='ocr'`，
   不计入可搜索页但不提示复核。建议作为下一阶段（OCR 质量闸门）补齐。
3. **重启续跑会重新计算路由**：已完成页复用不重复 OCR，但若中断前已消耗部分预算，重算时
   已 OCR 页不占预算，可能再补做一批候选页；如需严格预算一致，需要持久化 `plan_pages` 结果。
4. **模式入口**：支持 `auto / key_page / full`；方案建议的“快速/标准/深度”预设档位 UI 未实现。
5. **Phase 3 可选语义检索默认关闭、未实现**（方案要求默认关闭且按基准收益再决定）。

### 3.5 外部验收清单（交给有 Rust + MSVC 工具链的机器）

```powershell
# 1) 环境
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
cd src-tauri
cargo check
cargo test

# 2) 前端回归
cd ..
npm run build
```

必测场景（对应方案 §11.3）：

- [ ] 数字版 PDF：0 次 OCR、全部页可搜索（`native_pages == page_count`）；
- [ ] 扫描版有目录合同：目录解析、页码偏移、跨页条款闭合；
- [ ] 扫描版无目录合同：降级不崩溃、预算生效、UI 提示明确；
- [ ] 混合版：逐页原生/OCR 分流正确；
- [ ] 加密/损坏/0 页/单页/空白页不崩溃；
- [ ] 罗马数字 + 阿拉伯数字混排页码偏移；
- [ ] 查询扩展：未索引页含答案 → 自动补扫后重查命中；
- [ ] 取消任务与重启恢复：页级断点续跑（`analysis_jobs.status='running'` 自动续跑）；
- [ ] 搜索索引 v6→v7：启动自动备份重建并回填，旧数据可搜；
- [ ] `force` 重建后无旧 Tantivy 残留；
- [ ] 低内存模式下降分辨率不崩溃；
- [ ] 记录 MustIncludeRecall、KeySectionRecall、OcrPageRatio、TimeToFirstSearchable、
      QueryEvidenceRecall@5、ExpansionRecall、SilentMissRate、FieldF1 基线。

### 3.6 交付结论

- Phase 0–2 的全部代码、UI 与 Phase 3 的单元测试/文档均已落盘；
- 本机验证：TypeScript 类型检查、Vite 构建、Rust 静态括号检查通过；
- **未完成/未验证**：`cargo check`、`cargo test`、真实 PDF 端到端与基准指标。
  在工具链机器跑通上述外部验收清单前，不应宣称运行时验收通过。
