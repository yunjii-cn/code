//! 最小 HTTP 传输：把同一份 JSON-RPC 单行处理（`Server::handle_line`）暴露成
//! Streamable HTTP 端点，供**服务端**（MH 等 brain）直接 POST 调用。
//!
//! 为什么需要它
//! ------------
//! AW 原本只有 stdio 传输：只能被父进程（Tauri 桌面端）拉起并管道通信。
//! 而 MH 是独立守护进程，它的能力客户端只会 `POST <endpoint>` —— 于是
//! 「AW 明明有完整 MCP 契约（2025-06-18 / contract 1.51），大脑却看不见它」。
//! 这不是能力缺失，是**传输层缺一半**。
//!
//! 本模块只补传输，协议语义一行不动：请求体原样交给 `handle_line`，
//! 返回值原样回包。stdio 与 HTTP 走的是同一个 `Server`，不存在两套行为。
//!
//! 刻意不引入依赖（无 axum / hyper / tokio）：本 crate 现有依赖只有
//! serde_json / sha2 / hex / chrono，为一条 200 行的 HTTP 面拉一个异步栈
//! 不值得，且会拖慢桌面端冷启动。用 std::net 每连接一线程即可——
//! 这是本机 loopback 的调用面，并发量级是个位数。
//!
//! 协议面（够 MCP 客户端用的最小集）：
//!   POST /mcp      请求体 = 单条 JSON-RPC 2.0；有响应回 200 JSON，通知（无响应）回 202
//!   GET  /health   存活探针（不碰 Server，纯静态）
//!   GET  /mcp      MCP 规范的 SSE 通道，本实现不支持 → 405 并说明原因
//!
//! 限制（明确写出来，不假装支持）：
//!   - 不支持 `Transfer-Encoding: chunked`（MCP 客户端均发 Content-Length）；
//!   - 每请求一连接（响应带 `Connection: close`），不复用；
//!   - 不做鉴权——只绑 loopback；跨网必须由 MH 侧 Bearer + 反代兜底。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::server::{Server, SERVER_NAME};

/// 单请求体上限：`task.execute` 的 argv/acceptance 可能很大，但仍要有闸。
const MAX_BODY: usize = 16 * 1024 * 1024;
/// 请求头上限：防畸形客户端把内存吃光。
const MAX_HEAD: usize = 64 * 1024;
/// 连接空闲读超时：loopback 调用不该长期占着线程。
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// 启动 HTTP 监听（阻塞，写死地址）。`addr` 形如 `127.0.0.1:18800`。
pub fn serve(server: Arc<Server>, addr: &str) -> std::io::Result<()> {
    serve_on(TcpListener::bind(addr)?, server)
}

/// 在已绑定好的 listener 上服务（阻塞）。
///
/// 单独暴露这一层是为了让测试能绑 `127.0.0.1:0` 拿到操作系统分配的端口，
/// 避免用例之间抢固定端口。
pub fn serve_on(listener: TcpListener, server: Arc<Server>) -> std::io::Result<()> {
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let srv = Arc::clone(&server);
                // 每连接一线程：一台机器上的调用方数量是个位数，
                // 用线程池反而要处理排队语义，不划算。
                std::thread::spawn(move || {
                    let _ = handle_conn(s, srv);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn handle_conn(stream: TcpStream, server: Arc<Server>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    // ── 请求行 ──
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(()); // 空连接（探活探测），直接关
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("/").to_string();
    let path_only = path.split('?').next().unwrap_or("/").to_string();

    // ── 请求头 ──
    let mut content_length: usize = 0;
    let mut head_bytes = line.len();
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h)?;
        if n == 0 {
            break;
        }
        head_bytes += n;
        if head_bytes > MAX_HEAD {
            return write_json(&mut writer, 431, &json!({"error": "header too large"}));
        }
        let t = h.trim_end_matches(['\r', '\n']);
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    // ── 路由 ──
    match (method.as_str(), path_only.as_str()) {
        ("GET", "/health") => write_json(
            &mut writer,
            200,
            &json!({
                "ok": true,
                "server": SERVER_NAME,
                "transport": "http",
            }),
        ),
        ("GET", "/mcp") => write_json(
            &mut writer,
            405,
            &json!({
                "error": "server-initiated SSE stream is not supported",
                "hint": "use POST /mcp with a JSON-RPC body; responses are application/json",
            }),
        ),
        ("POST", "/mcp") | ("POST", "/") => {
            if content_length == 0 {
                return write_json(
                    &mut writer,
                    400,
                    &json!({"error": "empty body", "hint": "POST a JSON-RPC 2.0 request"}),
                );
            }
            if content_length > MAX_BODY {
                return write_json(
                    &mut writer,
                    413,
                    &json!({"error": "body too large", "limit_bytes": MAX_BODY}),
                );
            }
            let mut buf = vec![0u8; content_length];
            reader.read_exact(&mut buf)?;
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(_) => {
                    return write_json(&mut writer, 400, &json!({"error": "body is not UTF-8"}))
                }
            };
            match server.handle_line(&body) {
                // 有响应的请求（initialize / tools/list / tools/call / health …）
                Some(v) => write_json(&mut writer, 200, &v),
                // 通知（无 id 的 notifications/*）：规范要求不回应，回 202 表示已收
                None => write_empty(&mut writer, 202),
            }
        }
        ("OPTIONS", _) => write_empty(&mut writer, 204),
        _ => write_json(
            &mut writer,
            404,
            &json!({
                "error": "not found",
                "routes": ["POST /mcp", "GET /health"],
            }),
        ),
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "OK",
    }
}

fn write_json(stream: &mut TcpStream, code: u16, body: &Value) -> std::io::Result<()> {
    let payload = body.to_string();
    write_raw(stream, code, "application/json; charset=utf-8", payload.as_bytes())
}

fn write_empty(stream: &mut TcpStream, code: u16) -> std::io::Result<()> {
    write_raw(stream, code, "application/json; charset=utf-8", b"")
}

fn write_raw(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        code,
        reason(code),
        ctype,
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// 把 `AW_MCP_HTTP` / `--http` 解析成监听地址。
/// 支持 `127.0.0.1:18800`、`:18800`、`18800` 三种写法；裸端口补 loopback 前缀。
pub fn normalize_addr(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return "127.0.0.1:18800".to_string();
    }
    if let Ok(n) = t.parse::<u16>() {
        return format!("127.0.0.1:{n}");
    }
    if let Some(port) = t.strip_prefix(':') {
        if let Ok(n) = port.parse::<u16>() {
            return format!("127.0.0.1:{n}");
        }
    }
    t.to_string()
}

/// 默认监听地址（未显式指定时）。
pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:18800";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_addr_accepts_shapes() {
        assert_eq!(normalize_addr(""), DEFAULT_HTTP_ADDR);
        assert_eq!(normalize_addr("18801"), "127.0.0.1:18801");
        assert_eq!(normalize_addr(":18802"), "127.0.0.1:18802");
        assert_eq!(normalize_addr("0.0.0.0:18803"), "0.0.0.0:18803");
    }

    /// 端到端：真起一个 listener（端口 0 由系统分配），走完整 HTTP 报文，
    /// 确认「HTTP 传输 + handle_line」这条新链路不是只在我本机手动 curl 通。
    #[test]
    fn http_transport_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = Arc::new(Server::new(dir.path().join("settings.json")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let _ = serve_on(listener, server);
        });

        // GET /health：纯静态探针，不碰 Server
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(s, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").expect("write");
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 200"), "health 应 200: {resp}");
        assert!(
            resp.contains("\"server\":\"aw-mcp-bridge\""),
            "health 应回 server 名: {resp}"
        );

        // POST /mcp tools/list：走 handle_line，语义与 stdio 完全一致
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let mut s2 = TcpStream::connect(("127.0.0.1", port)).expect("connect2");
        write!(
            s2,
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .expect("write2");
        let mut resp2 = String::new();
        let _ = s2.read_to_string(&mut resp2);
        assert!(resp2.starts_with("HTTP/1.1 200"), "tools/list 应 200: {resp2}");
        // 抽一个已知工具名做实证，避免「200 但 body 是错误对象」
        assert!(
            resp2.contains("task.execute"),
            "tools/list 应含 task.execute: {resp2}"
        );
    }
}
