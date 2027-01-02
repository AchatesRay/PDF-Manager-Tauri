# 水印删除校验失败与 Artifact 文字显示修复方案

日期：2027-01-02
状态：已实施并通过 CI（run 53243707290），已安装到本机（PID 9676）；实机交互待用户验收

## 一、问题 1：删除失败「临时文件无法重新打开（Invalid file trailer）」

### 现象
水印窗口执行删除时返回：

> 删除失败（原文件未改动）：水印删除校验失败：临时文件无法重新打开（Invalid file trailer），已放弃修改原文件

### 根因
- 真实合同 PDF 中有 47/198 份是**增量更新**文件，trailer 含 `/Prev <旧 xref 偏移>`（另有 xref 流文件带 `/DecodeParms`、`/Prev`）。
- 删除时用 `lopdf::Document::save()` 把完整文档重写到临时文件，但 `doc.trailer` 原样保留了 `/Prev`、`/XRefStm`、`/DecodeParms` 等旧文件偏移/压缩参数。
- 校验阶段 `Document::load(&tmp_path)` 读到新文件的 trailer 后，会沿旧 `/Prev` 偏移回读新文件（位置已失效），解析出的 trailer 不完整，lopdf 返回 `Error::Trailer`（Invalid file trailer）。原文件未被改动，所以校验保护生效。

### 修复
保存临时文件前清理从旧文件继承的增量/流式 xref 字段：
- `/Prev`、`/XRefStm`：旧文件偏移，重写后必须删除；
- `/Filter`、`/DecodeParms`、`/W`、`/Index`、`/Length`、`/Type`：交叉引用流字段，由 lopdf 保存时按新格式重建，避免残留 `DecodeParms` 干扰重新打开；
- `/Size` 与 `/Root`、`/Info`、`/ID` 保留，`/Size` 由 lopdf 写出时重算。
- 保存后显式 `sync_all()` 并关闭句柄，再进入页数/残留校验与原子替换。

## 二、问题 2：Artifact 水印只显示「水印标记内容（Artifact）」

### 现象
合同 PDF 的水印结构为：

```
/Artifact <</Subtype /Watermark /Type /Pagination>> BDC
q ... cm /GS0 gs /Fm0 Do Q
EMC
```

水印文字并不在页面内容流里，而是封装在 Form XObject `/Fm0` 内部；原解析只在 Artifact 块内收集页面级文字对象，取不到 Form 内文字，只能回退显示图层名「水印图层」，说明行固定为「水印标记内容（Artifact）」。

### 修复
1. 在 `EMC` 收尾生成 Artifact 候选时，除页面级文字外，同时收集该块内 `Do` 引用的 Form XObject 摘要里的文字（`FormSummary.text_objects`），按操作序号合并为水印文字；候选 ID、标签与删除后索引清理文本同步使用该文字。
2. 字体解码补充 CJK 编码支持：`/UniGB-UTF16-H`、`/UniGB-UCS2-H` 等编码名在 lopdf 中会解码失败（其内置列表未覆盖 `UniGB-UTF16-H`），改为在 `ParsedResources` 记录字体编码名，对这些编码按 UTF-16BE 直接解码；对 `/GBK-EUC-H` 等旧式 CJK 编码使用 `encoding_rs` 解码（实测 35 份 Artifact 水印中 34 份为 `UniGB-UTF16-H`、1 份为 `GBK-EUC-H`）。
3. 候选详情改为「水印文字（Artifact 图层）· 覆盖 x/y 页」；确实提取不到文字时才提示「未提取到文字（Artifact 图层，可能为图形水印）」。

## 三、新增：按整个 PDF 忽略

### 需求
除单个水印候选外，支持一键忽略整个 PDF，之后扫描直接跳过该文件、不再提醒其中任何水印。

### 实现
- 复用 `ignored_watermarks` 表，不新增表：整份 PDF 忽略写一条 `candidate_id = '__pdf__'`、`kind = 'pdf'` 的哨兵记录（`models/watermark.rs` 定义 `PDF_IGNORE_CANDIDATE_ID`）。
- 新增后端命令：
  - `ignore_watermark_pdf(pdf_id, label)`：事务内先删该 PDF 的候选忽略记录，再插入整份 PDF 哨兵记录；
  - `unignore_watermark_pdf(pdf_id)`：删除该 PDF 的全部忽略记录，恢复全部水印提醒。
- `detect_watermarks` 读取到哨兵记录时直接返回空候选（不解析文件），扫描结果不再列出该 PDF。
- `delete_pdf` 原有按 `pdf_id` 清理 `ignored_watermarks` 的逻辑自然覆盖整份 PDF 记录。
- 前端：文件卡片操作区新增「忽略此 PDF」按钮；「已忽略」弹窗显示「整个 PDF」记录，可一键恢复提醒并重新检测该 PDF。

## 四、回归测试
- 新增单测：Artifact 块内嵌 Form XObject，字体 `/UniGB-UTF16-H`，验证候选 label 为实际中文水印文字，且删除后重新识别消失。
- 新增单测：trailer 带失效 `/Prev`、`/XRefStm`、`/DecodeParms` 的文档经 `save_rewritten_pdf` 保存后能被 `Document::load` 重新打开且旧字段被清除。
- 既有水印单测全部在 CI `cargo test --lib` 中回归。

## 五、影响文件
- `src-tauri/src/services/watermark_service.rs`
- `src-tauri/src/models/watermark.rs`
- `src-tauri/src/commands/watermark.rs`
- `src-tauri/src/lib.rs`
- `src/lib/api/index.ts`
- `src/lib/components/WatermarkApp.svelte`
- `TODO.md`（验收记录）
