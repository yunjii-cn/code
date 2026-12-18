# HTTP 传输（`--http`）

`aw-mcp-bridge` 原本只有 stdio：只能被父进程（Tauri 桌面端）用管道拉起。
这导致一个长期问题 —— **服务端（MH / 云集可能空间）是独立守护进程，没有父进程关系可挂，
于是它永远看不见这个桥**：工具面再全也等于不存在。

`--http` 补的就是这一层。协议语义一行没动：请求体原样交给 `Server::handle_line`，
返回值原样回包。**stdio 与 HTTP 走同一个 `Server`，不存在两套行为。**

---

## 用法

```bash
# 显式地址
aw-mcp-bridge.exe --http 127.0.0.1:18800

# 等号写法
aw-mcp-bridge.exe --http=127.0.0.1:18800

# 环境变量（桌面端不方便传参时）
set AW_MCP_HTTP=127.0.0.1:18800
aw-mcp-bridge.exe

# 裸端口：自动补 loopback 前缀 → 127.0.0.1:18800
aw-mcp-bridge.exe --http 18800

# 显式回到 stdio（优先级最高，防止桌面端被环境变量意外改道）
aw-mcp-bridge.exe --stdio
```

默认端口 **18800**（`http::DEFAULT_HTTP_ADDR`）。

---

## 端点

| 方法 | 路径 | 行为 |
|---|---|---|
| `POST` | `/mcp` | 单条 JSON-RPC 2.0。有响应 → `200` + `application/json`；通知（无 id）→ `202` |
| `POST` | `/` | 同上（方便把 base URL 直接填成 `http://host:port`） |
| `GET` | `/health` | 静态探针，不碰 `Server`：`{"ok":true,"server":"aw-mcp-bridge","transport":"http"}` |
| `GET` | `/mcp` | `405` —— 不支持服务端发起的 SSE 流，明确拒绝而不是假装支持 |
| `OPTIONS` | 任意 | `204` |

工具面与 stdio 完全一致（`tools/list` 返回同样 9 个）：
`health` / `status` / `capabilities` / `task.execute` / `task.cancel` /
`receipt.get` / `runs.list` / `runs.inflight` / `runs.prune`。

---

## 设计取舍

**为什么手写 HTTP 而不上 axum / hyper / tokio？**
这个 crate 现有依赖只有 `serde_json` / `sha2` / `hex` / `chrono`。
为一条 loopback 调用面拉进整个异步栈，代价是编译时间、二进制体积和桌面端冷启动，
收益是零 —— 调用方数量是个位数。用 `std::net` 每连接一线程就够了。

**为什么不做鉴权？**
只绑 loopback。跨网必须由调用方（MH）侧做 Bearer + 反代兜底，
桥本身不假装自己能做这件事。

---

## 限制（明确写出来，不假装支持）

- **不支持 `Transfer-Encoding: chunked`** —— 只认 `Content-Length`（MCP 客户端都是这么发的）；
- **每请求一连接**（响应带 `Connection: close`），不复用；
- **请求体上限 16 MB，请求头上限 64 KB**，超限分别回 `413` / `431`；
- **`status` 里的 `connections` 字段语义偏 stdio**：
  它按「进程内无会话概念、单连接恒为 1」写的。HTTP 模式下这个字段只表示
  「有过握手」，不要当成并发会话数看。

---

## 测试

- `http::tests::normalize_addr_accepts_shapes` —— 地址写法；
- `http::tests::http_transport_roundtrip` —— 真绑 `127.0.0.1:0`（系统分配端口），
  走完整 HTTP 报文验 `GET /health` 与 `POST /mcp tools/list`，不依赖手工 curl。

```bash
cargo test -p aw-mcp-bridge --lib
```
