# TODO

> 跨会话交接入口。每次整体重写，只反映当前待办，不累加历史。

## 当前状态（2027-01-02）

### 本轮：目录删除改造（非空确认 + 进入 Windows 系统回收站）

- 已完成（本地工作区）：
  - 后端 `src-tauri/src/commands/folder.rs`：新增 `get_folder_delete_info` 预览；`delete_folder(id, confirmed)` 递归删除子树，非空目录后端兜底确认；物理目录及目录外 PDF 移入系统回收站（新增 `src-tauri/src/services/recycle_bin.rs`，`SHFileOperationW` + 本地固定磁盘校验）；单事务清理 PDF 关联表、搜索索引、缩略图。
  - 前端 `src/lib/api/index.ts`、`src/lib/components/FolderTree.svelte`：空目录直接删除；有文件/多级子目录时弹确认框（显示文件数、子文件夹数、最大层数）；删除后刷新 folders/pdfList 并清理选中、搜索、预览缓存。
  - 方案 `docs/optimization/folder-delete-recycle-bin.md`；过程记录 `Output/目录删除回收站/progress.md`；备份 `Output/目录删除回收站/backup/`。
- 已验证：`npx tsc --noEmit`、`npm run build` 通过（仅既有 WatermarkApp a11y 警告）；清理 SQL 已用 Python sqlite3 对照 `schema.rs` 验证；GitHub Actions CI run `53251167617`（commit `00a34dc`）全绿（`cargo test --lib` 含新增 6 个单测通过 + release exe 构建成功）。
- 已安装：新 exe 已替换到 `D:\Program Files\Pdf-manager`（SHA256 `5C3B17A77F0549044D909675778B9593289CAF03BEE1AE31E33BCAFEB6DF5F35`，版本 1.2.0，已启动 PID 19960）；旧文件备份在 `Output/目录删除回收站/backup/install-20270102-before-replace/`，安装元数据 `Output/目录删除回收站/install-meta.json`。

## 待办

- [ ] 目录删除改造实机验收：安装新版后验证空目录直删、非空确认文案（文件数/子目录数/层数）、确认后目录进入 Windows 回收站、取消不删除、文件被占用时失败且数据库记录保留。
- [ ] 水印实机验收（新版 PID 9676）：用 1 份带 `/Prev` 的增量 PDF 验证不再报 `Invalid file trailer` 且水印被删除、原页正文保留；确认 Artifact 水印卡片直接显示中文文字内容（含第 185 号 GBK 文件）；确认「忽略此 PDF」后重扫不再出现、重启保持、已忽略弹窗可恢复。
- [ ] 旧已忽略记录兼容：历史版本按十六进制/图层名生成的候选 ID 与修复后新 ID 不一致，旧候选可能重新出现一次（label 变为实际文字），确认可接受或后续做迁移清理。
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

- 目录删除改造：改动文件备份在 `Output/目录删除回收站/backup/`；后端 `src-tauri/src/services/recycle_bin.rs`（新增）、`commands/folder.rs`（预览/递归删除/事务清理/6 个单测）、`lib.rs`（注册命令）；前端 `src/lib/api/index.ts`、`src/lib/components/FolderTree.svelte`；方案 `docs/optimization/folder-delete-recycle-bin.md`。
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
