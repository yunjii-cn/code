// aw-mcp-bridge 最小版：以 MCP 协议（stdio / JSON-RPC 2.0）暴露只读工具
// 双传输：stdio（桌面端父进程拉起）+ http（服务端 brain 直连）
pub mod http;
pub mod server;

pub use server::{auto_sweep_schedule, AutoSweepSchedule, Server};
