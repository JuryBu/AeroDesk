# AeroDesk

面向 Windows 的轻量、高速、人类绝对优先的原生常驻桌面操控引擎（Rust 优先）。

- **一核双用**：单一常驻本地守护进程，既对外提供极简薄 MCP 接口（服务名 `aero-desk`，供 Antigravity / Codex / Claude Code 共享），也作为「AI 虚拟助手（冬）」活体大脑（`winter-kernel`）的唯一桌面操控执行器。
- **当前状态（2026-12-16 · Phase 1A 实机通关，Phase 1B 纯后台推进中）**：
  - **已实现并实机通过（Phase 1A）**：单一原生 Rust 二进制 `aerodesk.exe`（`daemon` / `mcp` / `uia-worker` / `shutdown`），同会话受限命名管道 + 全机互斥锁 + 持久化幂等台账 + 极薄 4 工具 stdio MCP 桥（`desktop_status` / `desktop_observe` / `desktop_act_batch` / `desktop_control`）+ DXGI 抓帧 + 无窗 MTA UIA3 + 逐字读回背压与 Yogo 淡粉无自污染边缘荧光（`WDA_EXCLUDEFROMCAPTURE`）；84/84 自动化测试与记事本写读回、两类断线零重打、真人物理晃鼠 310→310 零余字秒停（单次观测 ~55 ms 熄灯）及四维清场全部通过。
  - **尚未实现 / 保持冻结**：Phase 1B（`desktop_windows` / `desktop_zoom` / `desktop_launch_app` / 扩展动作与零额外弹窗授权范围）正在纯后台开发中；未实现的 `desktop_skill` 绝不挂空工具；尚未接入 `winter-kernel`、尚未注册宿主 MCP、旧插件目录保持原地只读冻结。

## 新对话阅读顺序（无需翻阅历史旧对话）

1. [AGENTS.md](AGENTS.md) — 核心工程铁律、反安全瘾红线、写窗与协作规范。
2. [docs/04-首棒开工与验收指南.md](docs/04-首棒开工与验收指南.md) — **先看这一页**：当前未实现清单、第一棒唯一主线、判断做错的反例与实测性能账。
3. [docs/01-项目宪法与主人要求.md](docs/01-项目宪法与主人要求.md) — 主人原始目标、全部有效指导、具象反例与已废弃旧设计黑名单。
4. [docs/02-架构拓扑与故障恢复.md](docs/02-架构拓扑与故障恢复.md) — 运行拓扑、本机 Win10 19045 系统边界、模块拆分与故障恢复规则。
5. [docs/03-协议契约与冬大脑联动.md](docs/03-协议契约与冬大脑联动.md) — 8 工具精简契约、Named Pipe/stdio 边界、冬与 MCP 同题三幕样例及冬旧写口退场清单。
6. [docs/05-旧仓抽髓与历史索引.md](docs/05-旧仓抽髓与历史索引.md) — **按需查表（非首棒必读）**：旧仓底层代码精确行号、踩坑录与历史追溯索引。

## 核心目录约定（首棒开工后创建）

- `crates/` — Rust Workspace（按模块拆分，同份二进制 `aerodesk.exe` 分角色运行 `daemon` / `mcp` / `uia-worker` / `shutdown`）。
- `docs/` — 唯一架构与协议文档真源（保持精简中文，拒绝时间戳快照副本）。
- `tests/` — 聚焦真实桌面与隔离窗验证，严禁把海量截图、运行日志提交进 Git。
