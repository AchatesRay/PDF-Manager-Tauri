# 关键页优先索引改造 — 测试计划

> 对应设计：[key-page-selective-ocr-redesign.md](./key-page-selective-ocr-redesign.md)
> 对应实施记录：[key-page-implementation.md](./key-page-implementation.md)
> 制定日期：2026-12-30
> 计划状态：**已制定，待执行**（本机无 Rust/MSVC 工具链与真实 PDF 样本，见 §3.2、§11）

---

## 1. 测试目标

验证“关键页优先索引”改造在真实使用场景下满足以下目标，且不破坏既有功能与工程红线：

1. **不降低可检索性**：数字版 0 次 OCR 即可全页搜索；扫描版关键条款、跨页条款、签章页不漏选；
   被跳过/待补扫的页面必须显式可见，不能静默漏检（`SilentMissRate = 0`）。
2. **显著降低 OCR 工作量**：长文档只 OCR 关键页预算内的页面；`OcrPageRatio` 达标
   （数字版 0；有目录扫描版 ≤ 8–10%；无目录 ≤ 20%）。
3. **覆盖度诚实**：`native / ocr / skipped / pending_scan / needs_review` 与真实处理结果一致；
   失败或跳过页绝不写成 `ocr_status='done'`。
4. **检索不变量**：搜索索引只包含实际可搜索页；`v6 → v7` 升级自动备份重建并从 DB 回填；
   `force` 重建后旧索引无残留。
5. **异步与可恢复**：同步 Tauri 命令不阻塞；任务可协作式取消；应用重启后中断任务能够页级续跑。
6. **工程红线不回归**：pdfium 唯一线程、单 OCR 实例、默认不启用二值化、热路径不用
   `pdf-extract`、内存按选中页数估算（详见 §7 追踪矩阵）。

### 不在本次测试范围

- 可选语义检索（方案 Phase 3 可选项，当前未实现、默认关闭）；
- `needs_review` OCR 质量自动判级（当前仅表结构/UI 预留，见实施记录 §3.4）；
- “快速/标准/深度”预设档位 UI（未实现）；
- 既有 OCR 模型下载、PDF 预览、文件夹树等与本改造无关的既有功能（仅做回归冒烟）。

---

## 2. 测试依据与验收指标

| 依据 | 内容 |
| --- | --- |
| 设计文档 §11.1 | 9 项基准指标（MustIncludeRecall、KeySectionRecall、OcrPageRatio、TimeToFirstSearchable、QueryEvidenceRecall@5、ExpansionRecall、SilentMissRate、FieldF1、MemoryPeak/P95 Latency） |
| 设计文档 §11.2 | 10 条必须保留的工程红线 |
| 设计文档 §11.3 | 12 类必测场景 |
| 实施记录 §3.3 | 本轮代码级红线核对结果 |

### 2.1 量化验收阈值

| 指标 | 阈值 | 测量方式 |
| --- | --- | --- |
| MustIncludeRecall | ≥ 99%，五类硬召回 100% | 基准集逐文档标注必选页，对比 `plan_pages` 结果 / 最终 `is_key=1` 页 |
| KeySectionRecall | ≥ 98% | 标注条款完整范围（含续页），对比关键页集合是否覆盖 |
| OcrPageRatio | 数字版 0；有目录扫描版 ≤ 8–10%；无目录 ≤ 20% | `pdf_pages.coverage_state='ocr'` 页数 / 总页数 |
| TimeToFirstSearchable | 相对全量 OCR 降低一个数量级（p95） | 点击索引到首次搜索命中可搜页的耗时，至少 20 次/同一基准集取 p95 |
| QueryEvidenceRecall@5 | ≥ 95% | 基准查询集，正确证据出现在前 5 的比例 |
| ExpansionRecall | ≥ 98% | 答案仅在未索引页时，查询触发补扫后找回的比例 |
| SilentMissRate | = 0 | “无结果”但正解页处于 `skipped/pending_scan/unindexed` 的用例数 / 正解未索引用例数 |
| MemoryPeak / P95 Latency | 不高于当前全量 OCR 峰值预算 | 全量 OCR 与关键页模式对比采样；模型按需卸载 |
| FieldF1 | 按规范化后计算；数字/编号类优先精确 | 金额、日期、合同编号、当事人字段标注集 |

> 基准集尚未提供，以上数值为**验收门禁**，不得用未实测量代替。

---

## 3. 测试分层与工具

| 层级 | 内容 | 工具/命令 | 执行环境 |
| --- | --- | --- | --- |
| L1 单元测试 | 纯函数服务 + 命令内逻辑 + schema 约束 | `cargo test` | Rust + MSVC 工具链 |
| L2 编译检查 | `src-tauri` 类型/借用/链接 | `vcvars64.bat` + `cargo check` | Rust + MSVC 工具链 |
| L3 前端检查 | TypeScript 类型 + Vite 构建 | `npx tsc --noEmit`、`npm run build` | Node.js（本机可执行） |
| L4 集成测试 | 内存 SQLite + 临时 PDF + 临时 Tantivy 目录 | `cargo test`（建议放在 `commands/index.rs` / `services/search_service.rs`） | Rust + MSVC 工具链 |
| L5 端到端验收 | 启动应用，导入真实 PDF，UI 操作与检索 | 手工 + 日志/DB 断言 | 完整桌面环境 |
| L6 性能与内存 | 基准集耗时、内存峰值、指标统计 | 脚本采样 + 系统监控 | 目标配置机 |

### 3.1 推荐执行环境

- OS：Windows 10/11 x64；
- Rust stable + `cargo`（PATH 含 `%USERPROFILE%\.cargo\bin`）；
- Visual Studio 2022 BuildTools，先执行：
  `call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"`；
- Node.js ≥ 20（当前 v24.13.0 可用）；
- OCR 模型文件齐全（默认 PP-OCRv5 Mobile，~300MB）；
- pdfium 运行库按项目既有方式部署；
- 可写的测试数据目录与可清空的临时数据目录（避免污染真实用户库）。

### 3.2 当前本机限制（执行前必读）

| 项目 | 当前状态 |
| --- | --- |
| `cargo` / `rustc` | 不可用 |
| VS 2022 BuildTools `vcvars64.bat` | 不可用 |
| Node.js / npm | 可用 |
| 真实 PDF 基准集 | 仓库内为空，需另行准备 |
| 已执行 | `npx tsc --noEmit`（通过）、`npm run build`（通过）、Rust 括号平衡检查（16 文件 OK） |
| 未执行 | `cargo check`、`cargo test`、L4 集成、L5 端到端、L6 性能 |

---

## 4. 测试数据与夹具设计

建议在测试机本地建立 `testdata/key-page/`（不入库大文件），按下表准备。所有扫描件需真实扫描/打印扫描，禁止用纯文字 PDF 伪装。

| 夹具 ID | 类型 | 规格与特征 | 主要验证点 |
| --- | --- | --- | --- |
| D1 | 数字版合同 | 40 页，原生文字完整，无扫描页 | 0 OCR、全页 native 可搜、`full_ready` |
| D2 | 扫描版合同（有目录） | 60 页，3 页目录带点线页码，页脚打印页码与物理页偏移 +5，条款跨页，含红章签章页 | 目录解析、页偏移、跨页闭合、红章视觉信号、OcrPageRatio ≤ 10% |
| D3 | 扫描版合同（无目录） | 80 页，无书签/目录，密排文字，末尾签章页 | 降级路径不崩溃、预算 `max(6,min(ceil(8%N),24))` 生效、`pending_scan/skipped` 如实 |
| D4 | 混合版 | 30 页，前 20 页原生可用，后 10 页扫描 | 逐页分流：原生页不 OCR、扫描页按关键页路由 |
| D5 | 短文档边界 | 1 页、12 页、13 页各一份 | ≤12 页强制全量；13 页进入关键页模式 |
| D6 | 页码混排 | 前言罗马数字 i–iv + 正文阿拉伯数字 1–20，页脚探测点 | 印刷页码提取、偏移估算、目录物理页映射 |
| D7 | 跨页表格/条款 | 合同关键条款从第 10 页延续到第 11 页，第 10 页末无句末标点 | 续页闭合：第 11 页进入必选，不占预算 |
| D8 | 答案在未扫描页 | 扫描版 50 页，被跳过/待补扫页含唯一关键词“量子验收条款” | 搜索先提示覆盖度并可自动补扫；补扫后检索命中；SilentMissRate=0 |
| D9 | 旧版 v6 库 | 旧版本生成的 DB + Tantivy 索引（含 `ocr_text`、`ocr_status='done'`，无 v7 列值） | 启动迁移：备份旧索引、重建 v7、`refill_index_from_db` 回填后可搜 |
| D10 | 强制重建 | 对已索引 PDF 执行 `force=true`，原内容含唯一旧词“旧索引残留词” | 旧 Tantivy 词条不可再搜，DB 页/结构已清后重跑 |
| D11 | 异常/边界 PDF | 0 页、单页空白、损坏文件、加密 PDF、超大页（>100 页） | 不崩溃、不死锁、错误状态可读、任务可重新开始 |
| D12 | 低内存/重启场景 | 设置最大图像尺寸 500；索引中途结束进程后重启 | 低内存降分辨率不崩溃；重启自动续跑且已落库页不重复 OCR |
| D13 | 手动标记 | 在关键页地图标记一个 `skipped` 页为关键页 | 下次索引该页必选且不占预算；取消标记后 `manual` 理由移除 |

### 4.1 基准查询集（随 D1–D4 准备）

每个文档准备 10–20 条查询及正解页码，覆盖：付款方式、合同金额、交付期限、违约责任、验收标准、
签章主体、合同编号、日期。查询集用于 `QueryEvidenceRecall@5`、`ExpansionRecall`、`SilentMissRate`。

---

## 5. 单元测试清单（L1，静态盘点）

以下为本轮新增/补充的相关测试，共 **44 个**（`cargo test` 尚未执行，当前仅静态确认存在）。

### 5.1 纯函数服务（33 个）

| 模块 | 测试名 | 覆盖点 |
| --- | --- | --- |
| `services/native_text.rs`（6） | `chinese_contract_text_is_usable_native` | 中文合同文本判定可用 |
| | `empty_or_too_short_text_needs_ocr` | 空/过短文本转 OCR |
| | `garbled_replacement_chars_need_ocr` | 替换符/乱码判定 |
| | `long_ascii_gibberish_is_rejected` | 长 ASCII 噪声拒绝 |
| | `clean_native_text_preserves_paragraphs_and_cjk` | 清洗保留分段与 CJK |
| | `printed_page_extract_variants` | 印刷页码提取变体 |
| `services/contract_roles.rs`（4） | `hard_clause_anchors_cover_required_types` | 硬条款锚点类型 |
| | `toc_role_requires_entries` | 目录页识别 |
| | `signature_and_attachment_roles` | 签章/附件角色 |
| | `first_page_is_cover` | 封面角色 |
| `services/page_selector.rs`（6） | `short_document_is_full_mode` | ≤12 页全量 |
| | `digitized_contract_needs_zero_ocr` | 数字版 0 OCR |
| | `scanned_300_pages_budget_is_capped` | 预算上限 24 |
| | `mandatory_clause_pages_do_not_consume_budget` | 必选不占预算 |
| | `manual_key_page_is_mandatory` | 手动关键页必选 |
| | `continuation_closure_adds_next_page` | 跨页条款闭合 |
| `services/toc_parser.rs`（5） | `parses_chinese_toc_with_dot_leaders` | 点线目录解析 |
| | `ignores_non_toc_lines` | 非目录行过滤 |
| | `multi_page_toc_requires_two_entries_per_page` | 多页目录条件 |
| | `offset_from_footer_probes_and_toc_end` | 页码偏移估算 |
| | `resolves_physical_pages_and_clamps` | 物理页映射与越界钳制 |
| `services/structure_builder.rs`（3） | `bookmark_tree_nests_and_closes_ranges` | 书签树嵌套/区间闭合 |
| | `toc_used_when_bookmarks_missing` | 无书签时降级目录 |
| | `heading_fallback_and_single_document_fallback` | 标题启发式与单文档兜底 |
| `services/chunk_service.rs`（3） | `parent_and_child_chunks_are_linked` | 父子块关联 |
| | `leftover_pages_get_chunks` | 未覆盖页兜底分块 |
| | `hash_is_stable_and_content_sensitive` | 哈希稳定性/敏感性 |
| `services/query_expander.rs`（3） | `expands_payment_synonyms` | 付款同义扩展 |
| | `detects_hard_intents` | 硬意图识别 |
| | `retrieval_terms_dedup_and_include_original` | 检索词去重且含原词 |
| `services/index_job.rs`（3） | `main_job_is_exclusive_per_pdf` | 同 PDF 主任务互斥 |
| | `supplement_and_main_job_are_mutually_exclusive` | 补扫与主任务互斥/同页去重 |
| | `cancel_only_affects_active_jobs` | 仅活动任务可取消、finish 清标记 |

### 5.2 命令逻辑与管线（7 个，`commands/index.rs`）

| 测试名 | 覆盖点 |
| --- | --- |
| `requested_mode_parsing_is_strict` | 模式解析严格性（auto/key_page/full/未知拒绝） |
| `coverage_counts_are_explicit_and_honest` | 覆盖度汇总含未建行页、待补扫提示 |
| `manual_key_mark_and_unmark_keep_reasons_consistent` | 手动标记/取消保留原有理由、更新 key_pages |
| `existing_pages_recognize_legacy_ocr_as_indexed` | 旧版 `ocr_status='done'` 页识别为已索引 |
| `pending_candidates_rank_query_intent` | 待补扫候选按查询意图排序 |
| `search_entries_only_include_indexed_text` | 检索条目只含 native/ocr 非空页 |
| `interrupted_index_jobs_are_collected_and_marked_cancelled` | 启动收集中断任务并标记 cancelled |

### 5.3 数据库、PDF 服务、内存（补充 4 个 + 既有回归）

| 模块 | 测试名 | 说明 |
| --- | --- | --- |
| `db/tests.rs`（共 7，新增 1） | `test_schema_v7_selective_index_structure` | v7 表/列门禁；`ocr_status='skipped'` 被 CHECK 拒绝 |
| `services/pdf_service.rs`（共 13，新增 2） | `white_page_has_no_ink_or_red`、`red_seal_pixels_are_detected_in_rgba_and_bgra` | 视觉体检红章/墨迹统计 |
| `services/memory_monitor.rs`（共 6，新增 1） | `test_estimate_task_memory_follows_selected_pages` | 估算随选中页数/2 页峰值，不随总页数放大 |

既有回归（必须继续通过）：`test_render_worker_survives_panic`、`test_render_stuck_fails_fast`、
`test_render_across_threads_no_deadlock`、`test_detect_type_real_contract_pdf_no_panic`、
既有搜索/队列/设置测试（见实施记录 Phase 0.2 基线表）。

---

## 6. 集成与端到端测试用例

用例状态列当前统一为“未执行”；工具链机器执行后填“通过/失败/阻塞”并附日志路径。

### 6.1 路由与规划（A 组）

| ID | 用例 | 步骤 | 预期结果 | 关联 | 状态 |
| --- | --- | --- | --- | --- | --- |
| TC-A01 | 短文档全量 | 导入 D5 的 1/12 页 PDF，调用 `start_index(auto)` | `index_mode='full'`，全部页最终 `native` 或 `ocr`，无跳过 | §11.3 | 未执行 |
| TC-A02 | 13 页进入关键页模式 | 导入 D5 的 13 页长文档，`start_index(auto)` | `index_mode='key_page'`，预算 = 6，必选页不占预算 | 设计 §5 | 未执行 |
| TC-A03 | 数字版 0 OCR | 导入 D1，`start_index(auto)`，检查 `pdf_pages`/日志 | 无 OCR 调用；40 页全部 `coverage_state='native'`；`ocr_pages=0` | OcrPageRatio | 未执行 |
| TC-A04 | 扫描件预算与上限 | 导入 D3（80 页），`start_index(auto)` | OCR 页数 = 必选页 + ≤6 预算页；非必选未选中页为 `pending_scan/skipped`，无 `ocr_status='done'` 伪装 | 红线 m3 | 未执行 |
| TC-A05 | 必选硬规则 | 构造含手动关键页、封面、硬条款页、续页、无文本尾页的文档 | 全部进入 `is_key=1` 且被 OCR/已可搜，不占预算 | MustIncludeRecall | 未执行 |
| TC-A06 | 跨页条款闭合 | 导入 D7 | 第 10 页命中条款且末尾无句末标点 → 第 11 页进入必选 OCR 列表 | KeySectionRecall | 未执行 |
| TC-A07 | 手动标记生效 | 导入 D13，在地图标记 skipped 页；重新 `start_index(auto, force=false)` | 该页 `is_key=1`、`key_reasons` 含 `"manual"`，被安排 OCR 且不占预算 | 功能/手动纠错 | 未执行 |
| TC-A08 | 手动取消标记 | 对 TC-A07 页面取消标记后查询 | `is_key=0`，`manual` 理由移除，其他理由保留，`pdfs.key_pages` 同步 | 功能 | 未执行 |

### 6.2 管线、覆盖度与状态（B 组）

| ID | 用例 | 步骤 | 预期结果 | 关联 | 状态 |
| --- | --- | --- | --- | --- | --- |
| TC-B01 | 异步不冻结 IPC | 索引 60 页扫描件期间，连续操作列表/搜索/设置 | UI 与命令保持响应；`start_index` 立即返回；进度事件持续更新 | 红线 m12 | 未执行 |
| TC-B02 | 覆盖度诚实统计 | 完成 TC-A04 后调用 `get_index_coverage` | `native+ocr+skipped+pending_scan+needs_review+unindexed == total_pages`；`searchable_percent` 与 DB 实际非空可搜页一致 | 覆盖度 | 未执行 |
| TC-B03 | OCR 失败不标 done | 模拟 OCR 不可用（删除/禁用模型）运行索引 | 目标页 `ocr_status='error'` 或 `coverage_state='pending_scan'` + 错误说明；`pdfs.status='error'`、`index_state='partial_error'`；不出现 done | 红线 m3 | 未执行 |
| TC-B04 | 取消任务 | 索引 80 页中途点击取消/`cancel_index_job` | 当前页结束后停止；`index_state='cancelled'`、`pdfs.status='pending'`；已处理页保留；可重新启动且不重复 OCR 已完成页 | 恢复 | 未执行 |
| TC-B05 | 主任务/补扫互斥 | 单页补扫运行中调用 `start_index`；主索引运行中点 `ocr_page` | 前者提示正在补扫稍后重试；后者提示正在建立索引；无并发写库/索引 | 并发 | 未执行 |
| TC-B06 | 关键页地图展示 | 对完成索引的 D2 打开“地图” | 覆盖度条、页面网格、章节树、页详情（角色/分数/理由/章节路径/预览）与 DB 一致 | UI | 未执行 |
| TC-B07 | 重开地图刷新 | 打开地图 → 关闭 → 单页补扫完成 → 重开 | 重新拉取数据并反映补扫后的覆盖度，不显示旧选中页/旧数据 | UI | 未执行 |
| TC-B08 | 旧 OCR 兼容 | 对含 v6 旧 `ocr_status='done'` 文本的 PDF 执行 `start_index(auto, force=false)` | 旧 done 页视为已索引，不重复 OCR；`coverage_state` 归一为 `native/ocr` | 兼容 | 未执行 |

### 6.3 检索增强与补扫（C 组）

| ID | 用例 | 步骤 | 预期结果 | 关联 | 状态 |
| --- | --- | --- | --- | --- | --- |
| TC-C01 | 基础检索不受影响 | 对 D1 搜索基准查询 | 结果页码与证据正确，与改造前基线一致 | 回归 | 未执行 |
| TC-C02 | 查询扩展合并去重 | 搜索“付款方式”等有同义词查询 | `expanded_terms` 非空；结果按 `page_id` 去重，无重复页，按 score 降序 | §11.3 | 未执行 |
| TC-C03 | 无结果强提示 | D8 中查询“量子验收条款”（答案仅在未扫页） | 返回 `coverage_notice` 含“仍有 N 个高价值页面尚未 OCR 扫描”；不静默报“无结果” | SilentMissRate=0 | 未执行 |
| TC-C04 | 查询触发自动补扫 | 在 D8 触发 TC-C03 查询 | `scan_started=true`；后台最多启动 3 页补扫；`index-progress` 出现 supplement 事件；完成后再次检索命中 | ExpansionRecall | 未执行 |
| TC-C05 | 补扫单页落库与索引 | 地图对某 `skipped` 页点击“补扫” | 页面 `coverage_state='ocr'`、文本入库、`replace_pages` 生效且可搜；`pdfs.indexed_pages` 刷新 | 补扫 | 未执行 |
| TC-C06 | 补扫去重 | 对同一页快速连续点击补扫/多次查询命中同页 | 只启动一个补扫任务，不重复写；完成后释放占位 | 并发 | 未执行 |

### 6.4 迁移、强制重建与重启恢复（D 组）

| ID | 用例 | 步骤 | 预期结果 | 关联 | 状态 |
| --- | --- | --- | --- | --- | --- |
| TC-D01 | v6→v7 索引回填 | 用 D9 旧库启动应用 | 旧 Tantivy 备份后重建 v7；`refill_index_from_db` 回填，旧文档关键词仍可搜；`pdf_pages` 新列有默认值 | 红线 m15 | 未执行 |
| TC-D02 | force 无旧索引残留 | 对已索引 PDF 执行 `start_index(..., force=true)`，重建后用仅存在于旧内容的词搜索 | 旧词 0 命中；DB 页/结构清空后重建；无重复页 | 红线 m4 | 未执行 |
| TC-D03 | 中断任务自动续跑 | 索引 60 页中途强杀进程，重启应用 | `analysis_jobs.status='running'` 被收集并标记；后台自动启动续跑；已落库页复用不重复 OCR；最终状态正确 | 恢复 | 未执行 |
| TC-D04 | 重启后补扫任务状态 | 补扫运行中退出应用再启动 | 不残留 `supplement_active`；用户可重新补扫该页；无死锁/卡死 | 并发/恢复 | 未执行 |

### 6.5 边界、异常与低内存（E 组）

| ID | 用例 | 步骤 | 预期结果 | 关联 | 状态 |
| --- | --- | --- | --- | --- | --- |
| TC-E01 | 损坏/加密/0 页 PDF | 导入 D11 | 不 panic、不死锁；`pdfs.status='error'` 且 `error_message` 可读；其他 PDF 不受影响 | 健壮性 | 未执行 |
| TC-E02 | 空白页/单页 | 导入单页空白与 1 页有字 PDF | 不崩溃；空白页覆盖度如实（空文本不计可搜，但状态明确）；单页 ≤12 走全量 | 边界 | 未执行 |
| TC-E03 | 罗马+阿拉伯页码混排 | 导入 D6 | 印刷页码提取与目录偏移正确；`printed_page` 与章节起始页吻合 | 解析 | 未执行 |
| TC-E04 | 低内存降分辨率 | 设置 `ocr_max_image_dimension=500` 或模拟低内存后索引 | 渲染改用 500 降级尺寸；不 OOM、不崩溃；日志记录内存估算基于选中页数 | 内存红线 | 未执行 |
| TC-E05 | 超大批量 | 连续对 10 个 PDF 启动索引 | `IndexRuntime` 正确互斥/清理；无死锁；事件不串 PDF | 并发 | 未执行 |
| TC-E06 | 重启后搜索服务一致 | 索引完成后重启应用再搜索 | 索引版本一致，无需重建，结果一致 | 回归 | 未执行 |

### 6.6 性能与基准（F 组）

| ID | 用例 | 测量方法 | 通过标准 | 状态 |
| --- | --- | --- | --- | --- |
| TC-F01 | 数字版基线 | D1 测 TimeToFirstSearchable、OCR 对数、内存峰值 | OCR=0；TimeToFirstSearchable 与内存不高于基线 | 未执行 |
| TC-F02 | 扫描版关键页模式 | D2/D3 对比全量 OCR：OCR 页数、耗时、内存峰值、TimeToFirstSearchable | OcrPageRatio：D2 ≤ 10%、D3 ≤ 20%；时延较全量降低一个数量级；内存峰值不高于全量 | 未执行 |
| TC-F03 | 召回类指标 | 按 §2.1 对基准集统计 MustIncludeRecall、KeySectionRecall、QueryEvidenceRecall@5、ExpansionRecall、SilentMissRate、FieldF1 | 全部达到 §2.1 阈值 | 未执行 |
| TC-F04 | 补扫时延 | D8 记录查询触发补扫到重查命中的耗时 | 不阻塞查询响应；单页补扫在可接受交互时延内完成（记录 p95） | 未执行 |

---

## 7. 回归红线检查表

每轮回归必须逐项核对，任何一项失败按阻断缺陷处理：

| 编号 | 红线 | 验证方式 | 关联用例 | 当前状态 |
| --- | --- | --- | --- | --- |
| R01 | 默认不启用二值化/Sauvola（m1） | `ocr_service` 默认预处理 `Auto`；`apply_preprocess` 单测；真实 OCR 识别字符数回归 | 既有 `ocr_service` 测试 + TC-C05 | 代码级核对通过，未运行 |
| R02 | 部分失败/跳过不得标 `done`（m3） | schema CHECK + 索引失败/跳过流程检查 | TC-A04、TC-B03、`test_schema_v7...` | 未运行 |
| R03 | `force` 必须删 Tantivy 索引（m4） | 旧内容唯一词检索必须 0 命中 | TC-D02 | 未运行 |
| R04 | 热路径不用 `pdf-extract`（m11） | 代码评审：新管线只走 `PdfService::analyze_document` | TC-A03、TC-E01 | 代码级核对通过 |
| R05 | 同步命令不跑整条管线（m12） | 索引期间 UI/IPC 响应检查 | TC-B01 | 未运行 |
| R06 | pdfium 唯一线程（m13） | 全仓只有一个 `Pdfium::new` 站点；分析/渲染共用 worker；跨线程渲染测试 | 既有 `test_render_across_threads_no_deadlock`、TC-A03 | 代码级核对通过，单测未运行 |
| R07 | 索引升级须回填（m15） | v6→v7 旧库启动后旧关键词可搜 | TC-D01 | 未运行 |
| R08 | 单 OCR 实例/单 worker | 唯一 `Mutex<OcrService>`；补扫线程串行争用该实例 | TC-B05、TC-C06 | 代码级核对通过 |
| R09 | 内存估算按实际选中页数 | `estimate_task_memory(plan.ocr_pages.len(), ...)`；低内存降分辨率 | `test_estimate_task_memory_follows_selected_pages`、TC-E04 | 静态核对通过，单测未运行 |
| R10 | 不持锁回调重取同锁（m10） | 锁作用域人工复查；`apply_preprocess_mode` 已拆分为读设置与加锁两步 | TC-E05 | 代码级核对通过 |
| R11 | 既有搜索/队列/重启恢复不回归 | 全量既有测试 + 冒烟 | TC-C01、TC-E06 | 未运行 |

---

## 8. 测试执行顺序与环境准备

### 8.1 执行前准入

1. 目标机安装 Rust stable + VS 2022 BuildTools + Node.js，并验证：
   ```powershell
   cargo --version
   rustc --version
   Test-Path "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
   ```
2. 准备 D1–D13 测试夹具与基准查询集，放置于测试机本地目录（不提交大文件）。
3. 备份/隔离用户数据目录，使用独立测试数据目录与搜索索引目录。
4. 记录基线：在当前安装包上先跑一遍全量 OCR（数字版/扫描版）留存 OCR 页数、耗时、内存峰值。

### 8.2 执行步骤

```powershell
# 1) Rust 编译与单测
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
cd D:\Qagent\Project\PDF-Manager-Tauri\src-tauri
cargo check
cargo test

# 2) 前端类型与构建
cd ..
npx tsc --noEmit
npm run build

# 3) 启动应用执行 L5/L6（手动/脚本取样）
npm run tauri dev
```

### 8.3 推荐执行顺序

1. L2 `cargo check` → 解决编译错误；
2. L1 `cargo test` → 纯函数与命令逻辑；
3. L3 前端检查；
4. L4 集成用例（A/B/C/D 组优先）；
5. L5 端到端（D1→D2→D3→D4→D8→D12→D9→D10）；
6. L6 性能基准与指标统计；
7. 回归红线表逐项签字确认。

---

## 9. 缺陷分级与处理

| 级别 | 定义 | 示例 | 处理 |
| --- | --- | --- | --- |
| P0 阻断 | 崩溃/死锁/数据损坏/红线违背 | pdfium 二次初始化挂死；跳过页标 done；force 残留旧索引；v7 升级后搜索全空 | 立即修复，阻塞发布 |
| P1 严重 | 核心验收指标不达标或明显漏检 | 数字版发生 OCR；硬条款页未选；无结果不提示未扫页 | 发布前必须修复或经用户书面接受 |
| P2 一般 | 非核心功能/UI 显示错误 | 地图状态标签不准；补扫后地图未刷新；日志字段缺失 | 排期修复 |
| P3 轻微 | 文案/样式/可访问性 | a11y 警告、文案不统一 | 可记录后处理 |

每个缺陷记录：ID、关联用例、环境、复现步骤、实际/期望、日志/DB 片段、严重级别、修复提交、回归结果。

---

## 10. 执行记录模板

执行人填写下表；未执行的用例保持“未执行”，不得用推断结果填充。

| 日期 | 执行人 | 环境（OS/Rust/Node/模型） | 命令或用例 | 结果 | 证据/日志路径 | 缺陷 ID |
| --- | --- | --- | --- | --- | --- | --- |
| 2026-12-30 | QAgent（静态/前端） | Windows / 无 Rust / Node v24.13.0 | `npx tsc --noEmit` | 通过 | exit 0 | — |
| 2026-12-30 | QAgent（静态/前端） | 同上 | `npm run build` | 通过 | 66 modules，3.59s | — |
| 2026-12-30 | QAgent（静态/前端） | 同上 | Rust 括号平衡检查 | 通过 | 16 文件全部 OK | — |
| 待填 | 待填 | 需工具链 | `cargo check` | 未执行 | — | — |
| 待填 | 待填 | 需工具链 | `cargo test` | 未执行 | — | — |
| 待填 | 待填 | 桌面 + PDF 夹具 | TC-A01 ~ TC-F04 | 未执行 | — | — |

---

## 11. 当前状态与进入下一阶段的条件

### 已完成（本机可执行项）

- [x] 测试计划与用例设计成文；
- [x] 单元测试代码静态盘点（44 个相关测试）；
- [x] 前端类型检查（`npx tsc --noEmit`）通过；
- [x] 前端生产构建（`npm run build`）通过；
- [x] Rust 文件括号/字符串平衡静态检查通过（16 文件）。

### 未执行（需目标环境）

- [ ] `cargo check` / `cargo test`；
- [ ] L4 集成测试（A/B/C/D/E 组）；
- [ ] L5 端到端 UI 验收；
- [ ] L6 性能基准与 9 项指标统计；
- [ ] 真实合同基准集与 12 类必测场景全部通过。

### 退出测试条件

1. `cargo check`、`cargo test`、`npx tsc --noEmit`、`npm run build` 全部通过；
2. §6 全部 P0/P1 用例通过，性能指标达到 §2.1 阈值；
3. §7 回归红线逐项确认通过；
4. 无未关闭的 P0/P1 缺陷；
5. 测试记录表填写完整并附可复核证据（日志、DB 查询结果、基准统计表）。
