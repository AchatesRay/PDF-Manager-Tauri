# PDF Manager 全盘核查与「不删功能、性能翻倍」改造方案

- 日期：2027-01-01
- 状态：**仅方案，未删除任何文件、未修改业务代码、未提交**
- 依据：`lei-neat` 只读体检（`scan` / `sweep` / `orphans` / `dupes`）+ 前后端源码核查 + 当前前端构建基线
- 体检产物：
  - `Output/neat-audit-20270101/report.md`
  - `Output/neat-audit-20270101/sweep/sweep.md`
  - `Output/neat-audit-20270101/ledger.json`
  - `Output/neat-audit-20270101/sweep/sweep.json`

---

## 0. 结论摘要

1. **体检报告的 orphan/断链绝大部分不能直接删**：Svelte 单文件组件、`package-lock.json` / `Cargo.lock`、Vite/Svelte/Tauri 配置、capabilities 等均被实际引用或属于构建必需；2 条断链来自 `.github/workflows/build-windows.yml` 中的构建命令/产物路径，属静态扫描误报。
2. **真正可回收体积集中在 `lei-neat` 的 C 档缓存/过程产物**：约 **166.9 MB**（`.qagent/output` 166.09 MB + `src-tauri/gen` 0.29 MB + 本轮体检产物 0.50 MB）；是否连同旧版 `.exe`/发布压缩包一起清理需逐项确认。`node_modules`（65.42 MB）与 `dist`（0.18 MB）不建议直接删除（`dist` 是 Tauri 编译前置条件）。
3. **发现 3 个不在 neat 报告里的真实代码健康问题**：
   - SQLite 未启用 `foreign_keys`，`delete_pdf` 只删 `pdfs/pdf_pages/ocr_queue`，会遗留 `doc_nodes/doc_chunks/analysis_jobs/analysis_job_pages` 孤儿行；
   - `doc_chunks` 当前没有任何读取路径，却在每次索引时逐条写库，且章节/子节点范围重叠会把同一页文本重复写多份；
   - `memory_monitor::get_system_memory_info()` 每次调用 `System::new_all()`，而它在 OCR 每页渲染前都会被调用。
4. **性能瓶颈已定位到可验证的代码路径**：前端目录统计/过滤为 O(P×F) 递归；PDF 列表无虚拟滚动；索引落库逐条 autocommit；Tantivy 每个 PDF/每次移动反复创建 writer + commit + reload；预览默认 2000px PNG + 24 页无字节上限缓存；数据目录迁移在同步命令中复制全量文件；批量索引无全局并发上限。
5. **关于「性能提升 100%」**：纯 OCR 推理耗时受 PP-OCRv5 模型与单实例 pdfium/OCR 锁限制，不可能无条件保证端到端耗时减半。本方案把「翻倍」定义为**可优化环节的延迟/吞吐指标 ≥2x（例如交互延迟、过滤/渲染、SQLite 写入、Tantivy 批量提交、批量移动、搜索候选查询、预览载荷/首屏）**；对以推理为主的端到端索引时间，单列「非推理开销占比」和实测结果，不虚报。
6. **本机限制**：当前机器无 `cargo` / MSVC `vcvars64.bat`，本轮不能执行 `cargo check` / `cargo test`，也不能做真实 PDF 运行时性能测量。历史「152 通过 / 1 ignored」不能当成本轮基线。当前前端已验证：`npx tsc --noEmit` 退出码 0；`npm run build` 通过（66 modules，3.73s，JS 133.09 kB gzip 45.01 kB，存量 a11y 警告）。

---

## 1. 全盘核查结果

### 1.1 仓库与体检基线

| 项目 | 结果 |
|---|---|
| `lei-neat sweep` | 2358 文件 / 241.69 MB |
| `lei-neat scan` | 91 文件 / 26 目录；orphan 38、island 39、断链 2、重复组 1；估算可回收 117 KB |
| 保护件 A1/A2 | 未动 |
| B1 待定（过程产物） | 2 项 / 169.89 KB |
| C1 构建缓存 | 3 项 / 65.60 MB（其中 `node_modules` 65.42 MB、`dist` 0.18 MB） |
| C3 运行日志/过程产物 | 按去重后实际 `.qagent/output` 为 166.09 MB（含旧发布件/解压目录/备份二进制/分析图/日志） |
| C4 临时缓存 | `.cache`、`.qagent/tmp` 均为 0 B |

> 说明：`sweep` 的 C3 列表对 `.qagent/output` 存在父子目录重叠计数；本方案采用实际磁盘扫描值（`.qagent/output` 整体 166.09 MB）作为清理口径。

### 1.2 `lei-neat` 误报与保留项

以下被工具标为 orphan/重复/断链，但核查后确认**不应作为清理项**：

- **活跃 Svelte 组件**：`ModelManagerPanel.svelte`、`FolderTree.svelte`、`PdfViewer.svelte`、`OcrModelSetup.svelte`、`FolderNode.svelte`、`SettingsDialog.svelte`、`SettingsPanel.svelte`、`PdfListItem.svelte` 等均有引用。
- **依赖锁定与构建配置**：`package-lock.json`、`src-tauri/Cargo.lock`、`vite.config.ts`、`svelte.config.js`、`src-tauri/capabilities/default.json`、`src-tauri/tauri.conf.json`、`src/vite-env.d.ts`。
- **项目入口/文档/记忆**：`README.md`、`TODO.md`、`AGENTS.md`、`.qagent/MEMORY.md`、`docs/memory-legacy-20261031.md`、`docs/optimization/*.md`、`LICENSE`、`.gitignore`。
- **2 条断链**：均指向 `.github/workflows/build-windows.yml` 里的 `src-tauri/Cargo.toml` / `pdf-manager-win-x64.zip`（构建参数与产物名，不是失效链接）。
- **重复组**：`src-tauri/gen/schemas/desktop-schema.json` 与 `windows-schema.json` 完全相同；它们属于 Tauri 自动生成物（`.gitignore` 忽略 `src-tauri/gen/`），随 `gen/` 整体按生成物处理即可。
- **`dist/`**：虽然可重建，但 `tauri.conf.json` 的 `frontendDist` 指向 `../dist`；`dist` 不存在会导致 `generate_context!` 编译失败（见长期记忆 m9）。保留。

### 1.3 当前工作区状态（实施前必须保留）

`git status` 当前存在未提交改动：

- 已修改：`.qagent/MEMORY.md`、`.qagent/memory/changes.jsonl`、`.qagent/memory/meta.json`、`src-tauri/src/commands/folder.rs`
- 未跟踪：`.qagent/memory/archive.jsonl`

其中 `folder.rs` 含路径安全与文件夹物理目录删除/重命名保护（`remove_dir_all` 前校验根目录、其他文件夹占用、PDF 数量）。**后续任何实施都不得覆盖该文件已有改动**；如需在 `folder.rs` 上追加优化，先与该 diff 对齐并保留全部保护逻辑。

### 1.4 代码健康问题（不属于 neat 清理，但影响正确性/性能）

| 级别 | 问题 | 证据 | 影响 |
|---|---|---|---|
| P0 | `delete_pdf` 未清理所有关联表，且连接未开 `PRAGMA foreign_keys=ON` | `db/mod.rs:47-66` 只设 WAL/synchronous；`commands/pdf.rs:397-412` 只删 `pdfs`、`pdf_pages`、`ocr_queue` | 删除文件后 `doc_nodes`/`doc_chunks`/`analysis_jobs`/`analysis_job_pages` 残留孤儿行，数据库膨胀、统计失真 |
| P0 | 每次内存检测调用 `System::new_all()` | `services/memory_monitor.rs:33-35`；`commands/index.rs:944-948` 每页调用 | 枚举全部系统进程/CPU/磁盘；OCR 每页前都有固定开销 |
| P0 | SQLite 索引写入逐条 autocommit | `commands/index.rs:1667-1685`、`1816-1907`、`1937-2006` | 一页一次 commit、一个 chunk 一次 commit，大文档索引写放大严重 |
| P1 | `doc_chunks` 无读取路径却同步生成 | 全仓检索：仅 `index.rs` 写入/删除、`schema.rs` 定义、测试检查表 | 纯写入开销；`build_chunks` 对章节/子节点页范围重叠重复收文本，同一页文本可能写 4–6 份 |
| P1 | 封面/目录/尾页探测、视觉体检与后续索引重复分析 | `commands/index.rs:1364-1371` 每次重索引都 `analyze_document(..., true)`；`pdf_service.rs:774-800` 对所有不可用页渲染 320px 体检；`chunk_service.rs:173-203` | 重索引/断点续跑反复渲染整本扫描件；分块写放大 |
| P1 | Tantivy 高频创建 writer/commit/reload | `search_service.rs:353-380,396-429,649-684`；`commands/pdf.rs:606-648` 批量移动每个 PDF 两次提交 | 批量移动 N 个 PDF 触发 2N 次 commit/reload；`move_pdfs` 还是同步命令 |
| P1 | 批量索引无全局并发上限 | `commands/index.rs:811-845` 每个 `start_index` 直接 spawn 线程；`PdfList.svelte:347-376` 循环逐个启动；`IndexRuntime` 只做同 PDF 防重入 | 一次批量 OCR 启动 N 个 worker，N 份文档分析结果驻留内存并争抢 OCR/pdfium/搜索锁 |
| P1 | 预览渲染固定 2000px PNG + base64，缓存无字节上限 | `commands/pdf.rs:702-757`；`PdfViewer.svelte:23-25,105-143`；`PdfService::DEFAULT_MAX_RENDER_DIMENSION=2000` | 预览远超显示需要；24 页 base64 可达数十 MB；PNG 编码与 IPC 载荷大；同步命令阻塞 |
| P1 | 数据目录迁移同步复制全量数据 | `commands/settings.rs:523-727`；`SettingsPanel.svelte:28-44` | 切换数据目录时同步命令可能复制 GB 级 PDF，UI/IPC 长时间冻结且无进度 |
| P1 | 搜索每次都跑待补扫统计/候选查询且 `COALESCE` 阻断索引 | `commands/index.rs:311-365,672-771`；`schema.rs:144-149,220-221` | 有大量 `pending_scan` 行时每次搜索都全表扫描+排序 |
| P1 | 前端目录统计/过滤 O(P×F)，列表全量渲染 | `FolderTree.svelte:166-190`；`FolderNode.svelte:29`；`PdfList.svelte:519-521,673`；`PdfList.svelte:180-189` | 大库切换目录/进度刷新卡顿；全量 DOM 节点 |
| P2 | 索引构建写入冗余词项 | `search_service.rs:290-344` 写入 jieba 整词 + 单字 + bigram；查询侧 `236-287` 只用单字/bigram/ASCII 段 | 写放大与索引体积增加；改动需索引 v8 + 回填与相关性回归 |
| P2 | 批量索引结束后前端反复全量刷新列表 | `PdfList.svelte:142-149` 每个 done/error 都 `loadPdfs()` | 批量任务中 N 次全量 IPC + 重新渲染 |
| P2 | 预览页翻页/搜索导航重复 IPC | `PdfViewer.svelte:111-112` 缓存命中仍取 `getPageOcrInfo`；`SearchResults.svelte:143-169` 同页上/下一个仍取 `getPageMatches` | 无谓请求与锁竞争 |
| P2 | 文档一致性 | `README.md:110-119` 仍把 `models/`、`logs/` 列在可切换数据目录下；`TODO.md` L4/L5/L6 未完成 | 文档与实现（models/logs 固定安装目录）不一致 |

---

## 2. `lei-neat` 清理候选清单（需用户逐条点名，当前未删除）

> 按 `lei-neat` 铁律：当前只给候选，不自动删除。清单一律使用**不重叠**口径，避免父子目录重复计数。

| 编号 | 路径 | 实际大小 | 性质 | 建议 |
|---|---|---:|---|---|
| C-01 | `.qagent/output/`（整体） | 166.09 MB | 运行日志、临时脚本、分析图（2.92 MB）、旧发布解压（`release-c454dfa/extracted` 58.46 MB）、旧版可执行备份（`local-backup-20261231` 58.80 MB） | 建议清空；但若需保留旧版回滚 exe/zip，先指定保留 `local-backup-20261231/` 或 `release-c454dfa/pdf-manager-win-x64.zip` |
| C-01a | └ `.qagent/output/local-backup-20261231/` | 58.80 MB | 旧版 `pdf-manager.exe` + `pdfium.dll` 备份 | 可清；有回滚需要则保留 |
| C-01b | └ `.qagent/output/release-c454dfa/` | 80.16 MB | 旧发布 zip（21.65 MB）+ 解压目录（58.46 MB） | 可清；有回滚需要只保留 zip |
| C-01c | └ 其余日志/脚本/临时文件 | 24.21 MB | shell 输出、分析/构建临时文件 | 建议清 |
| C-02 | `src-tauri/gen/` | 0.29 MB | Tauri 自动生成 schema（gitignore，构建时重建） | 建议清 |
| C-03 | `Output/neat-audit-20270101/` | 0.50 MB | 本轮体检报告（未被 git 跟踪） | 方案确认后清；若要留存证据可移入文档后再清 |
| C-04 | `src-tauri/target/`（空目录） | 0 B | 空构建目录 | 可清（无体积收益） |
| C-05 | `node_modules/` | 65.42 MB | npm 依赖（可由 `npm ci` 重建） | **建议保留**；删除会令本机无法立即前端构建且需联网重装 |
| C-06 | `dist/` | 0.18 MB | 前端构建产物 | **建议保留**（Rust/Tauri 编译要求该目录存在） |
| C-07 | `.qagent/check_rust_balance.cjs` | <1 KB | 已跟踪的一次性 Rust 括号检查脚本，当前无引用 | 可选：移入 `scripts/` 或删除；本轮不自动处理 |

**最大可回收估算**：清理 C-01 + C-02 + C-03 = **166.88 MB**；若保留一份回滚二进制（约 54 MB）或发布 zip（约 22 MB），约回收 **112–145 MB**。工作区将从 241.69 MB 降至约 75 MB（不含 node_modules 时约 9 MB）。

**明确不清理**：`package-lock.json`、`src-tauri/Cargo.lock`、所有活跃 Svelte 组件、Vite/Svelte/Tauri 配置、`.github/workflows`、`docs/` 历史方案、`.qagent/MEMORY.md` 与 `.qagent/memory/*`、`AGENTS.md`、`README.md`、`TODO.md`、`src-tauri/pdfium.dll`。

---

## 3. 「不删除功能」边界与性能验收口径

### 3.1 功能红线

- 不删除/不注销任何现有 Tauri 命令：包括旧 `start_ocr`、`TaskQueue`、持久化队列恢复、取消、批量导入、外部阅读器、模型管理、数据目录迁移、关键页地图。
- 不改变 OCR 质量默认口径：默认最大尺寸 2000、全宽横带分块、方向探测、高分辨率重试、预处理默认 `Auto`、Sauvola 主路径保持关闭、默认模型口径不变。
- 不绕过 `PdfService` 唯一 pdfium worker 线程；不引入第二个 `Fpdf_InitLibrary` 调用点。
- 不改变 v7 数据库迁移顺序与旧库回填语义；任何 schema/索引版本变更必须提供迁移、回填与回滚路径。
- 不覆盖未提交的 `folder.rs` 保护逻辑。
- 不自行构建发布 exe/安装包；不提交推送，除非用户确认方案后明确允许。

### 3.2 「性能提升 100%」口径

以固定夹具、同一机器、冷/热两种状态记录 P50/P95 和吞吐；**核心可优化路径的延迟 ≤ 基线 50%（或吞吐 ≥ 2x）** 记为达标。以 OCR 推理为主的端到端任务，同时报告「总耗时」和「非推理开销（分析、双写、DB、提交、预览、IPC）」，不把模型推理下限包装成优化收益。

| 指标 | 场景 | 目标 |
|---|---|---|
| M1 前端目录过滤/统计 | 2000 PDF / 100 文件夹，切目录、列表刷新 | 算法从 O(P×F) 降至 O(P+F)，交互更新 ≥2x |
| M2 列表首屏 | 5000 PDF 列表渲染 | JS 长任务明显下降，DOM 节点 ≤ 80；首屏 ≥2x |
| M3 预览首屏/翻页 | 300 页扫描 PDF，连续翻 20 页 | P50/P95 延迟 ≥2x，单页 payload 显著下降，无旧响应覆盖新页 |
| M4 单文档索引写库 | 200 页夹具（固定 OCR 结果） | 非推理部分 ≥2x；commit 次数从 O(N)/O(chunks) 降至常数级 |
| M5 增量重索引/断点续跑 | 已索引文档再次索引 | 避免全量重复分析/重复渲染，非推理耗时 ≥2x |
| M6 批量 OCR 20 个 PDF | 入队延迟、峰值内存、UI 卡顿 | 峰值内存与调度抖动显著下降；队列可取消；入队立即返回 |
| M7 批量移动 100 个 PDF | 总耗时、Tantivy commit 次数 | commit 从约 200 次降至 1 次/批；总耗时 ≥2x |
| M8 搜索延迟 | 1000 个 pending 页库，1/2/4 字及 ASCII 查询 | P50/P95 ≥2x（查询计划由全表扫描变索引扫描） |
| M9 数据目录迁移 | 1 GB 级数据迁移 | 主线程无长阻塞，进度事件连续；复制速度不劣于基线 |
| M10 内存监控单次开销 | 连续调用 1000 次 | 消除 `System::new_all()` 的全进程枚举 |

> 以上均为**待实测目标**。当前机器无 Rust/MSVC，M4–M9 无法在本轮测；M1/M2/M3 前端可通过 Node/esbuild 纯函数基准 + 桌面端人工验收测量。实施前先在具备 Rust 工具链与 D1–D13 夹具的机器上固化基线数值。

---

## 4. 分阶段改造方案

### 阶段 P0：低风险、高确定性（预计先做，不改产品语义）

#### P0-1 修复内存监控热路径
- 证据：`memory_monitor.rs:33-35` 每次 `System::new_all()`；`index.rs:944-948,1045,1065,1758` 每页触发；`memory_monitor.rs:124-152` 任务启动也触发。
- 改造：
  1. 改为 `System::new()` + 仅 `refresh_memory()`（不再枚举进程/CPU/磁盘）；
  2. 增加短 TTL 缓存（如 500 ms，`Mutex<(Instant, MemoryInfo)>` 或原子变量），`is_low_memory()` 读缓存结果，避免高频系统调用；
  3. 保持低内存阈值（可用 <2 GB）与返回值不变。
- 验证：`memory_monitor` 单测；压测连续调用耗时；OCR 索引真实夹具前后对比。

#### P0-2 SQLite 索引落库事务化与孤儿清理
- 证据：`index.rs:1667-1685`（原生页 + job pages）、`1816-1907`（页元数据）、`1937-2006`（节点/分块/章节路径）逐条 autocommit；`pdf.rs:397-412` 删除不完整；`db/mod.rs` 未开外键。
- 改造：
  1. 三段落库分别包入 `BEGIN IMMEDIATE ... COMMIT` 事务（失败 rollback），循环内使用 `prepare_cached`；节点/分块 ID 仍在事务内用 `last_insert_rowid()` 获取；
  2. `start_index(force)` 的 4 条 DELETE + UPDATE 包事务；
  3. `delete_pdf` 在事务内显式清理 `pdf_pages/doc_nodes/doc_chunks/analysis_jobs/ocr_queue`（`analysis_job_pages` 随 job 手动清理或开启外键级联）后再删 `pdfs`；
  4. 评估开启 `PRAGMA foreign_keys=ON`：开启前先做一次幂等孤儿清理迁移，避免旧库残留外键块；在 `db::tests` 增加升级回归。
- 功能保持：返回状态、错误信息、页/分块数据结构不变；仅提升原子性与速度。
- 验证：SQLite 事务回滚测试、旧库升级测试、索引/删除前后表行数一致性测试。

#### P0-3 搜索候选查询去 `COALESCE` 阻断 + 索引补齐
- 证据：`index.rs:678-705` 的 `COALESCE(pp.coverage_state,'unindexed') = 'pending_scan'` 无法使用 `idx_pages_coverage`（`schema.rs:221`）；排序 `COALESCE(pp.key_score,0)` 无法使用排序索引；每次 `search_with_expansion` 都执行 COUNT + TOP 200。
- 改造：
  1. 逻辑等价改写：`coverage_state = 'pending_scan'`（NULL 不可能等于 `'pending_scan'`）；`is_key = 1`（NULL 不等于 1）；其余 `IN ('native','ocr')` 保持等价；
  2. 新增迁移后索引（加在 MIGRATIONS 末尾）：`pdf_pages(coverage_state, key_score DESC, pdf_id, page_number)`、`pdfs(folder_id, created_at DESC)`、`pdfs(created_at DESC)`；
  3. 用 `EXPLAIN QUERY PLAN` 单测断言 `idx_pages_coverage`/复合索引被使用；先测再决定是否保留所有新索引，避免写放大。
- 功能保持：候选页集合、排序 rank、补扫触发条件完全一致。
- 预期：有大量 pending 页时搜索延迟显著下降；无 pending 时 COUNT 也走索引快速返回。

#### P0-4 前端目录索引 O(P×F) → O(P+F)
- 证据：`PdfList.svelte:519-521` 在 `filter` 回调里为每个 PDF 重算 `getAllFolderIds`；`FolderTree.svelte:166-190` 每次统计都递归 `$folders.filter` + `$pdfList.filter` + `includes`；`FolderNode.svelte:29` 每个节点重算；`SearchResults.svelte:179-191` 的 `folderContains` 每次 `$folders.find`。
- 改造：
  1. 抽出纯函数模块（建议 `src/lib/folderIndex.ts`）：一次遍历生成 `childrenByParent`、`parentById`、`subtreeIds`、`pdfCountByFolder`、`ocrStatsByFolder`；
  2. `FolderTree` 在 `$folders/$pdfList` 变化时构建一次派生 Map；`FolderNode` 改为接收 `stats` 值，不再自行递归；
  3. `PdfList` 先取一次 `currentSubtree = subtreeIds.get(selected)`，再单次过滤；
  4. `SearchResults`/`SearchBar` 使用同一 `parentById` Map 判断祖先，避免重复 `find`。
- 功能保持：包含子目录统计、根级（null）语义、OCR 完成数/总数一致。
- 验证：纯函数 Node 基准（esbuild 打包运行，不引入新依赖）：P=2000/F=100 对比旧算法；同时比对旧实现输出完全一致。

#### P0-5 预览渲染降载、异步化与缓存修正
- 证据：`pdf.rs:702-757` 同步命令、固定 2000px、PNG、base64；`PdfViewer.svelte:24-40` 24 页按数量缓存无字节上限；`111-112` 缓存命中仍请求 OCR 信息；`132-137` 无请求序号，快速翻页可能旧响应覆盖新页。
- 改造：
  1. 后端命令新增**可选参数**（保持旧调用兼容）：`max_dimension: Option<u32>`、`format: Option<String>`；未传时保持原 2000px PNG 行为；预览按容器宽度 × devicePixelRatio × 1.25 请求（夹在 800–2000）；文档类型为扫描件或图像较大时输出 JPEG（质量 85–90，实测选择），文本型可保留 PNG/JPEG 对比后定；
  2. `render_pdf_page` 改异步并在 `spawn_blocking` 内完成渲染+编码，避免阻塞 IPC；pdfium 仍走唯一 worker；
  3. 前端缓存改为**按字节数上限的 LRU**（例如 32–48 MB），不再只按 24 页；`getPageOcrInfo` 结果按 `pdfId:page:indexRevision` 缓存，缓存命中不重复 IPC；
  4. `loadPage` 增加请求 token/序号，过期响应丢弃；缩放触发高分辨率重渲染做防抖；
  5. 保留 `renderPdfPage(pdfId,pageNum)` 旧 API 行为，新增可选参数封装。
- 验证：真实扫描/文字 PDF 对比：payload 字节数、首屏/翻页 P50/P95、连续快速翻页无错页；OCR 高亮坐标仍与图像比例一致。

#### P0-6 批量移动的搜索索引合并提交 + 异步化
- 证据：`pdf.rs:470-656` 每个移动 PDF 分别 `delete_pdf`（writer+commit+reload）和 `index_pages`（writer+commit+reload）；`move_pdfs` 是同步命令。
- 改造：
  1. 在 `SearchService` 增加批处理接口：一次创建 writer，对成功移动的 PDF 批量 `delete_query(pdf_id)` + 写入全部页文档，最后单次 `commit()` + 单次 `reload()`；
  2. 收集成功移动的 `(pdf_id, folder_id)` 及页文本后统一提交；单 PDF 移动同样只创建一次 writer；
  3. `move_pdfs` 改异步 + `spawn_blocking`（文件移动仍在后台线程），保持返回 `MoveReport` 结构与逐项跳过语义；
  4. busy 判定补充全局索引队列状态（避免移动排队中/执行中的 PDF）。
- 功能保持：移动后搜索仍按新文件夹过滤、旧 folder_id 不残留、`moved/skipped` 报告一致。
- 预期：100 个 PDF 批量移动 Tantivy 提交/重载从约 200 次降到 1 次。

#### P0-7 批量任务结束时的前端刷新合并
- 证据：`PdfList.svelte:142-149` 每个任务完成都 `loadPdfs()`；`PdfList.svelte:180-189` 拉全量列表。
- 改造：
  1. `index-progress` 的 done/error 事件做尾沿防抖（如 200 ms）合并刷新；
  2. 用事件里的 `processed_pages/total_pages` 先就地更新对应 `pdfList` 条目的 `indexed_pages/index_state/status`，随后低频对齐一次后端；失败再回退全量刷新；
  3. 保持 `indexRevision` 对关键页地图的刷新语义。
- 验证：批量 20 个任务时 `get_pdf_list` 调用次数显著下降，最终状态与后端一致。

### 阶段 P1：结构性瓶颈（需要在有 Rust 工具链机器上实施与验证）

#### P1-1 全局索引调度队列（有界并发）
- 证据：`index.rs:811-845` 每请求直接 spawn OS 线程；`PdfList.svelte:347-376` 批量循环启动；`IndexRuntime` 只防同 PDF 重入；启动恢复 `resume_interrupted_index_jobs`（`878-894`）同样一次 spawn 全部任务。
- 改造：
  1. 新增进程级 `IndexScheduler`（Tauri managed state）：FIFO 队列 + 固定并发（默认 **1**，因为 OCR 服务单实例、pdfium 单 worker；可配置 1–2 做基准）；worker 线程消费队列，任务结束自动取下一个；
  2. `start_index` 入队即返回（保留 PDF 不存在校验、force 清理语义；force 清理仍先于入队执行或由调度器按顺序执行——推荐在入队前完成现有 `try_begin`+force 清理以保持“不半清空”语义，队列只负责执行）；队列去重/已排队时返回明确提示；
  3. `IndexRuntime` 扩展为能区分 `queued/running/cancelled`，供 `cancel_index_job`、补扫互斥、移动 busy 判定、重复 start 校验使用；
  4. 队列中任务可取消：未开始直接标记取消并出队（状态写 `cancelled`，发终态事件），运行中沿用当前页边界取消语义；
  5. 启动恢复任务统一入队，不再一次 spawn N 个线程；
  6. 旧 `start_ocr`/`TaskQueue` 保持原样工作，不强行合并（避免破坏持久化队列功能）。
- 功能增强（非删减）：批量操作从“N 个同时显示处理中但实际串行争锁”变为“排队中/处理中/已取消/失败”可解释状态，内存峰值受控。
- 验证：调度器纯单元测试（入队顺序、去重、取消、并发上限、panic 后继续消费）；20 PDF 批量索引峰值内存与 UI 响应对比。

#### P1-2 Tantivy 回填与批量操作单 writer
- 证据：`commands/search.rs:19-70` 回填将所有可搜索页一次性读入 Vec，再 `replace_pages` 逐 page 做 `delete_query + add_document`（`search_service.rs:390-432`），且每次只建一个 50MB writer/一次 commit。
- 改造：
  1. 新增 `replace_pages_batched`/`reindex_pdfs_batch`：单 writer、按 300–500 页批量 add（必要时同 writer commit）、最终一次 reload；内存峰值有界；
  2. 全新空索引回填时用纯追加 `index_pages`（无需每页 delete_query），并用 `doc_count()` 与 DB 页数做门控（保留既有安全网）；
  3. 批次间支持取消/退出检查（启动期回填不应无限阻塞启动？若非必须同步，可放到启动后台线程并事件通知；需保留搜索可用前的安全门控）；
  4. 保留 `.version` 检查与备份逻辑。
- 功能保持：搜索命中、去重、旧库回填语义不变。
- 验证：`refill_index_from_db` 单测（空索引/部分索引/全量索引、重复运行无重复命中）；大库回填峰值内存与耗时。

#### P1-3 数据目录迁移后台化 + 进度事件
- 证据：`settings.rs:523-727` 同步 `set_data_dir` 复制全量数据；`SettingsPanel.svelte:28-44` 调用后弹“重启生效”。
- 改造：
  1. `set_data_dir` 改为异步命令（`spawn_blocking`），保持所有安全策略：目标含 DB 拒绝、只复制不删除、暂存区、校验、完成标记、双写设置；
  2. 增加 `data-dir-migrate-progress` 事件（阶段：检查/复制 DB/复制子目录/校验/落位，当前文件、已复制/总数或字节），复制循环内按文件数/字节节流 emit；
  3. 前端设置面板显示进度与“迁移中”禁用态，完成后仍提示重启生效；失败返回原有错误信息；
  4. `copy_dir_recursive` 使用较大缓冲（如 1 MB）减少系统调用；保持覆盖语义不变。
- 功能保持：数据不丢、源目录保留、失败不改设置；仅改善响应性与可见性。

#### P1-4 导入元数据/类型检测合并 + 批量导入优化
- 证据：`pdf.rs:207-251` 复制后先 `lopdf::Document::load` 取元数据，再 pdfium `detect_type` 全文档分析；索引阶段 `index.rs:1364-1371` 再分析一次；`import.rs:283+` 逐文件调用。
- 改造：
  1. 在 `PdfService` 增加单次 pdfium 打开即可返回 `page_count + file_size + pdf_type` 的轻量探测（或复用 `analyze_document(include_visual=false)` 结果），替换 `get_metadata` + `detect_type` 两次打开；
  2. 若索引阶段能复用导入分析结果（短期 LRU 缓存，键为 `storage_path + mtime + size`，容量按条数/字节限制），则进一步消除重复文本提取；缓存未命中回退现有分析，不影响正确性；
  3. `import_folder_blocking` 批量插入时使用事务/预编译语句（保持逐文件失败隔离：单文件失败仍记录 `failed`，不整体回滚成功项）；保持进度事件语义；
  4. 不改变重名跳过、目录镜像、非法路径校验。
- 验证：导入 200 PDF 夹具耗时、PDF 打开次数、`pdf_type` 与旧逻辑一致；缓存失效（文件被替换）测试。

#### P1-5 PDF 列表虚拟滚动
- 证据：`PdfList.svelte:673` 直接 `{#each filteredPdfs}`；`PdfListItem` 为固定结构行。
- 改造：
  1. 用窗口化列表（固定行高 + 上下占位，仅渲染视口 + 缓冲 10–20 行）；保留排序/过滤/选中/批量操作/进度显示；
  2. `scrollToPdf` 改为按索引计算滚动位置，再在下一帧定位高亮；保持搜索定位与 `revealPdfId` 语义；
  3. 若行高在某些字体/缩放下不稳定，先通过 CSS 固定单行高度或使用 ResizeObserver 测首行；不删除任何操作按钮。
- 验证：100/1000/5000 PDF 首屏与滚动性能，全部功能人工回归清单；DOM 节点数检查。

#### P1-6 预览/搜索导航缓存
- 证据：`PdfViewer.svelte:111-112` 缓存命中仍 `refreshPageOcrInfo`；`SearchResults.svelte:143-169` 同页上下切换重复 `getPageMatches`；`SearchResults.svelte:179-191` 重复 `$folders.find`。
- 改造：
  1. `PdfViewer` 维护 `pageOcrInfoCache: Map<string, PageOcrInfo>`，key 含 `indexRevision`，随索引版本徽标失效；
  2. `SearchResults` 维护 `pageMatchesCache`（key: `pdfId:page:query`，LRU 小容量）与 `pdfDetailCache`；同页切命中只更新 `activeIndex`，不重复 IPC；`folderContains` 使用共享 parentById Map；
  3. `findMatchPosition` 对 `cumulativeMatches` 用二分查找（结果上限 50，收益小但零风险）。
- 功能保持：高亮矩形、活动框、维度提示、文件名结果点击行为一致。

### 阶段 P2：可选深度优化（需实测 + A/B + 迁移/版本策略，用户确认后做）

#### P2-1 Tantivy 索引 v8：去除未使用词项/去重词项
- 证据：`build_document`（`search_service.rs:316-340`）写 jieba 整词 + 中文单字 + 中文 bigram + ASCII 段；查询侧 `build_token_query`（`236-287`）只使用单字/bigram/ASCII 段，从不查询中文整词 term；同页重复词频还导致 `add_text` 调用量约为字符数 3–4 倍。
- 方案：先在分支做 A/B（不改版本），验证候选：
  - A：仅移除未被查询的 jieba 整词 postings，保留单字/bigram/ASCII；
  - B：在 A 基础上对同页 term 去重（只保留存在性，tf=1）以进一步降低 postings；此方案会改变 BM25 词频打分，需用户接受排序分数可能变化（但命中集合、snippet、match_count 不变）。
- 若采用：`SearchService::open` 的 `current_version` 升至 `8`，旧索引备份重建 + `refill_index_from_db` 自动回填；保留升级测试。
- 风险：搜索相关性/排序可能轻微变化；需要以真实查询集对比 Top-N 命中与延迟，不满足则放弃。

#### P2-2 视觉体检与文档分析缓存（减少重索引全量重渲染）
- 证据：`pdf_service.rs:774-800` 对每个无原生文本页渲染 320px 体检；`index.rs:1364-1371` 每次索引/重索引/断点续跑都全量 `include_visual=true`；已 OCR 页重索引仍重复渲染。
- 方案：新增持久化视觉信号缓存（如 `pdf_pages.ink_ratio/red_ratio` 或独立表，记录文件 mtime/size），重索引且文件未变时复用；文件变更则失效。可配合 `pdf_service` 在分析时返回信号用于回填。
- 收益：断点续跑、手动改关键页后重索引、force 重识别前的分析阶段避免整本扫描件 320px 全页渲染；对 500 页扫描件最明显。需 schema 迁移 + 旧库回填（可空，未缓存时回退计算）。

#### P2-3 `doc_chunks` 生成策略（需用户决策）
- 事实：当前全仓无 `doc_chunks` 读取路径；`build_chunks` 对每个节点的 `page_start..=page_end` 收页文本，父章节与子节重叠时同一页文本被多份复制，再各自拆 parent/child（450 字 + 80 overlap），实际写入行数/字符数可达原文数倍。
- 选项：
  - **默认保守（不删功能）**：保留表与写入，但①事务化+`prepare_cached`（P0-2）；②`build_chunks` 对同一节点内页文本只收集一次、避免重复 join；③将 step 11 从搜索索引关键路径后移（先完成页文本/搜索索引与状态，再生成结构分块，失败只标分块告警不使整个索引失败）——需确认是否接受状态语义变化；
  - **激进（需明确同意）**：既然无读取路径，改为按需/懒生成或保留结构只写 `doc_nodes`，可消除这整块写入；这会改变数据库表内容，需用户明确确认。
- 建议：先做默认保守方案并测量 `doc_chunks` 写入占比；若占比高且用户确认无外部消费者，再考虑懒生成。

#### P2-4 OCR 渲染/识别流水线双缓冲与拷贝优化（仅全部单测通过后）
- 证据：`index.rs:1034-1197` 每页先渲染再识别串行；`ocr_service` 大图分块与小图预处理存在 clone/to_rgb8 路径（需 profile 确认）。
- 方案：生产者-消费者双缓冲（1 页预取）：pdfium worker 在 OCR 识别当前页期间渲染下一页入有界 channel；内存预算沿用 2 页峰值估算，不增加并发 OCR。仅在实测渲染占页耗时 >10% 时启用。任何质量路径（分块、方向探测、高分辨率重试）保持不变，预处理结果像素级比对一致。
- 风险：`PdfService` 单 worker 锁序需严格保持先 pdf 后 ocr；实现与单测成本较高，放最后。

#### P2-5 可选：SQLite 读写分离连接池
- 现状：全进程 `Db = Mutex<Connection>`，WAL 已开启但读也被同一互斥锁串行。
- 触发条件：P0 事务缩短锁持有后，仍实测到索引/移动期间 UI 查询被阻塞 >100 ms 才考虑。
- 方案：引入只读连接池（1–4 个）用于列表/详情/覆盖度/搜索候选读路径；写仍走主连接；需统一 PRAGMA 与迁移初始化、设置 `busy_timeout`、避免与写事务争锁。若未测出卡顿则不引入，控制复杂度。

#### P2-6 文件名搜索
- `search_filename` 使用 `filename LIKE '%query%'` 无法走普通 B-tree 索引；当前 PDF 量级下代价有限。若基准显示瓶颈，再评估 FTS5 或维护小写内存缓存；优先级最低。

### 阶段 P3：质量与文档一致性（不直接提升 2x，但降低维护成本）

1. `README.md`「数据存储」章节更新：说明 `models/`、`logs/` 固定在安装目录，不随数据目录迁移（与 TODO 一致）。
2. `TODO.md`：在拿到 Rust 工具链与夹具后更新 L4/L5/L6 状态，不提前勾选。
3. Rust 编译警告清理（历史 6 条）与前端存量 a11y 警告修复（补 `role`/键盘处理，不改变交互）。
4. 文档与实现核对：`docs/optimization/legacy-data-repair-20261230.md` 等保留为历史；不按 orphan 删除。
5. 为每个新增工具函数/调度器/事务补单测；保持现有 165 个 `#[test]` 全量回归。

---

## 5. 功能增强清单（不删功能前提下）

| 功能 | 现状 | 增强 |
|---|---|---|
| 批量 OCR | 一次启动 N 个线程、无队列位置、UI 卡顿 | 全局队列 + 排队/运行/取消状态 + 峰值内存受控 |
| 批量移动 | 每 PDF 两次 Tantivy 提交，命令同步 | 单批提交、异步执行、进度/结果不变 |
| 预览 | 2000px PNG 固定、缓存无字节上限、快速翻页可能错图 | 自适应分辨率/格式、字节上限 LRU、过期响应丢弃、OCR 提示缓存 |
| 数据目录迁移 | 同步复制全量数据，界面冻结无进度 | 后台迁移 + 阶段/文件进度 + 禁用态 |
| 搜索 | 结果不足时扩展补扫，但候选查询反复全表扫 | 索引化候选查询；结果/语义不变，延迟下降 |
| 列表管理 | 全量 DOM 渲染，目录统计 O(P×F) | 虚拟滚动 + O(P+F) 预计算；功能与排序不变 |
| 数据一致性 | 删除 PDF 留孤儿分块/节点/任务行 | 事务化级联清理；索引删除后数据库不膨胀 |
| 搜索高亮导航 | 同页上下切换重复请求坐标 | 页级坐标缓存，高亮焦点不丢 |

---

## 6. 验证与基线计划

### 6.1 固定夹具
- 复用 `TODO.md` 的 D1–D13 夹具计划，补齐：短文字 PDF、长文字 PDF、纯扫描 PDF、混合 PDF、书签/目录 PDF、红章/侧向/密排页、500+ 页大文档、1000+ pending 页库。
- 建立合成大库夹具（2000/5000 PDF 行、100 文件夹、1000 pending 页）用于前端与 SQLite 基准。

### 6.2 自动化与人工
- 当前可执行（本机）：
  - `npx tsc --noEmit`（当前已通过）
  - `npm run build`（当前已通过，3.73s）
  - 前端纯函数 Node 基准（esbuild 打包，不引入新依赖）
  - `node --test` 风格断言（如打包后脚本内含断言）
- 需工具链机器：
  - 按 AGENTS.md：先 `vcvars64.bat` 注入 MSVC，再 `cargo check` / `cargo test --lib`
  - 新增：`EXPLAIN QUERY PLAN` 索引测试、调度器单测、事务回滚/孤儿清理测试、Tantivy 批处理测试、搜索索引回填测试
  - 真实 PDF 性能基准：M1–M10 全部记录基线/改造后数值；输出到 `Output/perf-baseline-<date>/`
- 人工桌面回归（12 步关键流程 + 搜索列表过滤验收 + 预览高亮/翻页 + 批量操作 + 数据目录迁移）。

### 6.3 回滚与提交策略
- 每阶段独立改动、独立验证；P0/P1 可分 commit（用户确认后再 commit/push）。
- 数据库迁移只追加、幂等、不破坏 v7；Tantivy schema 改动必须走 `.version` 备份重建 + 回填，不静默丢索引。
- 不构建发布包；不修改 `.github/workflows/*.yml`（PAT 无 `workflow` scope，且非本任务范围）。

---

## 7. 需要用户确认的决策清单

1. **清理范围（逐条点名）**：`C-01/.qagent/output`、`C-02/src-tauri/gen`、`C-03/neat-audit` 是否执行？是否保留一份旧版回滚二进制或 zip（`local-backup-20261231` / `release-c454dfa`）？`C-05 node_modules`、`C-07 check_rust_balance.cjs` 如何处理？
2. **已有未提交改动**：确认保留 `folder.rs` 现有路径安全改动以及 `.qagent/memory/*`（后续是否由我一起提交，还是你自行处理）。
3. **Rust 工具链与基准机器**：在无 cargo/MSVC 的本机只做前端可验证项；`src-tauri` 改动需要提供工具链环境或由你在工具链机器执行 `cargo check/test` 后再验收。
4. **P2 决策**：
   - 是否接受 Tantivy v8 去重词项带来的排序分数微调（命中集合/高亮不变）？
   - `doc_chunks` 是否需要按需/懒生成（当前无读取路径），还是保持保守方案（仅事务化与去重）？
   - 是否引入视觉信号持久化缓存（需 schema 迁移）？
5. **性能目标范围**：确认按「可优化路径 ≥2x + 推理主导任务单独披露」验收，而非承诺所有端到端场景无条件 2x。

---

## 8. 建议实施顺序

1. 用户点名清理项 → 执行清理并复核 `git status` / 体积（保留回滚件与未提交改动）。
2. 在具备 Rust 工具链的机器固化 M1–M10 基线 + D1–D13 夹具。
3. 实施 P0（P0-1 ~ P0-7），每项跑单测 + 前后数据对比。
4. 实施 P1（P1-1 ~ P1-6），重点验证全局队列、批量索引、预览与种子库大列表。
5. 根据实测决定 P2 选项（v8 索引、视觉缓存、doc_chunks 策略、OCR 双缓冲、只读连接池）。
6. 补齐文档与警告清理，完成全量回归；停在本地验证态汇报，不构建发布产物。

---

## 9. 执行记录（2027-01-01）

用户确认「都清理，其他按推荐执行」后，按 P0 → P1 → P2 → P3 顺序实施。清理项 C-01~C-04/C-07 已删除，C-05 `node_modules`、C-06 `dist` 保留；`folder.rs` 既有未提交改动保留未覆盖。

### 9.1 已完成项

- **P0-1** `memory_monitor`：`System::new_all()` → `System::new()` + `refresh_memory()`；500ms TTL 缓存；低内存判定语义不变。
- **P0-2** 事务化与孤儿清理：索引清理/页元数据/结构分块/最终状态改单事务；`delete_pdf` 单事务显式清理 `doc_chunks/doc_nodes/analysis_job_pages/analysis_jobs/pdf_visual_cache/pdf_pages/ocr_queue/pdfs`；启动迁移追加幂等孤儿清理。
- **P0-3** 候选查询去 `COALESCE` + 复合索引 `idx_pages_pending_candidates` / `idx_pdfs_folder_created` / `idx_pdfs_created`；本机 Python sqlite3 `EXPLAIN QUERY PLAN` 验证命中索引且无 TEMP B-TREE；补充回归测试。
- **P0-4 / P1-5 / P0-7** 前端：目录索引 `folderIndex.ts` 预计算子树；PDF 列表固定行高虚拟滚动 + 进度事件就地更新 + 防抖刷新；`indexRevision` 仅在阶段变化/终态递增。
- **P0-5** 预览：`render_pdf_page` 异步 + 参数化 `max_dimension`/`format`；`PdfViewer` 64MB LRU 字节缓存、自适应渲染尺寸、过期响应丢弃、OCR 提示缓存与渲染解耦。
- **P0-6** Tantivy 批量写入 + `move_pdfs` 异步批处理（单 writer/commit/reload）。
- **P1-1** 全局有界索引调度器：`IndexScheduler` 队列 + 条件变量 + 并发上限（`PDFM_INDEX_CONCURRENCY`，默认 1，1–2），排队/运行/取消状态，取消排队任务直接结算。
- **P1-2** 回填索引流式批处理：`write_pages_streaming` 每 400 条提交，结束统一 reload，避免整库 Vec 驻留。
- **P1-3** 数据目录迁移异步化 + `data-dir-migrate-progress` 阶段/文件进度事件；原安全策略（只复制不删、暂存区、校验、完成标记、设置双写）保持不变。
- **P1-4** 导入优化：`PdfService::probe_document` 单次 pdfium 打开同时取页数 + 类型（失败回退 lopdf 页数 + Scanned，保持旧失败语义），替换 `get_metadata` + `detect_type` 两次打开；文档分析 LRU 缓存（≤6 条 / 32M 字符，键含 `storage_path + mtime_ns + size + include_visual`）；文件夹导入每 20 个文件一个事务、逐文件 SAVEPOINT 隔离失败、保持查重/复制/镜像/进度事件语义。注：导入探测 `include_visual=false` 与索引 `include_visual=true` 结果不同，未强行跨阶段复用，索引重复分析由 P2-2 视觉缓存与 LRU 覆盖。
- **P1-6** `SearchResults` 导航缓存：`pageMatchesCache`（LRU 64 + in-flight 去重）、`pdfDetailCache`（LRU 64）、`folderById/folderParentById` 预计算、`findMatchPosition` 二分查找；同页上下切换只更新 `activeIndex` 不再重复 IPC。
- **P2-1（A/B 开关，默认关闭）**：`search_service.rs` 增加 `PDFM_SEARCH_AB_DROP_CN_WHOLE_WORDS` 开关（默认 false）。启用后仅跳过含中文的 jieba 整词 postings；纯 ASCII/标点 token 必须保留（查询侧会按精确 term 匹配，移除会破坏英文多词搜索）。因去除 token 会改变 Tantivy 字段长度归一化（BM25 排序分数可能变化），且本机无真实查询集/工具链，未默认启用、未升索引版本（保持 v7）；方案 B（同页 term 去重 tf=1）未采用（明确改变 BM25，需用户单独确认）。A/B 通过后再升 version 8 + 备份重建 + 回填。
- **P2-2（已实现）**：视觉信号持久化缓存——`pdf_visual_cache` 表 + `pdfs.visual_cache_mtime_ns/visual_cache_size` 列（SCHEMA + MIGRATIONS 追加）；`PdfService::analyze_document_with_visual_cache` 将缓存传入唯一 pdfium worker，命中且文件指纹一致的无原生文本页跳过 320px 渲染；未命中/指纹不符自动回退重算；分析成功后单事务回填；`delete_pdf` 与启动迁移清理孤儿缓存行；补充单元测试。
- **P2-3（保守方案）**：步骤 11 原有单事务保留；`doc_nodes`/`doc_chunks`/页 `section_path` 写入改为 `prepare_cached` 复用语句；核实 `build_chunks` 对单节点内每页文本只收集一次、只 join 一次，父子章节范围重叠导致的跨节点文本副本属于既有层级分块语义，保留不删；未启用「步骤 11 后移」（会改变索引完成状态语义，需另行确认）。
- **P2-4 / P2-5 / P2-6（门控未触发）**：本机无 Rust 工具链与真实 PDF 性能基线（M1–M10），无法证明「单页渲染占 >10%」「UI 查询阻塞 >100ms」「文件名 LIKE 为瓶颈」，按方案门控不盲做，记录为未触发。
- **P3**：`README.md` 数据存储章节区分「随数据目录迁移」与「固定安装目录（models/logs）」；清理全部 31 条存量 Svelte a11y 警告（分隔条改原生 button + 方向键、可选项补 `role/tabindex/键盘处理`、弹窗遮罩 `role=presentation` + `|self`、label 关联控件或改 `settings-label`）；补充视觉缓存、调度器队列、候选查询索引、孤儿清理、A/B token 规则等 Rust 单测。

### 9.2 验证状态

- 本机前端：`npx tsc --noEmit` 退出码 0；`npm run build` 退出码 0（67 modules，约 3.2s，`vite-plugin-svelte` 告警 0 条）。
- 本机 Python sqlite3：已对候选查询执行 `EXPLAIN QUERY PLAN` 验证。
- **Rust 侧编译验证**：性能改造提交已由 GitHub Actions 成功构建（run `53114545064`），并下载构建产物完成本机实测；本机仍无 cargo/MSVC，因此未在本机运行 `cargo check` / `cargo test --lib`，单元测试状态不能由本报告替代。
- **2027-01-01 补测更新**：真实 PDF 性能基线 M1–M10 与 12 步桌面回归已执行，详见 §9.3 与 `Output/perf-baseline-20270101/测试执行报告-2027-01-01.md`；结论为 12 步回归全部通过，但 M1–M10 **并未整体达到 2x**（4 项达标、5 项部分达标、1 项未达标）。
- 原实现阶段未 commit/push；后续已完成提交推送（`e58311a`、`3d796af`）、CI 构建成功并替换本机 exe；按约定仍未发布 Release/tag。

### 9.3 性能基线实测与 12 步桌面回归记录（2027-01-01 补测）

- **执行范围**：旧版/新版可执行文件隔离运行，完成 M1–M10 全部基准与完整 12 步桌面回归（含迁移后重启与 SQLite 完整性校验）。
- **桌面回归**：12 步 + 重启复核全部通过（`regression/results-12step.json`，16 张截图）；关键证据包括：
  - 文件名/内容搜索列表过滤、内容搜索 2 文件 7 处匹配、OCR 预览坐标高亮与匹配导航（1/7→2/7→3/7→2/7）；
  - 300 页扫描件快速连续翻页后稳定停在 6/300（旧响应未覆盖新页），缓存回看约 94ms；
  - 批量移动 2 份（磁盘文件实际迁移）、批量删除 1 份 + 单文件删除 1 份（磁盘文件移除，确认框正确）；
  - 设置页数据目录迁移 433ms、7 个进度事件、35 个文件，重启后生效于目标目录；目标库 `integrity_check=ok`，pdfs=3/folders=2/pdf_pages=4，孤儿行均为 0，索引版本 7。
- **M1–M10 结论**：
  - 达标（4）：M1（P50 16.79x/P95 10.49x）、M6（入队 P50 6.5ms、峰值 RSS -45.1%、取消立即生效）、M7（49.43x，Tantivy commit 200→1）、M10（单次 282.9x、1000 次 18.95x）。
  - 部分达标（5）：M2（首屏热启动 34.30x、DOM 75240→571，但整页 DOM 未达字面 ≤80）；M3（P50 1.40x/P95 1.21x 未达 2x，payload 缩小 3.22x，UI 竞态保护通过）；M5（成功路径 27.90x，但 2 次中 1 次 Tantivy `os error 5` 致 `partial_error`）；M8（SQL P50 2.06x/P95 2.50x 且走覆盖索引，应用层约 6–9ms 未达 2x）；M9（UI 最大阻塞 1780.9→32.9ms、21 个进度事件，但吞吐 543.7→372.3MB/s 退化 31.5%）。
  - 未达标（1）：M4（200 页扫描件固定 OCR 首索引 31332.7→44670.5ms，0.70x；200 页文字 PDF 仅 1.12x）。
- **证据目录**：`Output/perf-baseline-20270101/`（`results-m1..m10.json`、`results-m4-check.json`、`results-m4-m5.json`、`regression/results-12step.json`、`regression/shots/`、完整报告 `测试执行报告-2027-01-01.md`；Output 被 `.gitignore` 忽略）。
- **后续优先项**：定位 M4 扫描件首索引退化；复现并修复 M5 Tantivy 文件访问失败；评估 M9 迁移复制吞吐；继续 profile M8 应用层固定开销；如需字面满足 M2 DOM≤80 则精简页面节点。
