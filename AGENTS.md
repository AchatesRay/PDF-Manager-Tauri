# AGENTS.md - PDF Manager（开发类工作区）

> 🔴 **会话启动硬门禁**：未完整读取本文件下方「全局规范」节所指的 `AGENTS-GLOBAL.md`（§1–§13）前，**不得修改、覆盖或删除任何已有文件**（含 `.qagent/MEMORY.md`、配置文件、脚本、文档）。
> 读完后再动手；首次回复注明「已读 AGENTS-GLOBAL §1–§13」。

## 全局规范（先读这个）

会话启动时，首先接受随会话注入的全局规范（本机正本：`$DSH_HOME/AGENTS.md`，
即 `C:\Users\ray\AppData\Roaming\dsh-desktop\harness\AGENTS.md`；原 QAgentWork/LeiChuanhou
路径属其他环境，本机不存在，勿尝试读取）。

全局规范承载所有工作区共同遵守的通用规则（含 Python / PowerShell 工程规范），**章节清单以正本为准，本文件不复制**。

## 本类专属规范（开发类）

- **Rust 编译验证**：改 `src-tauri` 后执行 `cargo check`（需 PATH 含 `%USERPROFILE%\.cargo\bin`；**cargo 前须先 `call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"`** 注入 link.exe/Windows SDK，否则链接失败）。
- **OCR 回归红线**：禁止默认启用二值化/Sauvola 主路径（见 `.qagent/MEMORY.md`）。
- **方案落盘**：用户要求执行优化/重构时，方案应写入 `docs/optimization/` 或 `docs/superpowers/` 后再改代码。

### 变更与交付纪律

- **改配置/清单后做结构校验**：manifest、settings、`_locales`、JSON 等改完，除语法外必须核对必填字段与层级引用（如 manifest 的 `manifest_version`/`name`/`version`）；删行前先确认目标行边界，防止带走相邻有效行
- **提交与部署**：项目已纳入 Git 且约定允许时，本地验证通过后自行 commit + push；并部署服务器
- **不自行构建发布产物**：完成后停在本地验证态汇报，等用户明确通知再构建 exe 等发布包

## 本工作区特有事实

- **项目名称**：PDF Manager
- **工作目录**：`C:\DS_Project\PDF-Manager-Tauri`
- **业务定位**：开发类 — 本地 PDF 管理 + 扫描 OCR + 中文全文搜索（Tauri 2 / Rust / Svelte 4）
- **目录结构摘要**：
  - `src-tauri/` — Rust 后端（commands / services / db / models）
  - `src/` — Svelte 前端（components / api / stores）
  - `docs/superpowers/` — 历史 OCR 计划
  - `docs/optimization/` — 现行优化方案

## 记忆文件快速完善（口令：「补充/完善记忆文件」）

当用户说「补充记忆文件」或「完善记忆文件」时，执行快速结构扫描并完成记忆文件初始化（**单轮完成，不中途询问**）：

1. **只读结构、不读内容**：扫描工作目录根目录与一级子目录（仅目录名 + 文件名清单），禁止读取文件详细内容，保持快速
2. **直接推断填充，不询问**：项目名从目录名推断，业务定位结合本工作区类别与目录结构推断，写入：
   - `AGENTS.md`「本工作区特有事实」：项目名称、工作目录、业务定位、目录结构摘要（一级目录及用途推断）
   - `.qagent/MEMORY.md`：按一行一条追加结构事实（`- <规则> @(今天日期)`），不写过程与进度
3. 替换 `AGENTS.md` 中残留的 `{{项目名}}`、`{{工作目录}}`、`{{一句话业务说明}}` 占位符
4. **一次性汇报**填充结果（填了什么、推断依据），用户可在汇报后要求修正——不在过程中间询问

## 会话启动流程（本工作区）

1. 读取随会话注入的全局规范（`$DSH_HOME/AGENTS.md`）
2. 长期记忆由系统自动注入（`.qagent/MEMORY.md`），无需手动读取；新增结论按 `- <规则> @(日期)` 追加
