// ExecutorAdapter（Claude Code 内部后端）真实任务冒烟
//
// 运行：
//   cargo run -p agent-team --example executor_claude_smoke
//
// 依赖：http://127.0.0.1:18080 已加载本地 Qwen4；claude CLI 在 PATH 中。

use agent_team::{ExecutorAdapter, ExecutorKind, ExecutorRequest};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("aw_executor_claude_smoke");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("main.py"),
        "# BUG: answer() returns the wrong value; do not change this comment\ndef answer():\n    return 41\n\nif __name__ == \"__main__\":\n    print(answer())\n",
    )?;

    let mut req = ExecutorRequest::new(
        ExecutorKind::ClaudeCode,
        "读取 main.py，把 answer() 改为返回 42，删掉过时的 BUG 注释，运行 python main.py 验证输出 42",
        dir.clone(),
    );
    if let Ok(url) = std::env::var("STRATA_BASE_URL") {
        req.base_url = url;
    }
    if let Ok(model) = std::env::var("STRATA_MODEL") {
        req.model = model;
    }

    let result = ExecutorAdapter::run(req).await?;
    println!("kind={} exit_code={:?} elapsed_ms={}", result.kind, result.exit_code, result.elapsed_ms);
    println!("output={}", result.output.chars().take(1200).collect::<String>());
    println!("main.py=\n{}", std::fs::read_to_string(dir.join("main.py"))?);
    Ok(())
}
