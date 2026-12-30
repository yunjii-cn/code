// 桌面端 SQLite ↔ 独立 ACP 会话双向桥接演示（配合 tests/session_bridge_e2e.py）
//
// 运行：cargo run -p agent-team --example session_bridge_demo -- <root>
// 输出单行 JSON：导入/导出的会话 ID 及写回后的历史长度。

use agent_team::{
    export_messages_to_acp, import_acp_session, AcpSessionRecord, AcpSessionStore, BridgeMessage,
    SessionStore,
};
use timeflow_ai::LlmMessage;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&root)?;
    let acp_dir = AcpSessionStore::default_dir(&root);
    let db_path = SessionStore::default_db_path(&root);
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let acp_store = AcpSessionStore::open(&acp_dir)?;
    let sqlite = SessionStore::open(&db_path)?;

    // 1) 模拟外部客户端 dyt 创建的 ACP 会话
    let source = AcpSessionRecord::new(
        "sess_ext_bridge_e2e".to_string(),
        root.clone(),
        "dyt".to_string(),
    );
    let mut source = source;
    source.history.push(LlmMessage::user("记住标记 AW-BRIDGE-7749"));
    source.history.push(LlmMessage::assistant_tool_calls(
        Vec::new(),
        "已记住 AW-BRIDGE-7749",
    ));
    acp_store.save(&source)?;

    // 2) ACP → 桌面：SQLite + 派生 aw-desktop 会话
    let imported = import_acp_session(&acp_dir, &sqlite, "sess_ext_bridge_e2e", &root, "aw-desktop")?;

    // 3) 桌面 → ACP：把桌面端聊天导出给 dyt 客户端
    let exported = export_messages_to_acp(
        &acp_dir,
        &[
            BridgeMessage { role: "user".into(), content: "桌面端问题 AW-DESK-7749".into() },
            BridgeMessage { role: "assistant".into(), content: "桌面端答复".into() },
        ],
        &root,
        "dyt",
        None,
    )?;

    // 4) 重复导入幂等验证（P10d）
    let reimported = import_acp_session(&acp_dir, &sqlite, "sess_ext_bridge_e2e", &root, "aw-desktop")?;

    println!(
        "{}",
        serde_json::json!({
            "sourceSessionId": source.session_id,
            "sourceOwner": source.owner,
            "importedSqliteId": imported.session_id,
            "linkedAcpSessionId": imported.linked_acp_session_id,
            "importedHistoryLen": imported.messages.len(),
            "exportedAcpSessionId": exported.session_id,
            "exportedOwner": exported.owner,
            "exportedHistoryLen": exported.history.len(),
            "reimportDeduplicated": reimported.deduplicated,
            "reimportSameSqliteId": reimported.session_id == imported.session_id,
            "sqliteSessionCount": sqlite.session_count()?,
        })
    );
    Ok(())
}
