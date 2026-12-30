# 关键页优先的合同 PDF 索引改造方案

> 项目：PDF Manager（Tauri 2 / Rust / Svelte）
> 日期：2026-12-30
> 状态：待评审，尚未改动代码
> 目标文件：`docs/optimization/key-page-selective-ocr-redesign.md`

---

## 1. 一页结论

**现状问题不是“OCR 太慢”，而是架构前提错了：系统默认“整本 PDF 必须逐页 OCR 完，才有资格被搜索”。**

本方案把前提改成：

> **先建文档骨架 → 用低成本信号找出高价值页/区域 → 只对关键页做 OCR → 用户搜索时再按需补扫未识别页，并把覆盖度显式告诉用户。**

核心由 6 个能力组成：

1. **原生文本优先（Native-First）**：文字型/混合型 PDF 先按页读内嵌文本层；文本质量合格就完全不做 OCR。
2. **关键页路由（Page Value Router）**：结合书签/目录、页脚页码、合同角色词典、版面视觉信号（签章、表格、大标题、空白页）计算页面价值，输出“必选页 + 可选页 + 跳过页及原因”。
3. **目录优先的扫描件策略（TOC-First）**：扫描合同先只识别前若干页的目录/页脚，建立“印刷页码 → PDF 物理页”映射，再按目录定位关键条款；没有目录时才退回视觉粗筛 + 标题区域 OCR。
4. **跨页条款闭合与条款级分块**：命中“付款条款”时返回完整条款（跨页续页一并纳入），而不是只返回标题所在的一页。
5. **查询时按需补扫（Lazy Expansion / Zero-Silent-Miss）**：初始索引永远可能不完整；搜索没把握时，自动从未识别页里选候选页补扫、重排，再增量合并结果。
6. **显式覆盖度与证据链**：每个页面记录 `原生 / 已 OCR / 跳过 / 待补扫 / 需复核`，每条结果带页码、章节路径、文本来源与坐标；绝不把“跳过”伪装成“识别完成”。

**“比行业最好还要好 100 倍”的工程化定义**：不承诺玄学准确率 100 倍，而是把**单位有效答案的成本**做到数量级下降，同时用基准测试守住召回：

- 300 页合同：完整 OCR 页数从 300 页降到 **0 页（数字版）或 10–25 页（扫描版，标准模式）**；
- 首次可用时间：从“等整本 OCR 完成”降到**秒级首屏 + 按需补扫**；
- 关键页召回：在自建中文合同基准上 **必选页召回 ≥ 99%，签章/金额/付款/解除/争议五类硬召回 100%**；
- 静默漏页：**0**。未索引页永远可见、可补扫，搜索无结果时不得冒充“全文没有”。

> 所有百分比与倍数在 Phase 0 先测当前基线，再按实测校准；禁止把未经 benchmark 验证的数字写进验收。

---

## 2. 现状诊断（代码证据）

| 问题 | 位置 | 影响 |
|---|---|---|
| OCR 无视 PDF 类型，整本逐页执行 | `src-tauri/src/commands/ocr.rs`：`run_queue_loop` 中 `for page_num in 1..=page_count` 无条件调用 `process_page` | 文字型合同也整本渲染 + OCR；几百页扫描合同等待极长 |
| `pdf_type` 只做展示，不驱动处理 | `src-tauri/src/commands/ocr.rs::start_ocr` 未读取 `pdf_type`；`pdf_service.rs::detect_type` 只写库 | “智能识别 PDF 类型”没有进入主链路 |
| 导入时做整本 `pdf-extract` | `src-tauri/src/services/pdf_service.rs::detect_type` → `extract_text` | 大文件导入慢；且 `pdf-extract` 对 Identity-H 字体会 panic（已用 catch_unwind 兜底，但路径本身不应留在热路径） |
| 检索只有页级整页文本 | `src-tauri/src/services/search_service.rs` schema v6，只有 `page_id/pdf_id/folder_id/page_number/content` | 无法按章节、条款、页面类型检索；跨页条款被割裂；没有覆盖度概念 |
| 状态语义只有全量完成 | `db/schema.rs`：`pdfs.status ∈ pending/processing/done/error`，`pdf_pages.ocr_status ∈ pending/done/error` | 无法表达“关键页已就绪，但其余页尚未识别”；部分覆盖无法被 UI 正确呈现 |
| 前端 API 只有整本 `startOcr(pdfId, force)` | `src/lib/api/index.ts` | 无法选页、看关键页地图、按页补扫、展示索引覆盖度 |
| 任务内存按全本页数估算 | `commands/ocr.rs`：`estimate_task_memory(page_count, ...)` | 关键页模式若沿用会严重高估内存，触发无谓排队 |

**结论**：需要在“导入 → 页面分析 → OCR → 索引 → 搜索”之间新增一层**文档理解与路由层**，而不是在现有循环里加几个 if。

---

## 3. 行业最佳实践与可借鉴点

以下为本次调研的核心来源（访问日期：2026-12-30）：

| 来源 | 关键做法 | 对本方案的启示 |
|---|---|---|
| [Azure AI Document Intelligence – Layout](https://learn.microsoft.com/en-us/azure/ai-services/document-intelligence/prebuilt/layout?view=doc-intel-4.0.0) | 识别页面、段落、标题/章节标题/页眉/页脚/页码角色、表格、选区、图表，输出层级 `sections` 与 Markdown；大文档可用 `pages` 参数指定页范围 | 页面角色 + 章节层级 + 表格结构是文档智能的基础；页范围选择必须是一等能力 |
| [Azure AI Document Intelligence – Contract](https://learn.microsoft.com/en-us/azure/ai-services/document-intelligence/prebuilt/contract?view=doc-intel-4.0.0) | 预置合同模型抽取 Parties、Jurisdictions、Contract ID、Title 等字段；文档明确当前主要支持英文 | 合同字段抽取要“结构化 + 可定位”；中文合同不能直接照搬英文预置模型，需做中文规则/模型 |
| [AWS Textract – Analyze Lending](https://docs.aws.amazon.com/textract/latest/dg/lending-document-classification-extraction.html) | 先把整包文档拆页，按页分类文档类型，再将页面路由到不同抽取能力，并检测签名 | **按页分类 → 按页路由** 是成熟的生产模式；合同可按“页面角色”做类似路由 |
| [AWS Textract – Analyzing documents](https://docs.aws.amazon.com/textract/latest/dg/how-it-works-analyzing.html) | 输出文本、表单键值、表格、查询结果、签名坐标，以及标题/章节标题/页眉页脚/表格/图表等版面元素，按阅读顺序返回 | 关键字段必须保留证据坐标；签名/盖章检测值得作为页面价值信号 |
| [PaddleOCR 3.0 Technical Report](https://arxiv.org/html/2507.05595v1) / [PP-StructureV3](http://www.paddleocr.ai/main/en/version3.x/pipeline_usage/PP-StructureV3.html) | PP-OCRv5 轻量模型（<100M 参数）；PP-StructureV3 集成版面检测、表格识别、公式识别、阅读顺序恢复、Markdown 输出；模块可独立替换 | 项目已有 PP-OCRv5；下一步不必上大 VLM，补“版面/角色层”即可获得大部分收益 |
| [Docling Model Catalog](https://docling-project.github.io/docling/usage/model_catalog/) | 将文档转换拆成可插拔阶段：版面检测（RT-DETR 系列）、OCR、表格结构（TableFormer）、VLM；支持自动 OCR / 强制全页 OCR | 用“分阶段流水线”解耦：页面路由、OCR、结构重建、索引可分别测试与替换 |
| [RAGFlow Dataset Configuration](https://ragflow.io/docs/dataset_configuration) | 按文档类型选择解析方式（General / Manual / Paper / Laws / Book）；标题层级切块保留完整 `Part > Chapter > Section` 路径；父儿分块（子块检索、父块给上下文）；支持页范围与混合检索 | 合同应采用“法条型标题层级切块 + 父子分块 + 父路径上下文”，而不是 512 字硬切 |
| [ColPali (ICLR 2025)](https://arxiv.org/abs/2407.01449) | 直接对页面图像做多向量嵌入 + late interaction，在视觉丰富文档检索上显著优于传统 OCR 文本管线 | 版面和视觉信息确实重要；但 VLM 页面嵌入体积大、精确数字/条款匹配弱，本方案只把视觉作为**低成本分流信号**，视觉嵌入列为可选增强 |
| [arXiv:2612.14284](https://arxiv.org/html/2612.14284v1) | 预实验发现“看起来复杂”并不预测文本抽取损失；路由应先基于**直接抽取质量信号**决定是否换抽取器，再决定模型 | 不要把“版面复杂分类器”当作是否 OCR 的唯一依据；必须逐页检查原生文本的实际可读性，并保留失败回退 |
| [arXiv:2608.06607](https://arxiv.org/html/2608.06607v1) | 预推理路由在退化表单上可省 31–77% 成本，但路由器高度依赖具体数据分布、跨数据集不迁移，必须在自家语料上验证 | 页面价值权重必须可校准；用本项目中文合同样本做 benchmark，而不是照搬论文权重 |

### 3.1 行业共同点与本项目可超越的空档

行业方案已经做得好的：

- 文档版面分析、阅读顺序、表格结构；
- 页级文档类型分类与路由（尤其 AWS Lending）；
- 层级化 chunk、父子块检索（RAGFlow）；
- 视觉嵌入检索（ColPali）。

**行业仍普遍没有做好的 5 个空档，正是本项目的领先点：**

1. **解析前的“值不值得识别”**：云服务通常提供 `pages` 参数，但“哪些页值得”仍由调用方决定；开源解析器默认整本解析。我们要默认自动做页面价值路由。
2. **目录驱动跳过正文**：扫描合同先读目录页脚、建立页码映射、只读目标条款，是合同场景特有的高杠杆手段，通用文档管线几乎不做。
3. **查询时闭环补扫**：没有检索系统会在“初始只索引关键页”时，基于查询低置信度自动去未索引页补扫并重排；这是“敢跳过”的安全网。
4. **覆盖度诚实性**：多数系统把“没有命中”直接等同于“文档里没有”；本方案必须显式展示“未读取页数”和“继续查找”动作。
5. **完全本地 + 可审计**：合同高度敏感；本方案不依赖云 API，不把 OCR 结果交给不可见模型，所有结论都能回溯到页码/坐标/原文。

---

## 4. 目标与设计原则

### 4.1 设计原则

1. **Native-First**：能读文本层就不 OCR；文本层质量差才降级到 OCR。
2. **Selective, Not Blind**：OCR 页数由页面价值决定，不由“PDF 总页数”决定。
3. **Recall Over Compression**：先保证不漏关键页，再压缩页数；必选页不受预算裁剪。
4. **Zero Silent Miss**：未索引页必须可见、可补扫；搜索无结果时明确覆盖度。
5. **Structure Over Strings**：索引对象是“章节/条款/表格行”，不是整页字符串。
6. **Evidence-First**：字段与答案必须带证据（页、框、原文）；模型只能做校验/归一化，不能无证据生成。
7. **Local & Private**：默认全本地；任何未来云端能力必须显式开启并告知。
8. **Incremental & Idempotent**：页级内容哈希 + 流水线版本；重跑不重复、不污染索引。
9. **Respect Existing Runtime Constraints**：单 pdfium 渲染线程、单 OCR 工作线程、Tauri 同步命令不阻塞、Sauvola 默认关闭、Force 重识别必须清 Tantivy 索引。

### 4.2 可验收目标

| 指标 | 现状（整本 OCR） | 目标（标准模式） |
|---|---|---|
| 300 页数字版合同 OCR 页数 | 300 | **0**（仅原生文本抽取） |
| 300 页扫描版合同整页 OCR 数 | 300 | **≤ 10%（约 ≤ 30 页）；有目录时目标 ≤ 8%（约 ≤ 24 页）** |
| 无目录扫描件 OCR 页数 | 300 | **≤ 20%，并明确提示“未检测到目录”** |
| 首次可搜索时间 | 整本 OCR 完成 | 数字版 p95 ≤ 15s；扫描版 300 页有目录 p95 ≤ 60s（以 Phase 0 基线校准） |
| 必选关键页召回 | — | **≥ 99%**；签章/金额/付款/解除/争议五类 **100%** |
| 关键条款范围召回 | — | **≥ 98%**（含跨页续页） |
| 查询证据 Recall@5 | — | **≥ 95%** |
| 未索引页查询扩展召回 | 不适用 | 一次扩展后 **≥ 98%**，且“无结果”误报为 **0** |
| 静默漏页 | 无可观测性 | **0** |

> 关于“100 倍”：以 300 页合同为例，首轮从 300 页整本 OCR 降到 0–24 页，OCR 工作量下降约 12–∞ 倍；若以“用户等到能检索”为口径，在数字合同上从“整本 OCR 完成”变为“秒级原生索引”，交互时延可达两个数量级改善。**最终以 Phase 0/3 实测报告为准，不预先承诺不存在的准确率倍数。**

---

## 5. 总体架构

```mermaid
flowchart TD
    A[导入 PDF] --> B[L0 文档骨架<br/>按页原生文本 + 书签 + 页标签 + 页数]
    B --> C{页面是否有可用文本层?}
    C -->|是| D[直接建页级文本索引<br/>不 OCR]
    C -->|否/质量差| E[L1 页面路由<br/>书签/目录/角色词典/视觉信号]
    E --> F[扫描件 TOC-First<br/>先识别前几页目录+页脚]
    F --> G[L2 关键页集合<br/>必选页 + 角色页 + 跨页条款闭合]
    G --> H[L3 选择性 OCR<br/>仅关键页整页 OCR；必要时区域 OCR]
    D --> I[L4 结构重建<br/>章节树/条款/表格/父儿分块]
    H --> I
    I --> J[检索索引<br/>Tantivy v7 + 可选本地向量]
    J --> K[用户搜索]
    K --> L{覆盖度完整或证据足够?}
    L -->|是| M[返回结果 + 证据 + 覆盖度]
    L -->|否| N[L5 查询时补扫<br/>选未索引候选页 -> OCR -> 重排]
    N --> M
```

### 5.1 新增模块（建议）

| 模块 | 职责 |
|---|---|
| `services/document_model.rs` | 文档结构模型：`DocNode`、`Section`、`Chunk`、`PageFeature` |
| `services/native_text.rs` | 按页读取原生文本与字符框、文本质量评分；封装到唯一渲染线程 |
| `services/page_selector.rs` | 页面价值评分、目录/书签映射、预算控制、关键页集合与理由 |
| `services/contract_roles.rs` | 中文合同页面角色与条款词典（可配置、可扩展） |
| `services/toc_parser.rs` | 目录识别/解析、印刷页码与物理页映射、标题模糊校验 |
| `services/structure_builder.rs` | 章节树、跨页条款闭合、表格跨页续接 |
| `services/chunk_service.rs` | 条款/段落/表格行父子分块、章节路径拼装 |
| `services/query_expander.rs` | 搜索置信度判断、未索引候选页选择、补扫调度与结果合并 |
| `services/index_job.rs` | 页级持久化任务：阶段、优先级、取消、恢复、进度事件 |
| `commands/index.rs`（或扩展 `commands/ocr.rs`） | 新 Tauri 命令：`start_index`、`get_key_page_map`、`ocr_page`、`search_with_expansion` 等 |

---

## 6. 核心算法设计

### 6.1 L0：文档骨架与原生文本体检（零 OCR）

对每一页计算“是否值得信任原生文本层”。**这是直接质量信号，不是版面复杂度猜测**（对应 arXiv:2612.14284 的教训）。

每页采集：

- 页数、页面宽高、旋转角度、PDF 页标签（如 i, ii, 1, 2）；
- 书签/大纲节点：标题、层级、目标物理页；
- 原生文本：字符数、CJK 字符比例、可打印字符比例、替换符 `�` 比例、空白比例；
- 质量异常：连续超长无空格 token 比例（字距丢失信号）、重复字符/乱码、字符框覆盖率（文本 bbox 面积 / 页面面积）；
- 视觉粗特征（低分辨率 72–96 DPI 灰度/颜色，仅用于页面价值路由，不用于判定文本可读性）：
  - 墨水占比、空白占比；
  - 表格线/网格强度；
  - 顶部大字号块/标题块强度；
  - 红色印章像素占比；
  - 页脚区域文本/图形强度。

**原生文本可用条件（默认阈值，需用基准校准）：**

```text
native_ok =
  chars >= 40
  AND replacement_ratio < 0.02
  AND printable_ratio > 0.95
  AND long_token_ratio < 0.10
  AND text_bbox_coverage between 0.02 and 0.95
```

- `native_ok`：写入 `text_source = native`，直接进入 L4 分块索引，**不 OCR**。
- `native_ok = false`：候选扫描页，进入 L1 路由；如果 OCR 后仍失败，状态为 `needs_review`。
- 注意：当前 `pdf_type` 是文档级且依赖 `pdf-extract`。新路径应改为**页级** `text_source`，文档级 `pdf_type` 仅作统计展示。**不要再用 `pdf-extract` 整本抽取作为热路径**；优先复用 pdfium 唯一渲染线程的按页文本/字符框能力（Phase 0 验证 pdfium-render 0.8 对应 API）。

### 6.2 L1：页面路由与价值评分

页面价值不是“字多就重要”，而是合同业务价值。设置**硬规则 + 加权分数 + 预算**三层。

#### A. 必选硬规则（`must_include`，优先级最高，不被预算裁剪）

出现以下任一条件即必选：

1. 封面/首页（前 1–2 页）且含标题/合同编号/当事人；
2. 目录页（含“目录 / CONTENTS / 目 录”，或书签根节点对应页）；
3. 签章/签署页（出现“甲方（盖章）/乙方（盖章）/签字/日期/签署”或视觉检测到红色印章/签名区）；
4. 附件/附录起始页（“附件 / 附录 / 清单 / 报价单 / SOW / SLA”）；
5. 命中关键字段/条款锚点的页面：
   - 金额/价款/付款/结算/发票/税率/账户；
   - 交付/履行/验收/工期；
   - 违约/赔偿/责任限制/免责；
   - 解除/终止/生效/期限；
   - 争议/仲裁/管辖/适用法律；
6. 用户手动标记的关键页。

#### B. 加权价值分（可选页排序）

默认初始权重（Phase 0/3 用基准校准，不照搬论文）：

```text
score(page) =
    40 * role_prior            # 合同角色词典命中强度（0..1）
  + 25 * nav_anchor            # 书签/目录命中、邻近已选章节
  + 15 * structure_signal      # 标题层级、表格、编号条款
  + 10 * visual_event          # 签章/大标题/表格/非空白
  + 10 * section_continuity    # 处于已选条款/附件区间
```

产出：`key_score ∈ [0,1]`、`page_role`、`key_reasons`（JSON，界面可解释）。

#### C. 预算与分期

- 小文档（总页数 ≤ 12）：直接全量处理，避免“为省 8 页引入复杂度”。
- 标准模式：`budget = max(6, min(ceil(0.08 * N), 24))`（必选页不占预算限制）。
- 快速模式：封面 + 目录 + 签章 + 每类关键条款首页，目标 ≤ 5%。
- 深度模式：≤ 40% 或全量，用于重要合同/用户主动选择。
- 超过预算时只裁剪“可选页”中分数最低者；不得裁剪必选页。
- 被裁剪页记录 `coverage_state = skipped` 与理由（如 `budget` / `not_key`），**不是 done**。

### 6.3 扫描件 TOC-First：先读目录，再决定读哪几页

这是对几百页扫描合同最有效的杠杆。

#### 步骤

1. **找目录**：
   - 优先读 PDF 书签/大纲（免费、精确）；
   - 无书签：对前 `min(12, N)` 页逐页做“导航区 OCR”：
     - V1：整页低分辨率（如 150 DPI）OCR，直到连续 2 页不再是目录；
     - V2：先版面检测出文本块/标题行，仅 OCR 顶部标题 + 底部页脚，再判断是否目录。
2. **解析目录条目**：
   - 匹配 `标题 + 点线/空白 + 页码`，兼容 `3-5` 页码区间、无点线格式、换行标题；
   - 识别层级：`第X章 / 第X条 / 1. / 1.1 / （一） / 附件`；
   - 中文数字归一化。
3. **建立“印刷页码 → PDF 物理页”映射**：
   - 优先 PDF 页标签；
   - 否则抽样页脚区域（底部 10%）OCR 读取印刷页码，拟合 `physical = printed + offset`；处理罗马数字前置页；
   - 对每个目录条目的预测页，做标题区域（顶部 20–30%）模糊匹配（bigram Jaccard / 编辑距离）±2 页校验；低于阈值标 `toc_uncertain`。
4. **生成关键页候选**：
   - 按合同角色词典给目录条目分类；
   - 对选中的条目，纳入其**完整章节页范围**（从标题页到下一个同级/更高级标题前一页）；
   - 附件/表格按起始页 + 续页纳入。
5. **目录失败降级**：
   - 若没有目录/书签：低分辨率视觉粗筛所有页（空白、表格、红章、大标题块），只对候选页的**标题区域**做 OCR；
   - 若仍不确定：分层抽样 OCR（首 2 页 + 尾 2 页 + 每 25 页 1 页）估计结构，按角色补齐；
   - 最终 `needs_review` 页显示在关键页地图中，允许用户“一键补扫剩余/深度模式”。

> 关键点：对于扫描件，**没有 OCR 就无法读标题**；所以“区域 OCR（只读标题/页脚）”是比“整页 OCR”低一个数量级的中间层。切忌在 V1 就上大 VLM 做全页理解。

### 6.4 L2：关键页集合与跨页条款闭合

页面选择不能只选标题页。合同条款经常跨页，表格和附件会连续多页。

规则：

1. **条款闭合**：已选中的章节/条款，范围延伸到下一个同级或更高级标题；续页全部纳入 OCR。
2. **边界窗口**：对签章页、表格页、附件起始页额外纳入 ±1 页（防止签署页前一行或续表遗漏）。
3. **表格续接**：检测连续页中表头重复/列数一致/表格线连续，合并为一组；命中任一行则整表纳入。
4. **交叉引用**：如条款中出现“详见附件三 / 见第 7.2 条”，在 `doc_nodes` 中建边，用户检索附件或条款时可扩展关联页。
5. **最低覆盖保护**：如果最终必选页 < 4 且文档 > 12 页，强制补充最高分的 2 页，避免目录解析完全失败时索引为空。

输出：

```json
{
  "pdf_id": 42,
  "mode": "key_pages",
  "total_pages": 320,
  "selected_pages": [1, 2, 3, 4, 15, 16, 17, 56, 57, 118, 119, 120, 318, 319],
  "must_include_pages": [1, 2, 3, 56, 57, 318, 319],
  "skipped_pages": 306,
  "key_page_ratio": 0.044,
  "needs_review_pages": [],
  "selection_reasons": {
    "1": ["cover"],
    "56": ["role:payment", "toc:第7条 付款方式"],
    "318": ["role:signature", "visual:red_seal"]
  }
}
```

### 6.5 L3：选择性 OCR 与质量闸门

1. **只对 `text_source != native` 且被选中的页做整页 OCR**。
2. 复用现有 `OcrService::recognize_with_regions` 与单工作线程；**不要并行调用 pdfium/OCR**；**禁止默认启用 Sauvola 二值化预处理**（见项目记忆约束）。
3. **版面感知分组**：把 OCR 行/框按几何关系聚成段落、标题、表格单元格、签章区；恢复阅读顺序（V1 用几何启发式；V2 可接轻量版面模型）。
4. **质量闸门**：
   - 空文本、低置信、乱码比例高 → 标记 `needs_review`；
   - 可选重试一次：提高 DPI / 切换 server 模型（如果已启用）/ 换预处理模式（非 Sauvola）；
   - 重试耗尽仍失败：保留错误与原因，不伪造文本，不把该页标 `done`。
5. **页级缓存**：`content_hash = hash(pdf_sha256 + page_number + pipeline_version + ocr_model_version)`；内容未变且版本未变则直接复用，重跑只处理变化页。
6. **内存与进度**：按 `selected_pages` 数量估算内存与进度，不按总页数；每页处理后释放图像。

### 6.6 L4：结构重建、条款分块与检索索引

#### 章节树 `doc_nodes`

- 来源优先级：PDF 书签 > 目录解析 > 标题几何/字号/编号规则 > 合同角色启发式。
- 节点类型：`document / toc / chapter / clause / annex / signature / table_group`。
- 每个节点存：`title`、`level`、`start_page`、`end_page`、`parent_id`、`source`、`confidence`。

#### 父子分块 `doc_chunks`

- **父块**：完整条款/章节（保留上下文，供结果展示与问答）；
- **子块**：段落、表格行、列表项（用于精确检索）；
- **每个块必带**：`pdf_id`、`page_number`、`section_path`（如 `第7条 付款方式 > 7.2 分期付款`）、`text_source`、`bbox`、`content_hash`；
- **表格**：表头单独存储并拼到每行上下文；跨页表格合并逻辑组；
- **条款编号**：保留编号与层级，不把“7.2”切丢。

#### 检索索引（Tantivy v7）

在现有 v6 字段基础上新增：

| 字段 | 类型 | 用途 |
|---|---|---|
| `chunk_id` | u64 indexed/stored | 块级幂等替换 |
| `pdf_id` / `folder_id` | u64 indexed | 现有过滤下推 |
| `page_number` | u64 stored | 跳转与高亮 |
| `page_role` | STRING indexed | 按页面角色筛选（付款/违约/签章） |
| `is_key` | u64 indexed | 只看关键页 |
| `text_source` | STRING stored | native / ocr / hybrid |
| `section_path` | TEXT | 章节路径加权检索 |
| `title` | TEXT | 标题/条款名加权 |
| `content` | STRING | 现有中文分词：jieba 整词 + 单字 + bigram |
| `raw_content` | STORED | 片段与高亮 |

查询策略：

1. **字段加权**：`title` 4x、`section_path` 2.5x、`content` 1x；精确编号/金额/日期走短语/正则加权；
2. **同义词/角色扩展**：如 `违约金 ↔ 违约责任 ↔ 赔偿`、`付款 ↔ 支付 ↔ 价款 ↔ 结算`、`解除 ↔ 终止`、`签章 ↔ 盖章 ↔ 签字`；
3. **父儿回填**：命中子块后，返回所属父条款 + 章节路径 + 全部跨页文本；
4. **结果聚合**：保持现有“按 PDF 聚合”的 UI 行为；后端仍可返回页级/块级命中，由前端聚合。

#### 可选语义检索（Phase 3，非默认阻塞项）

- 本地中文小嵌入模型（如 `bge-small-zh-v1.5` ONNX，CPU 可跑）只对关键页的父/子块编码；
- 向量存储在 SQLite（blob）+ 内存余弦/ANN；与 BM25 做 RRF 融合；
- 模型懒加载，内存预算需单独测；关闭时不影响所有主流程；
- 不默认上 ColPali / 大 VLM：页面视觉模型数百 MB–GB 且对精确金额/条款不友好。

### 6.7 L5：查询时按需补扫（Zero-Silent-Miss）

这是“只索引关键页”仍然可信的关键闭环。

#### 触发条件

满足任一即触发补扫：

1. `coverage < full`；
2. 初始结果为空，或 top-1 分数/分差低于阈值；
3. 查询命中某个合同角色/条款类型，而该角色的完整章节未全部索引；
4. 用户点击“继续查找/补扫剩余页”。

#### 候选页选择 `scout_unindexed(query, k=8)`

按优先级：

1. **目录/章节映射**：同义角色命中未索引章节 → 取该章节首页及续页；
2. **邻近页**：已命中条款的上下相邻未索引页（跨页条款最可能藏在这里）；
3. **视觉角色匹配**：查询金额/付款 → 表格密集页；查询签章 → 红章/签名页；查询附件 → 附件起始页；
4. **原生文本页优先**：若有未入索引的原生文本页（例如新导入/历史数据），免费先补；
5. **仍无候选**：按页面价值分未索引页的 top-k（可解释地告诉用户补扫了哪些页）。

#### 执行与反馈

- 补扫任务插队到交互优先级（高于后台批处理），页级粒度；不阻塞 UI；
- 每补扫完一页，立刻更新索引并重新查询，前端以流式状态显示 `正在补扫第 56/320 页…`；
- 一轮默认最多 8 页，可点“继续扫描更多/扫描全部剩余”；
- **当未达到完全覆盖且仍无结果时，UI 必须显示“尚未扫描 N 页，结果可能不完整”，不能显示“文档中没有”**。

---

## 7. 数据模型与接口变更

### 7.1 SQLite 迁移（建议 schema v7）

新增/变更字段（通过带版本号的迁移执行，避免当前“忽略错误即跳过”的隐式迁移）：

```sql
-- 文档级索引元数据
ALTER TABLE pdfs ADD COLUMN index_mode TEXT DEFAULT 'key_pages';  -- key_pages | full | none
ALTER TABLE pdfs ADD COLUMN indexed_pages INTEGER DEFAULT 0;
ALTER TABLE pdfs ADD COLUMN key_pages INTEGER DEFAULT 0;
ALTER TABLE pdfs ADD COLUMN analysis_version INTEGER DEFAULT 0;

-- 页级状态（不动现有 ocr_status 的 CHECK 约束）
ALTER TABLE pdf_pages ADD COLUMN text_source TEXT;        -- native | ocr | hybrid | none
ALTER TABLE pdf_pages ADD COLUMN page_role TEXT;          -- cover/toc/clause/payment/signature/annex/blank/...
ALTER TABLE pdf_pages ADD COLUMN key_score REAL DEFAULT 0;
ALTER TABLE pdf_pages ADD COLUMN key_reasons TEXT;        -- JSON: [{code, detail}]
ALTER TABLE pdf_pages ADD COLUMN coverage_state TEXT DEFAULT 'unknown';
-- unknown | queued | processed | skipped | needs_review | error
ALTER TABLE pdf_pages ADD COLUMN section_path TEXT;
ALTER TABLE pdf_pages ADD COLUMN content_hash TEXT;
ALTER TABLE pdf_pages ADD COLUMN pipeline_version TEXT;

-- 章节/条款结构树
CREATE TABLE IF NOT EXISTS doc_nodes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pdf_id INTEGER NOT NULL,
  parent_id INTEGER,
  kind TEXT NOT NULL,             -- document/chapter/clause/annex/signature/toc
  title TEXT NOT NULL,
  level INTEGER NOT NULL DEFAULT 0,
  start_page INTEGER NOT NULL,
  end_page INTEGER NOT NULL,
  source TEXT NOT NULL,           -- outline/toc/heading/heuristic/user
  confidence REAL DEFAULT 0,
  order_idx INTEGER NOT NULL DEFAULT 0,
  FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);

-- 父子块
CREATE TABLE IF NOT EXISTS doc_chunks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pdf_id INTEGER NOT NULL,
  page_id INTEGER NOT NULL,
  node_id INTEGER,
  page_number INTEGER NOT NULL,
  section_path TEXT,
  kind TEXT NOT NULL,             -- clause/paragraph/table_row/caption
  text TEXT NOT NULL,
  bbox_json TEXT,
  char_count INTEGER DEFAULT 0,
  content_hash TEXT,
  FOREIGN KEY (pdf_id) REFERENCES pdfs(id) ON DELETE CASCADE
);

-- 页级可恢复任务
CREATE TABLE IF NOT EXISTS analysis_jobs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pdf_id INTEGER NOT NULL,
  mode TEXT NOT NULL,             -- key_pages/full/expand
  priority INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'pending',
  created_at TEXT DEFAULT CURRENT_TIMESTAMP,
  finished_at TEXT
);
CREATE TABLE IF NOT EXISTS analysis_job_pages (
  job_id INTEGER NOT NULL,
  page_number INTEGER NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending',
  reason TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (job_id, page_number)
);

-- 向量（Phase 3，可选）
CREATE TABLE IF NOT EXISTS chunk_embeddings (
  chunk_id INTEGER PRIMARY KEY,
  model TEXT NOT NULL,
  dims INTEGER NOT NULL,
  vector BLOB NOT NULL,
  content_hash TEXT NOT NULL
);
```

兼容策略：

- `ocr_queue` 与 `start_ocr` 保留作为全量模式/旧 API 兼容入口；
- 旧数据：`pdf_pages.ocr_text` 回填为 `doc_chunks(kind='paragraph')` 与 Tantivy v7，保证索引升级后搜索不变空（对应项目记忆 m15）；
- `force` 重建必须同步删除 `doc_nodes/doc_chunks/analysis_job_pages` 与 Tantivy 旧文档（对应 m4）；
- 索引 `.version` 升到 `7`；启动时自动从 DB 回填；旧索引先备份再重建。

### 7.2 新增 Tauri 命令（建议）

| 命令 | 说明 |
|---|---|
| `start_index(pdf_id, mode, force)` | 启动关键页/全量索引；立即返回，工作线程执行 |
| `get_index_coverage(pdf_id)` | 返回 `mode/total/indexed/key_pages/needs_review/pages` |
| `get_key_page_map(pdf_id)` | 关键页地图：页码、角色、分数、理由、状态 |
| `set_page_key(pdf_id, page, is_key)` | 用户手动纳入/排除关键页 |
| `ocr_page(pdf_id, page)` | 单页即时补扫（交互优先级） |
| `search_with_expansion(query, folder_id, allow_expand)` | 先返回已索引结果 + 补扫状态；事件流式更新 |
| `cancel_index_job(job_id)` | 取消任务（页级检查点） |

新增事件：`index-progress`（阶段、当前页、已索引页、关键页数、文案）；保留 `ocr-progress`/`ocr-queued` 兼容。

---

## 8. 前端交互与产品体验

### 8.1 PDF 列表状态

从单一“已识别”改为清晰的状态：

- `未索引`
- `关键页就绪 · 12/320 页`
- `全量就绪 · 320/320 页`
- `需复核 · 3 页`
- `分析中 · 第 56 页`

不把“关键页就绪”写成“OCR 完成”。

### 8.2 关键页地图

在 PDF 详情/预览侧边增加“关键页地图”：

- 页码缩略图/列表 + 角色徽标（封面、目录、付款、违约、签章、附件）；
- 每个关键页显示入选理由：`目录命中：第7条 付款方式` / `视觉：红色印章`；
- 支持手动“纳入/排除”与单页“OCR 此页”；
- 显示“跳过 306 页，搜索时可补扫”。

### 8.3 搜索结果的覆盖度提示

- 顶部条：`当前为关键页索引（已读取 14/320 页）`；
- 当无结果或覆盖不足：`尚未扫描 306 页，结果可能不完整` + 按钮 `扫描候选页` / `继续查找`；
- 每条结果：`第 56 页 · 第7条 付款方式 · OCR`，点击跳转并高亮；
- 提供筛选：`仅关键页` / `全部已索引页`；
- 补扫时流式显示：`已补扫 3 页，发现 2 条新结果`。

### 8.4 设置（默认值即可用）

- 默认索引模式：`关键页优先`（> 12 页文档），小文档全量；
- 查询时自动补扫：开；
- 目录优先：开；
- 语义检索：Phase 3 可选，关；
- 高级：关键页预算比例、扫描全部剩余页、重建索引。

---

## 9. 为什么比行业方案更好

> 比较基于公开文档能力，不贬低厂商；重点是说明本方案在**合同本地管理**这个具体场景下的组合优势。

| 维度 | 云文档智能（Azure DI / Textract） | 开源解析（PP-StructureV3 / Docling / MinerU） | 视觉 RAG（ColPali） | 本方案 |
|---|---|---|---|---|
| 原生文本 vs OCR | 提供 OCR/布局能力，页范围由调用方指定 | Docling 支持自动 OCR；多数默认整本解析 | 直接页面图像嵌入，基本绕过 OCR | **逐页原生文本质量判断 + 仅必要页 OCR** |
| 页面价值路由 | AWS Lending 有页分类/路由，但整包页面仍进入分析管线；通用合同需自建 | 通常按整本/页范围解析，缺少“哪些页值得” | 页级检索但非“先选页再 OCR” | **合同角色词典 + 目录/书签 + 视觉信号 + 预算 + 必选保护** |
| 扫描件目录利用 | 通用布局模型可读目录，但不会据此跳过正文 | 同样以全量解析为主 | 不依赖目录 | **TOC-First：先读目录+页脚，建立页码映射，按条款跳读** |
| 查询时补扫 | 无检索期闭环 | 无 | 页级检索但需预先嵌入所有页 | **覆盖度驱动 + 未索引候选页补扫 + 重排 + UI 明示** |
| 结构粒度 | 段落/章节/表格/选区 | 版面元素/章节/表格 | 页面图像块 | **条款级父子块 + 跨页条款闭合 + 表格续接 + 交叉引用** |
| 本地隐私 | 需上传云端 | 可本地但依赖 Python 重栈 | 模型大，本地 CPU 不现实 | **Rust/Tauri 本地闭环，不新增重模型即可跑 V1** |
| 可审计性 | 返回坐标，但调用黑盒 | 可读源码但管线复杂 | 相似度分数不直观 | **每个关键页有理由；每个结果有来源/页码/章节/坐标；覆盖度诚实** |
| 成本结构 | 按页计费，长合同成本线性增长 | 全本解析时长随页数线性增长 | 页面视觉嵌入成本高 | **首轮成本随关键页数增长，不随总页数线性增长** |

**总结**：行业“最好”的单点能力我们借鉴并本地化；真正的领先来自把**目录路由、按需 OCR、查询时补扫、覆盖度诚实性**组合成合同专属的闭环。这不是“再换一个更大的模型”，而是把**信息获取的单位成本**改掉。

---

## 10. 分阶段实施计划

### Phase 0：基线、验证与基准集（先测再改）

交付：

1. 在现有代码加轻量计时日志：单页渲染耗时、OCR 耗时、每本总耗时；建立当前性能基线。
2. 验证 pdfium-render 0.8 的**按页文本/字符框**与 PDF 书签/页标签读取能力（遵守单渲染线程约束，不回到 `pdf-extract` 整本路径）。
3. 建立中文合同基准集（建议 20–30 份，至少覆盖：数字版、扫描版、混合版；10–500 页；有/无目录；含表格/附件/签章）。
4. 标注：必选页、页面角色、关键字段（含页码/原文）、40 条自然语言查询 + 20 条精确编号/金额查询。
5. 固化本方案的 schema 草案与回归红线测试清单。

退出条件：能回答“当前 300 页合同整本 OCR 需要多久”“新方案每个阶段预计省多少页”。

### Phase 1：MVP（不引入新模型即可上线价值）

范围：

- L0 原生文本逐页体检；
- L1 书签/目录 + 中文合同角色词典 + 必选规则 + 预算；
- L2 关键页集合 + 条款范围闭合（单页/连续页）；
- SQLite v7 迁移 + 覆盖度字段；
- 新页级任务 + `start_index` / `get_key_page_map` / `get_index_coverage`；
- Tantivy v7 页/块索引 + 旧数据回填；
- 数字版不 OCR、扫描版仅关键页 OCR；
- UI：状态、关键页地图、搜索覆盖度条。

退出条件：

- 数字版 300 页合同 OCR 页数 = 0；
- 有目录扫描合同 OCR 页数 ≤ 15%；
- 不出现“跳过页被标 done”；
- 现有搜索/高亮/队列/重启恢复测试全部通过。

### Phase 2：结构、检索与查询时补扫

范围：

- `toc_parser`（印刷页码映射、目录模糊校验、跨页范围）；
- `structure_builder`（章节树、跨页条款、表格续接、交叉引用）；
- 父子分块 + 章节路径加权检索 + 同义词/角色扩展；
- `query_expander` + `search_with_expansion` 流式补扫；
- 关键字段确定性抽取（合同编号、当事人、金额、日期、付款、期限、争议等）+ 证据坐标；
- 无目录扫描件的视觉粗筛 + 标题区域 OCR 降级路径；
- 历史库回填和增量重索引。

退出条件：

- 关键页召回 ≥ 99%，五类硬召回 100%（基准集）；
- 查询扩展召回 ≥ 98%，无“未扫描却显示无结果”；
- 查询结果包含完整跨页条款。

### Phase 3：语义增强与持续学习（按收益决定）

范围：

- 可选本地中文嵌入 + RRF 融合（懒加载、可关闭）；
- 可选 reranker（仅在基准显示收益时启用）；
- 用户反馈（纳入/排除、字段纠错）用于轻量权重校准；
- 可选的页面视觉特征/嵌入用于无文本图页；
- 完整 benchmark 报告与性能优化。

退出条件：语义检索在基准上有可量化增益且内存/时延在预算内，否则不上线。

---

## 11. 验收、基准与回归红线

### 11.1 基准指标

1. **MustIncludeRecall**：必选页全部进入关键页集的比例。目标 ≥ 99%；五类硬召回 100%。
2. **KeySectionRecall**：关键条款完整范围（含续页）被纳入的比例。目标 ≥ 98%。
3. **OcrPageRatio**：`OCR 页数 / 总页数`。数字版 0；有目录扫描版 ≤ 8–10%；无目录 ≤ 20%。
4. **TimeToFirstSearchable**：从点击到第一轮可搜索结果的 p95。Phase 0 测基线，目标相对当前全量流程降低一个数量级。
5. **QueryEvidenceRecall@5**：基准查询中正确证据出现在前 5 的比例 ≥ 95%。
6. **ExpansionRecall**：金标页初始未索引时，经过一轮查询补扫被找回的比例 ≥ 98%。
7. **SilentMissRate**：系统显示“无结果”但文档实际含答案且未索引的比例 = 0（通过 UI 覆盖度提示 + 测试保证）。
8. **FieldF1**：金额、日期、合同编号、当事人等字段按规范化后计算；数字/编号类字段应优先保证精确。
9. **MemoryPeak / P95 Latency**：不得高于当前全量 OCR 的峰值预算；模型按需卸载。

### 11.2 必须保留的工程红线（来自项目记忆与现有架构）

- 不在 OCR 主路径默认启用二值化/Sauvola（m1）；
- 不并行初始化 pdfium；全进程唯一渲染线程（m13）；
- 不用 `pdf-extract` 整本抽取做热路径（m11，真实合同会 panic）；
- 同步 Tauri 命令不执行完整管线；工作线程 + 异常兜底（m12）；
- 部分页失败不得标 `done`；跳过与失败必须区分（m3）；
- `force` 重识别必须删除 Tantivy 索引（m4）；
- 索引版本升级必须从 DB 回填，旧搜索不能静默变空（m15）；
- 单 OCR 实例/单 worker，避免重复加载模型与并发问题；
- 任务内存估算按实际选中页数，不按总页数。

### 11.3 必测用例

- 数字版 PDF（原生文本完整）：0 OCR、全部页面可搜索；
- 扫描版有目录合同：目录解析、页码偏移、跨页条款；
- 扫描版无目录合同：降级路径不崩溃、预算生效、UI 提示明确；
- 混合版 PDF（部分页文字、部分页扫描）：逐页分流正确；
- 加密/损坏/0 页/单页/空白页；
- 页码罗马数字 + 阿拉伯数字混排；
- 跨页表格跨页条款；
- 查询扩展：未索引页含答案 → 自动补扫后命中；
- 取消任务/应用重启恢复：页级断点续跑；
- 索引 v6→v7 迁移回填；
- 强制重建后无旧索引残留；
- 低内存模式下降分辨率/排队不崩溃。

---

## 12. 风险、边界与反模式

| 风险 | 影响 | 应对 |
|---|---|---|
| 目录缺失/目录错误/页码偏移 | 关键页漏选 | 书签优先；页脚 OCR 校准；标题模糊校验；查询补扫兜底；UI 显示 `needs_review` |
| 扫描件无目录且版面杂乱 | 粗筛误选/漏选 | 保守扩大预算（≤20%）；分层抽样 OCR；搜索扩展；一键深度扫描 |
| 原生文本“看起来有字”但乱码/缺字 | 误跳过 OCR | 直接文本质量信号（替换符、长 token、覆盖率）；不合格降级 OCR；基准校准阈值 |
| 不同合同结构差异大 | 固定权重失效 | 角色词典可配置；先基准校准；用户纠错反馈；不照搬论文/云厂商权重 |
| 表格金额抽取错误 | 高风险业务错误 | 表格结构感知、数值规范化、保留原文证据；关键字段可复核；不让 LLM 无证据生成 |
| 查询补扫太慢 | 体验下降 | 低分辨率/区域 OCR 先行；交互优先队列；每轮限 8 页；增量流式返回 |
| 模型/索引升级导致旧数据不可搜 | 回归 | 版本号 + DB 回填 + 旧索引备份 + 启动自检（m15） |
| 新增嵌入模型占内存 | 低配机器卡顿 | Phase 3 再评估；懒加载；可关闭；严格内存预算 |
| 过度依赖大模型/VLM | 体积、时延、隐私、幻觉 | V1 纯 Rust 启发式 + 现有 PP-OCRv5；VLM 永不作为默认热路径 |

### 反模式（不要做）

- ❌ 用一个“页面复杂度分类器”直接决定是否 OCR（arXiv:2612.14284 已表明感知复杂度不预测抽取损失）；
- ❌ 只选标题页、不闭合跨页条款；
- ❌ 跳过页标 `done` 或把“关键页完成”显示为“OCR 完成”；
- ❌ 搜索无结果却不告诉用户还有未扫描页；
- ❌ 为了“自动”把未识别页全部后台偷偷 OCR 掉（等于回到全量）；
- ❌ 直接上几百 MB 的页面 VLM/ColPali 做默认引擎；
- ❌ 多线程并发初始化 pdfium 或并发跑多个 OCR 实例。

---

## 13. 建议的默认产品决策（待确认）

1. **默认模式**：文档 > 12 页默认“关键页优先”；≤ 12 页直接全量；保留“全量 OCR”按钮与兼容 API。
2. **默认预算**：标准模式 `max(6, min(ceil(8% * N), 24))`，必选页不占预算；用户可切快速/标准/深度。
3. **自动补扫**：默认开启，单次查询最多补扫 8 页；未扫描页永远显示明确提示与“继续扫描”入口。
4. **语义检索**：Phase 3 可选，默认关闭；先验证基准收益再决定是否开。

---

## 14. 参考来源

1. Microsoft Learn. *Document layout analysis – Azure AI Document Intelligence (v4.0)*. https://learn.microsoft.com/en-us/azure/ai-services/document-intelligence/prebuilt/layout?view=doc-intel-4.0.0
2. Microsoft Learn. *Contract data extraction – Azure AI Document Intelligence (v4.0)*. https://learn.microsoft.com/en-us/azure/ai-services/document-intelligence/prebuilt/contract?view=doc-intel-4.0.0
3. AWS Documentation. *Analyzing lending documents – Amazon Textract*. https://docs.aws.amazon.com/textract/latest/dg/lending-document-classification-extraction.html
4. AWS Documentation. *Analyzing documents – Amazon Textract*. https://docs.aws.amazon.com/textract/latest/dg/how-it-works-analyzing.html
5. PaddlePaddle. *PaddleOCR 3.0 Technical Report* (arXiv:2507.05595). https://arxiv.org/html/2507.05595v1
6. PaddlePaddle. *PP-StructureV3 Pipeline Usage Tutorial*. http://www.paddleocr.ai/main/en/version3.x/pipeline_usage/PP-StructureV3.html
7. Docling Project. *Model Catalog*. https://docling-project.github.io/docling/usage/model_catalog/
8. RAGFlow. *Dataset Configuration*. https://ragflow.io/docs/dataset_configuration
9. Faysse et al. *ColPali: Efficient Document Retrieval with Vision Language Models* (ICLR 2025, arXiv:2407.01449). https://arxiv.org/abs/2407.01449
10. *Pre-Inference Routing for Cost-Efficient Document Field Extraction* (arXiv:2608.06607). https://arxiv.org/html/2608.06607v1
11. *Routing Before Inference: Perceived Structural Complexity Does Not Predict Extraction Loss* (arXiv:2612.14284). https://arxiv.org/html/2612.14284v1

---

## 15. 实施前检查清单

- [ ] 已用 Phase 0 实测当前整本 OCR 的页耗时与总耗时基线
- [ ] 已确认 pdfium 按页文本/字符框与书签读取 API 可用且不破坏单渲染线程
- [ ] 已建立中文合同基准集与标注规范
- [ ] 已确认 SQLite v7 迁移顺序与旧索引回填策略
- [ ] 已确认 `pdf_type` 不再作为 OCR 分流依据，改为页级 `text_source`
- [ ] 已确认跳过/失败/待复核状态与 UI 文案
- [ ] 已确认不默认启用 Sauvola、不回到 `pdf-extract` 整本路径
- [ ] 已确认 Phase 1 可独立交付，无需等待嵌入模型或大 VLM
