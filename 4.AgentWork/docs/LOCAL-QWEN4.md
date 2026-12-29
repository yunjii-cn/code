# 接入本地 Qwen4（Strata-T8）验证记录

> 目的：让 AgentWork（AW）使用本地 Qwen4-35B-A3B（Strata-T8，OpenAI 兼容端点 `http://127.0.0.1:18080/v1`）。
> 本文记录 2026-12-28 的一条真实联调结论：**两条既有调用链都能用本地模型跑通单轮任务，但 AW 仍不具备自主执行（工具调用/流式/自动落盘）能力。**

## 1. 前置：拉起本地模型服务

本地模型不常驻，由云集启动器网关按需拉起（RTX 3090 24GB 单卡，运行前先让 ComfyUI 让出显存）：

```bash
# 1) 启动器网关（无壳常驻，默认 127.0.0.1:18789）
yunjii-launcher-cli.exe gateway

# 2) 拉起 strata-t8 实例（约 16–36s 后 /health 返回 200）
curl -s -X POST http://127.0.0.1:18789/invoke \
  -H "Content-Type: application/json" \
  -d '{"capability":"launcher.instance.start","payload":{"id":"strata-t8"}}'

curl -s http://127.0.0.1:18080/health
# {"status":"ok","model":"qwen4-35b-a3b-ud-q4_k_xl","family":"qwen4","images":true,"loaded":true,"max_context":32768,...}
```

实例相关事实（与 `yunjii_launcher_core/examples/strata-t8.instance.toml` 一致）：
- 端口 `18080`，健康检查 `GET /health`，空闲 1800s 自动退出释放显存。
- 服务端开启 MTP 草稿（`qwen4_mtp: on`），3090 实测纯解码 80.8 → 131.2 tok/s（+62%），上下文 32768。
- 当前未启用 API Key（`/health` 里 `"api_key": false`），`api_key` 填任意占位串即可。

## 2. 链路 A：`ai_config`（ChatPanel / AI 命令 / brain-api）

配置文件：`%APPDATA%/ai.yunji.agentwork/settings.json`，写入 `ai_config`：

```json
{
  "repo_path": "C:\\Users\\Administrator\\AppData\\Local\\ai.yunji.agentwork\\data\\workspace",
  "ai_config": {
    "provider": "open_ai",
    "base_url": "http://127.0.0.1:18080/v1",
    "api_key": "local-strata",
    "model": "qwen4-35b-a3b-ud-q4_k_xl",
    "timeout": 180,
    "max_tokens": 2048,
    "temperature": 0.3,
    "routing_hint": "code"
  }
}
```

**坑位（实测踩到）**
- `provider` 必须写 `open_ai`：`LlmProvider::OpenAi` 带 `#[serde(rename_all = "snake_case")]`，`serde_json` 反序列化只认 `open_ai`；写成 `openai` 会让 `AiConfig` 反序列化失败，而 brain-api 的 `load_settings_config().ok()` 把错误吞掉，表现为 `engine_ready:false` + “未找到 AI 配置”。
- `timeout` 单位是秒（`duration_secs` 模块），不是毫秒也不是字符串。
- `max_tokens` 默认值只有 256/512 会截断代码输出：同一道「线程安全 LRU 缓存」题，512 时输出 1718 字符截在中途（20.95s），2048 时输出 2477 字符完整结束（36.29s）。建议 ≥2048。
- 桌面端启动时读取一次 `ai_config`（`config_store::load`），改完 settings.json 需重启 AW 或重开 brain-api。

**brain-api 验证**（默认端口 17871，读同一份 `ai_config`）：

```bash
aw-brain-api.exe
curl -s http://127.0.0.1:17871/health
# {"engine_ready":true,"model":"qwen4-35b-a3b-ud-q4_k_xl","provider":"openai","status":"ok",...}

curl -s -X POST http://127.0.0.1:17871/api/tasks -H "Content-Type: application/json" \
  -d '{"prompt":"用 Python 写一个判断字符串是否为回文的函数，并补一句说明。","system":"你是简洁的中文编程助手。"}'
# {"status":"queued","task_id":"..."} → GET /api/tasks/<id>
```

实测（2026-12-28，MTP on）：
| 任务 | max_tokens | 耗时 | 输出 | 结果 |
|---|---:|---:|---:|---|
| 回文函数（中文） | 512 | 6.25s | 完整代码 + 说明 | done，无错 |
| 线程安全 LRU 缓存 + 测试 | 512 | 20.95s | 1718 字符（被截断） | done，但不完整 |
| 线程安全 LRU 缓存 + 测试 | 2048 | 36.29s | 2477 字符（完整） | done，无错 |

## 3. 链路 B：Team 页「执行任务」（`ModelRouter`，不读 `ai_config`）

`execute_team_task(role_id, task, work_mode)` → `AgentWorker::execute` → `ModelRouter::create_caller(role)`。
这里**不走** `state.ai_config`，而是从 `state.team.router`（`builtin_router()` + 运行时 `register_model`）按 `role.model` 查找模型：

- 内置模板角色绑定的主模型/备用模型是云端 ID（solo 模板 `fullstack` 为 `glm5.2`，备用 `qwen3.7`；fullstack 模板 orchestrator 为 `qwen3.7` 等），没有配置对应云厂商 Key 时直接调用会失败。
- Team 页/ModelService 的「注册自定义模型」会 `register_model` 到运行中的 router；**要让角色落到本地 Qwen4，注册时 `id` 必须填角色实际引用的模型 ID（如 `glm5.2`），`base_url` 填 `http://127.0.0.1:18080/v1`，`model_name` 填 `qwen4-35b-a3b-ud-q4_k_xl`**。`register` 是 HashMap 覆盖，会顶掉内置的同名云端路由。
- ⚠️ `custom_models` 目前只在注册时 `config_store::save`，启动时**没有**对应 `load`（全仓仅一处引用）→ 重启 AW 后自定义模型不保留，需要重新注册。这是待修点。
- 备用模型（`role.model_fallback`）若仍是云端 ID，主模型失败会触发对云端模型的故障转移并报云端错误，排查时看日志 `模型 xxx 调用失败`。

无 GUI 的可复现验证（等价于 `execute_team_task` 的 Rust 路径）：

```bash
# 先保证 18080 就绪
cargo run -p agent-team --example local_qwen_smoke -- "用一句话说明：Rust 中 String 与 &str 的区别。"
```

示例位置：`platformkit/crates/agent-team/examples/local_qwen_smoke.rs`（solo 模板 fullstack 角色，用 `ModelConfig::openai("glm5.2", "http://127.0.0.1:18080/v1", "local-strata", "qwen4-35b-a3b-ud-q4_k_xl")` 覆盖内置同名路由）。
实测：`Worker 实际模型: glm5.2`（指向本地），`耗时: 5.14s`，正常返回中文对比表格 + 示例代码。

## 4. 仍未打通的部分（不要在评估里高估）

| 能力 | 现状 | 说明 |
|---|---|---|
| 单轮文本生成（Chat / brain-api / Team worker） | ✅ 已通 | 上面两条链路实测 |
| 流式输出 | ✅ 2026-12-29 已通 | `LlmEngine::chat_stream_with_tools` 解析 SSE，`AgentLoop` 推真实 `agent_stream` 事件；`stream_task_progress` 仍模拟 |
| 工具调用 / 自主执行 | ✅ 2026-12-29 已通 | `AgentLoop` 接 `LlmEngine` tools + `ToolRegistry`，`StreamEvent` 与 `SessionStore` 落盘；实测本地 Qwen4 调用 `file/read` 1334ms 通过。详见 `docs/EXECUTION-LAYER.md` |
| 项目开发执行后端 | ✅ 2026-12-29 已通 | `ExecutorAdapter` 封装 Claude Code / OpenCode / Codex 作为 AW 内部后端（非派给其他协调者），Claude 实测 7393ms 改文件并验证通过 |
| 上下文长度 | ⚠️ 32768 | 编码 Agent 类客户端（OpenCode/Claude Code）系统提示词会占 7–15K；Claude 需 `CLAUDE_CODE_SIMPLE=1` |
| 与 ComfyUI 共存 | ⚠️ | 单卡 24GB，跑模型前需停 ComfyUI 或走 GPU 令牌交接 |

结论更新（2026-12-29）：AW 已具备 L2 自主执行层与内部 CLI 执行后端，通用对话与项目开发均可走真实链路；DAG 自动派发仍是下一阶段工作。详见 `docs/EXECUTION-LAYER.md`。

## 5. 回退

- 原配置备份：`%APPDATA%/ai.yunji.agentwork/settings.json.bak-20261228`（仅 `repo_path`）。
- 停止本地模型：`curl -s -X POST http://127.0.0.1:18789/invoke -H "Content-Type: application/json" -d '{"capability":"launcher.instance.stop","payload":{"id":"<实例id>"}}'`，或直接等 1800s 空闲自动退出。
