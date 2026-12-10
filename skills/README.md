# SplitFlow Skills — 云端/手机端总控调度技能库

本目录存放挂载于 **手机端 Gemini App / 网页端 Gemini**（以及其他兼容 `SKILL.md` 规范的云端 Agent 客户端）的总控调度技能模板。

## 目录清单

| 技能目录 | 核心用途 |
| :--- | :--- |
| [`splitflow-orchestrator/`](splitflow-orchestrator/SKILL.md) | **「一脑双工」核心总控 Skill**：统一编排云端 `GitHub MCP` 与本机 `SplitFlow Mac MCP`，在手机端完成需求开单、`dplan` 设计冻结、异步派发 `agy -p` 隔离编码、`DAccept` 零编码额度真机探针验收与 `dclose` 合并清场。 |

---

## 如何在手机端 Gemini App 中启用

1. **连接双端 MCP 服务（网页端配置一次，手机端自动同步）**
   在桌面浏览器打开 Gemini `Settings → Connected Apps`：
   - 启用或连接 **GitHub MCP Server**；
   - 在 `Custom apps` 中添加你部署在 Mac 本机的 **SplitFlow MCP Server** 公网 HTTPS 地址（例如通过 Tailscale Funnel 暴露的 `https://<device>.<tailnet>.ts.net/mcp` 或 Cloudflare Tunnel 域名），完成单用户 OAuth 2.1 白名单授权。
2. **创建总控 Skill**
   - 将 [`splitflow-orchestrator/SKILL.md`](splitflow-orchestrator/SKILL.md) 中的内容导入或让 Gemini 使用技能创建器保存为用户级 Skill（建议命名为 `splitflow` 或 `splitflow-orchestrator`）。
3. **移动端日常使用示例**
   打开手机 Gemini App，直接用语音或短句下达指令：
   - *“用 splitflow 帮我给 DropZone 开个房间筛选的 Issue，并把 dplan 设计包写好合进去。”*
   - *“把 DropZone#18 派给家里 Mac 的 Agy 按刚合入的设计文档写代码。”*
   - *“看下刚才那个 job 跑完没？跑完了就拉真机探针做画面确认，全绿的话直接合并清场。”*
