# TODO

> 跨会话交接入口。每次整体重写，只反映当前待办，不累加历史。

## 当前状态（2027-01-01）

搜索时 PDF 列表过滤与批量管理已实现前端改造（`src/lib/components/PdfList.svelte`，方案见 `docs/optimization/search-result-pdf-list-batch.md`）；`npx tsc --noEmit`、`npm run build` 通过；2027-01-01 已通过真实桌面 WebView2 12 步回归验收（含搜索列表过滤、预览高亮/翻页、批量移动/删除、数据目录迁移与重启）。

性能基线 M1–M10 与 12 步桌面回归已执行（报告 `Output/perf-baseline-20270101/测试执行报告-2027-01-01.md`）：12 步全过；M1–M10 未整体达 2x（M1/M6/M7/M10 达标，M2/M3/M5/M8/M9 部分达标，M4 扫描件首索引退化未达标；M5 另有一次 Tantivy `os error 5` 稳定性风险）。

水印处理（独立窗口 + 原文件原地删除）已完成实现：后端新增 `models/watermark.rs`、`services/watermark_service.rs`（含 9 个单元测试）、`commands/watermark.rs`，前端新增独立入口 `watermark.html` / `src/watermark.ts` / `src/lib/components/WatermarkApp.svelte`，菜单入口为「工具 → 水印处理」；设计文档见 `docs/optimization/watermark-detection-removal.md`。`npx tsc --noEmit`、`npm run build` 已通过（产出 `dist/watermark.html`）；本机无 Rust/MSVC 工具链，后端 `cargo check` / `cargo test --lib watermark` 与真实 PDF 验收待在有工具链机器上完成。

关键页改造（`bd59771` 拉取后）首次实测：自动化 L1–L3 修复后全绿，L5 仅完成开发版后端启动冒烟。详见 `Output/key-page-test/测试执行报告-2026-12-30.md`（过程产物不入库）。

- 修复并通过：5 个编译错误（E0308/E0382/E0597，`commands/index.rs`、`lib.rs`、`services/pdf_service.rs`、`services/page_selector.rs`、`services/toc_parser.rs`）+ 2 个失败单测（`native_text.rs` 的 `collapse_spaces` 生产逻辑修复、`memory_monitor.rs` 过时断言修正）。
- L1：`cargo test --lib` 152 通过 / 0 失败 / 1 ignored；被忽略的 OCR 模型集成测试用合成样图 + 本机 `src-tauri/target/debug/models` 单独跑通（2.85s）→ 合计 153/153。
- L2：`cargo check` 通过（21.75s，6 条警告）。L3：`tsc --noEmit` 0 错误、`npm run build` 通过（6.09s，存量 a11y 警告）。
- L4：未新增仓库内集成测试；仅用一次性探针对真实 PDF 跑 `PdfService::analyze_document`（4 页、451ms，原生文本 usable=true，但 ink/red 视觉信号均为 0）。
- L5：`npm run tauri dev` 编译完成（3m16s），应用后端初始化成功（隔离目录 `Output/key-page-test/e2e-data`、PP-OCRv5 Mobile、搜索索引 v5→v7 自动备份重建）；但窗口创建报 `WebView2 error 0x800700AA 请求的资源在使用中`，CUA 访问应用审批超时，界面与手工用例未验证。应用与 vite 已停止。
- L6：性能基线未测。

## 待办

- [x] 搜索列表过滤与批量管理：桌面环境人工验收（2027-01-01 12 步回归已覆盖文件名/内容搜索过滤、无结果/清空恢复、批量移动/删除；见 `Output/perf-baseline-20270101/regression/results-12step.json`）。
- [ ] 水印处理后端验证：在有 Rust/MSVC 工具链的机器上执行 `cargo check` 与 `cargo test --lib watermark`（9 个单测），并导入带文字/窗体/图片/批注水印的真实 PDF 走一遍独立水印窗口的识别→勾选→原地删除→复检流程。
- [ ] 关键页 L5：在正常桌面环境复测开发版窗口能否创建；若 WebView2 0x800700AA 仍现，排查占用后按测试计划走 12 步核心流程。
- [ ] 关键页 L5/L4：补齐 D1–D13 夹具（需真正纯扫描图片 PDF 或合成样张），跑完 36 条手工用例；把 L4 集成测试正式落到仓库并记录结果。
- [ ] 关键页 L6：定基准机器与可重复夹具后测 8 项性能指标（注：2027-01-01 已另外完成性能改造 M1–M10 基线与 12 步桌面回归，不等同于关键页 L6 的 8 项指标）。
- [ ] 性能改造遗留项：优先排查 M4 扫描件首索引退化（0.70x）、M5 冷重索引偶发 Tantivy `os error 5`、M9 迁移吞吐退化（543.7→372.3MB/s）、M8 应用层未达 2x。
- [ ] 复核两处嫌疑：`ink_ratio/red_ratio` 为 0 是否为视觉信号提取缺陷；`native_text::collapse_spaces` 生产逻辑改动是否符合预期（提交中已包含，待用户审阅）。
- [ ] 旧待办：用户实测内容搜索聚合（一个 PDF 多页命中只显示一行、点击定位、列宽持久化）。
- [ ] 旧待办：用户验收「导入文件夹 / 模型下载提示 / 目录分离 / 旧模型自动复制」。
- [ ] README「数据存储」章节仍待更新：`models/`、`logs/` 固定于安装目录，不随数据目录迁移。
- [ ] GitHub Release 尚未发布新 tag/版本（当前最新 Release 仍是 v1.2.0）。
- [ ] GitHub classic PAT 缺 `workflow` scope，改 `.github/workflows/*.yml` 的提交会被拒推。
- 推送通道备注：本机 github.com:443 时常不可达，可用 `git push ssh://git@ssh.github.com:443/AchatesRay/PDF-Manager-Tauri.git main`，推完执行 `git update-ref refs/remotes/origin/main <sha>` 同步本地引用。

## 接手指引

- 水印处理：改前原件备份在 `Output/水印识别与删除/backup/`（9 个文件）；后端主体 `src-tauri/src/services/watermark_service.rs`（辅助 `models/watermark.rs`、`commands/watermark.rs`，菜单/开窗在 `lib.rs`），前端入口 `watermark.html` + `src/watermark.ts` + `src/lib/components/WatermarkApp.svelte`，构建配置 `vite.config.ts` 多入口与 `capabilities/default.json` 的 `watermark` 窗口；验证前先跑 `npx tsc --noEmit` 与 `npm run build`，后端需在带工具链机器上跑 `cargo check`、`cargo test --lib watermark`。
- 搜索列表过滤与批量管理：仅改 `src/lib/components/PdfList.svelte`（原件备份 `Output/搜索列表过滤与批量管理/backup/2027-01-01-PdfList-修改前.svelte`），不改后端/数据库；验收前先跑 `npx tsc --noEmit` 与 `npm run build`。
- 上一轮修复集中在 `src-tauri/src/commands/index.rs`、`src-tauri/src/lib.rs`、`src-tauri/src/services/{memory_monitor,native_text,page_selector,pdf_service,toc_parser}.rs`；修改前原件备份在 `Output/key-page-test/backup/`。
- 构建/测试命令（先注入 MSVC 与 cargo PATH）：
  - `call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"`
  - `set PATH=%USERPROFILE%\.cargo\bin;%PATH%`，`cd src-tauri`
  - `cargo check`；`cargo test --lib`；OCR 集成测试：`PDF_MANAGER_TEST_DATA_DIR=<含models目录> PDF_MANAGER_TEST_IMAGE=<图片> cargo test --lib -- --ignored ocr_model_integration_recognize`
- `npm run build` / `npm run tauri dev` 的 vite esbuild 在当前沙箱可能报 spawn EPERM，需在非受限环境运行；`PDF_MANAGER_DATA_DIR` 只隔离数据库/存储，搜索索引仍在 exe 同目录，dev 版会指向 `src-tauri/target/debug/index`（旧版本会自动备份为 `index.bak` 后重建）。
- 日志与证据：`Output/key-page-test/logs/`（cargo-check/cargo-test/npm-build/tauri-dev/real-pdf-analysis）；L5 启动日志含 WebView2 错误原文。
- CUA 对 `pdf-manager.exe` 的应用访问审批已超时且未授予，本会话内不要再重试 Computer Use 操作该应用。
