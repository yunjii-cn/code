// 上下文预算与 OpenAI 兼容协议历史治理（P10a）
//
// 背景：本地 Qwen4-35B-A3B 运行在 32K 上下文窗口，AgentLoop 每轮会把
// assistant.tool_calls 与 tool 结果不断累积进 messages；桌面端导入的 ACP 历史
// 也可能携带跨客户端的脏序列（孤立 tool 消息、缺失 tool_call_id、重复 system）。
// 若不做治理，几轮工具调用后即触发 400 context length exceeded 或协议错误。
//
// 本模块提供两层保护：
//   1. sanitize_history：保证 tool_calls ↔ tool 严格配对、角色合法、无重复 system；
//   2. fit_history：按「用户轮次」为最小裁剪单元、按字符预算保留最近历史；
//      当最近一轮本身超预算时，仅压缩 tool 输出与长文本，绝不切断工具配对。

use timeflow_ai::LlmMessage;

/// 默认历史预算（字符数）。中文/代码在 32K token 窗口下约 1.5~2 字符/token，
/// 24K 字符为保守值；可通过 `AW_MAX_HISTORY_CHARS` 覆盖，0 表示不裁剪。
pub const DEFAULT_MAX_HISTORY_CHARS: usize = 24_000;

/// 估算一条消息在提示词中的字符占用
pub fn message_chars(msg: &LlmMessage) -> usize {
    let mut n = msg.role.len() + msg.content.chars().count();
    if let Some(id) = &msg.tool_call_id {
        n += id.len();
    }
    if let Some(calls) = &msg.tool_calls {
        for call in calls {
            n += call.id.len() + call.name.len() + call.arguments.len();
        }
    }
    n
}

/// 估算整段历史的字符占用
pub fn history_chars(history: &[LlmMessage]) -> usize {
    history.iter().map(message_chars).sum()
}

/// 校验并修复历史消息序列，满足 OpenAI 兼容端点的工具调用协议约束。
///
/// 规则：
/// - 丢弃历史中的 `system`（当前 system_prompt 已单独注入，避免角色冲突）与未知角色；
/// - assistant 携带 `tool_calls` 时，只保留其紧随其后、id 匹配的 `tool` 结果，
///   按调用顺序补齐缺失结果，丢弃孤立 / 重复 / 无主 `tool` 消息；
/// - 丢弃带 `tool_call_id` 但角色不是 `tool` 的非法消息；
/// - 丢弃 `tool_calls` 中存在空 id 的 assistant 消息（无法回填结果）。
pub fn sanitize_history(history: &[LlmMessage]) -> Vec<LlmMessage> {
    let mut out: Vec<LlmMessage> = Vec::with_capacity(history.len());
    let mut i = 0;
    while i < history.len() {
        let msg = &history[i];
        match msg.role.as_str() {
            "system" => {
                i += 1;
            }
            "user" => {
                out.push(msg.clone());
                i += 1;
            }
            "assistant" => {
                if msg.tool_call_id.is_some() {
                    i += 1;
                    continue;
                }
                if let Some(calls) = &msg.tool_calls {
                    if calls.is_empty() {
                        // 空 tool_calls 数组视为普通 assistant 文本（常见构造写法）
                        let mut clean = msg.clone();
                        clean.tool_calls = None;
                        out.push(clean);
                        i += 1;
                        continue;
                    }
                    if calls.iter().any(|c| c.id.is_empty()) {
                        i += 1;
                        continue;
                    }
                    // 消费紧随其后的 tool 结果（中间跳过孤立噪声）
                    let mut results: std::collections::HashMap<String, LlmMessage> =
                        std::collections::HashMap::new();
                    let mut j = i + 1;
                    while j < history.len() {
                        let next = &history[j];
                        if next.role == "tool" {
                            if let Some(id) = &next.tool_call_id {
                                results.entry(id.clone()).or_insert_with(|| next.clone());
                            }
                            j += 1;
                        } else if next.role == "system" {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    if results.is_empty() {
                        // 没有任何 tool 结果，说明这段工具调用从未完成：丢弃整组，
                        // 避免发给端点后卡在等待 tool 输出的状态。
                        i = j;
                        continue;
                    }
                    let mut clean = msg.clone();
                    clean.content = msg.content.clone();
                    out.push(clean);
                    for call in calls {
                        match results.remove(&call.id) {
                            Some(result) => out.push(result),
                            None => out.push(LlmMessage::tool_result(
                                &call.id,
                                "（工具结果缺失，已由上下文治理补齐）",
                            )),
                        }
                    }
                    i = j;
                } else {
                    out.push(msg.clone());
                    i += 1;
                }
            }
            _ => {
                // 包括孤立 tool 消息在内的非法角色一律丢弃
                i += 1;
            }
        }
    }
    out
}

/// 压缩过长文本：保留头尾，中间以省略标记替代
fn compress_text(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit || limit < 24 {
        return text.to_string();
    }
    let head = limit / 2 - 8;
    let tail = limit - head - 16;
    let head_str: String = text.chars().take(head).collect();
    let tail_str: String = text.chars().skip(count - tail).collect();
    format!("{head_str}…[省略 {} 字符]…{tail_str}", count - limit)
}

/// 按字符预算裁剪历史；返回 (裁剪后历史, 是否发生过裁剪)。
///
/// `max_chars == 0` 表示关闭预算裁剪，仅做协议净化。
/// 按 `user` 消息切分轮次，从最新轮往旧轮累加；最近一轮本身超预算时压缩其
/// `tool` 输出与过长文本，始终保留首条 `user` 与完整的 tool_calls ↔ tool 配对。
pub fn fit_history(history: &[LlmMessage], max_chars: usize) -> (Vec<LlmMessage>, bool) {
    let clean = sanitize_history(history);
    let sanitized_len = clean.len();
    if max_chars == 0 {
        return (clean, false);
    }

    // 按 user 边界分组（sanitize 后首条即 user，除非历史为空）
    let mut groups: Vec<Vec<LlmMessage>> = Vec::new();
    for msg in clean {
        if msg.role == "user" || groups.is_empty() {
            groups.push(vec![msg]);
        } else {
            groups.last_mut().unwrap().push(msg);
        }
    }
    if groups.is_empty() {
        return (groups.into_iter().flatten().collect(), false);
    }

    let mut kept: Vec<Vec<LlmMessage>> = Vec::new();
    let mut used = 0usize;
    for group in groups.into_iter().rev() {
        let size = group.iter().map(message_chars).sum::<usize>();
        if used + size <= max_chars || kept.is_empty() {
            used += size;
            kept.push(group);
        } else {
            break;
        }
    }
    kept.reverse();

    let mut result: Vec<LlmMessage> = kept.into_iter().flatten().collect();
    let mut trimmed = result.len() < sanitized_len;
    let mut total = history_chars(&result);
    if total > max_chars {
        // 仅压缩 tool 输出，保持 tool_calls 与 tool_call_id 完全不变
        let excess = total - max_chars;
        let mut tool_chars = 0usize;
        for msg in &result {
            if msg.role == "tool" {
                tool_chars += msg.content.chars().count();
            }
        }
        if tool_chars > 0 {
            let tool_count = result.iter().filter(|m| m.role == "tool").count();
            let target_tool_total = tool_chars.saturating_sub(excess).max(tool_count * 32);
            let ratio = target_tool_total as f64 / tool_chars as f64;
            for msg in &mut result {
                if msg.role == "tool" {
                    let limit = ((msg.content.chars().count() as f64 * ratio) as usize).max(32);
                    msg.content = compress_text(&msg.content, limit);
                }
            }
            trimmed = true;
            total = history_chars(&result);
        }
        // 仍超预算时压缩最旧轮次的普通文本（保留最新轮次完整可读）
        if total > max_chars {
            for msg in &mut result {
                if total <= max_chars {
                    break;
                }
                if matches!(msg.role.as_str(), "user" | "assistant")
                    && msg.content.chars().count() > 200
                {
                    let old = msg.content.chars().count();
                    msg.content = compress_text(&msg.content, 200);
                    total = total.saturating_sub(old.saturating_sub(200));
                    trimmed = true;
                }
            }
        }
    }
    (result, trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use timeflow_ai::ToolCall;

    fn tool_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: "{}".to_string(),
        }
    }

    fn assistant(text: &str) -> LlmMessage {
        LlmMessage {
            role: "assistant".to_string(),
            content: text.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn sanitize_drops_orphan_tools_and_fills_missing_results() {
        let history = vec![
            LlmMessage::system("sys"),
            LlmMessage::tool_result("orphan", "noise"),
            LlmMessage::user("q1"),
            LlmMessage::assistant_tool_calls(
                vec![tool_call("c1", "file/read"), tool_call("c2", "file/list")],
                "",
            ),
            LlmMessage::tool_result("c1", "ok1"),
            LlmMessage::tool_result("c1", "dup"),
            LlmMessage::tool_result("stray", "x"),
            LlmMessage::user("q2"),
        ];
        let clean = sanitize_history(&history);
        assert_eq!(clean.len(), 5);
        assert_eq!(clean[0].role, "user");
        assert_eq!(clean[1].tool_calls.as_ref().unwrap().len(), 2);
        assert_eq!(clean[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(clean[2].content, "ok1");
        assert_eq!(clean[3].tool_call_id.as_deref(), Some("c2"));
        assert!(clean[3].content.contains("缺失"));
        assert_eq!(clean[4].content, "q2");
    }

    #[test]
    fn sanitize_drops_incomplete_tool_call_group() {
        let history = vec![
            LlmMessage::user("q1"),
            LlmMessage::assistant_tool_calls(vec![tool_call("c1", "file/read")], ""),
            LlmMessage::user("q2"),
        ];
        let clean = sanitize_history(&history);
        assert_eq!(clean.len(), 2);
        assert_eq!(clean[0].content, "q1");
        assert_eq!(clean[1].content, "q2");
    }

    #[test]
    fn fit_keeps_latest_rounds_and_tool_pairs() {
        let mut history = Vec::new();
        for i in 0..8 {
            history.push(LlmMessage::user(format!("问题{i}：{}", "甲".repeat(100))));
            history.push(assistant(&format!("答复{i}")));
        }
        let (fitted, trimmed) = fit_history(&history, 500);
        assert!(trimmed);
        assert!(history_chars(&fitted) <= 500 + 100);
        assert!(fitted[0].role == "user");
        assert!(fitted.iter().any(|m| m.content.contains("问题7")));
    }

    #[test]
    fn fit_compresses_oversized_tool_output_without_breaking_pair() {
        let history = vec![
            LlmMessage::user("读文件"),
            LlmMessage::assistant_tool_calls(vec![tool_call("c1", "file/read")], ""),
            LlmMessage::tool_result("c1", &"长输出内容".repeat(2000)),
        ];
        let (fitted, trimmed) = fit_history(&history, 600);
        assert!(trimmed);
        assert_eq!(fitted.len(), 3);
        assert_eq!(fitted[1].tool_calls.as_ref().unwrap()[0].id, "c1");
        assert_eq!(fitted[2].tool_call_id.as_deref(), Some("c1"));
        assert!(fitted[2].content.contains("省略"));
        assert!(history_chars(&fitted) <= 600 + 100);
    }
}
