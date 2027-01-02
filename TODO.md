# TODO

> 跨会话交接入口。每次整体重写，只反映当前待办，不累加历史。

## 当前状态（2027-01-02）

水印入口与交互改造已完成：移除原生「工具」菜单栏；主界面顶部「✓ 模型已就绪」右侧新增「水印处理」按钮（调用 `open_watermark_window` 打开/聚焦独立窗口）；水印窗口新增右侧 PDF 预览面板（复用 `render_pdf_page`，支持翻页、水印页跳转、点击放大）与候选「忽略」功能（`ignored_watermarks` 表 + `ignore_watermark` / `unignore_watermark` / `list_ignored_watermarks`，`detect_watermarks` 自动过滤，摘要栏「已忽略 N」可恢复）。方案见 `docs/optimization/watermark-entry-preview-ignore.md`；`npx tsc --noEmit` 与 `npm run build` 已通过。本机无 Rust/MSVC 工具链，后端待 CI `cargo test --lib` + release 构建与实机验收。

历史已验收：搜索列表过滤与批量管理（2027-01-01 12 步桌面回归通过）；性能基线 M1–M10 已记录（M4/M5/M8/M9 仍有遗留）。

## 待办

- [ ] 水印入口/预览/忽略实机验收：安装 CI 新产物，确认无菜单栏、「模型已就绪」旁入口可打开窗口、预览翻页/放大正常、忽略后重扫不再出现且重启保持、已忽略可恢复、删除 PDF 后无孤儿忽略记录。
- [ ] 水印处理后端回归：在有 Rust/MSVC 工具链的机器确认 `cargo check`、`cargo test --lib watermark` 通过；导入带文字/窗体/图片/批注水印的真实 PDF 走识别→预览→勾选→原地删除→复检流程。
- [ ] 关键页 L5/L6：正常桌面环境复测开发版窗口创建（WebView2 0x800700AA）；补齐 D1–D13 夹具与 36 条手工用例；定基准机器后测 8 项性能指标。
- [ ] 性能改造遗留项：排查 M4 扫描件首索引退化（0.70x）、M5 冷重索引偶发 Tantivy `os error 5`、M9 迁移吞吐退化、M8 应用层未达 2x。
- [ ] 复核两处嫌疑：`ink_ratio/red_ratio` 为 0 是否为视觉信号提取缺陷；`native_text::collapse_spaces` 生产逻辑改动是否符合预期。
- [ ] 旧待办：用户实测内容搜索聚合（一个 PDF 多页命中只显示一行、点击定位、列宽持久化）。
- [ ] 旧待办：用户验收「导入文件夹 / 模型下载提示 / 目录分离 / 旧模型自动复制」。
- [ ] README「数据存储」章节仍待更新：`models/`、`logs/` 固定于安装目录，不随数据目录迁移。
- [ ] GitHub Release 尚未发布新 tag/版本（当前最新 Release 仍是 v1.2.0）。
- [ ] GitHub classic PAT 缺 `workflow` scope，改 `.github/workflows/*.yml` 的提交会被拒推。
- 推送通道备注：本机 github.com:443 时常不可达，可用 `git push ssh://git@ssh.github.com:443/AchatesRay/PDF-Manager-Tauri.git main`，推完执行 `git update-ref refs/remotes/origin/main <sha>` 同步本地引用。

## 接手指引

- 水印入口/预览/忽略：改动文件备份在 `Output/水印入口预览忽略-20270102/backup/`；后端 `src-tauri/src/lib.rs`（去菜单、注册命令）、`commands/watermark.rs`（开窗 + 忽略 CRUD + 检测过滤）、`commands/pdf.rs`（删 PDF 清忽略）、`models/watermark.rs`、`db/schema.rs`（`ignored_watermarks` 表）；前端 `src/lib/api/index.ts`、`src/lib/components/PdfList.svelte`（入口按钮）、`src/lib/components/WatermarkApp.svelte`（预览与忽略）；方案 `docs/optimization/watermark-entry-preview-ignore.md`。
- 水印底层识别/删除：`src-tauri/src/services/watermark_service.rs`（9 个单测），设计 `docs/optimization/watermark-detection-removal.md`；改前备份 `Output/水印识别与删除/backup/`。
- 构建/测试命令（先注入 MSVC 与 cargo PATH）：
  - `call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"`
  - `set PATH=%USERPROFILE%\.cargo\bin;%PATH%`，`cd src-tauri`
  - `cargo check`；`cargo test --lib`；OCR 集成测试：`PDF_MANAGER_TEST_DATA_DIR=<含models目录> PDF_MANAGER_TEST_IMAGE=<图片> cargo test --lib -- --ignored ocr_model_integration_recognize`
- 前端验证：`npx tsc --noEmit`、`npm run build`。
- 本地安装记录/脚本：`Output/采购内容上线-20270101/install-meta.json`、`fetch_and_install.ps1`（安装目录 `D:\Program Files\Pdf-manager`；安装前需先退出运行中的 pdf-manager.exe，安装后核对 SHA256）。
- `PDF_MANAGER_DATA_DIR` 只隔离数据库/存储，搜索索引仍在 exe 同目录；dev 版会指向 `src-tauri/target/debug/index`（旧版本会自动备份为 `index.bak` 后重建）。
- CUA 对以管理员身份运行的 pdf-manager.exe 的输入会被 UIPI 丢弃，自动化点击不可用，需人工操作或用只读截图核对。
