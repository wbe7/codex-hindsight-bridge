use super::*;
use regex::Regex;
use std::{
    io::{BufRead, BufReader, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    sync::OnceLock,
};

fn clean(text: &str) -> String {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    let re=BLOCK.get_or_init(||Regex::new(r"(?s)<(?:hindsight_(?:memory|memories|bank|pages|page_refresh|knowledge|knowledge_refresh)|relevant_memories|hook_prompt|task-notification|system-reminder)\b.*?</(?:hindsight_(?:memory|memories|bank|pages|page_refresh|knowledge|knowledge_refresh)|relevant_memories|hook_prompt|task-notification|system-reminder)>").unwrap());
    re.replace_all(text, "").trim().to_string()
}
fn message(v: &Value, modern: bool) -> Option<Value> {
    let p = &v["payload"];
    let (role, blocks) = match (v["type"].as_str()?, p["type"].as_str()?) {
        ("event_msg", "item_completed") if modern && p["item"]["type"] == "UserMessage" => {
            ("user", &p["item"]["content"])
        }
        ("response_item", "message")
            if p["role"] == "assistant"
                && matches!(
                    p.get("phase").and_then(Value::as_str),
                    None | Some("commentary" | "final_answer")
                )
                && matches!(
                    p.get("channel").and_then(Value::as_str),
                    None | Some("commentary" | "final" | "final_answer")
                ) =>
        {
            ("assistant", &p["content"])
        }
        ("response_item", "message") if !modern && p["role"] == "user" => ("user", &p["content"]),
        _ => return None,
    };
    let s = blocks
        .as_array()?
        .iter()
        .filter(|b| {
            matches!(
                b["type"].as_str(),
                Some("text" | "input_text" | "output_text")
            )
        })
        .filter_map(|b| b["text"].as_str())
        .filter(|s| {
            modern
                || role != "user"
                || ![
                    "# AGENTS.md instructions",
                    "<environment_context>",
                    "<INSTRUCTIONS>",
                    "<subagent_notification>",
                    "<turn_aborted>",
                    "<recommended_plugins>",
                ]
                .iter()
                .any(|tag| s.trim_start().starts_with(tag))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = clean(&s);
    if text.is_empty() {
        return None;
    }
    Some(json!({"role":role,"timestamp":v["timestamp"].as_str()?,"content":text}))
}
pub struct Scan {
    pub id: String,
    pub meta: Value,
    pub end: u64,
    pub anchor: String,
    pub lines: Vec<Value>,
    pub skipped: u64,
    pub unknown: u64,
    pub bytes: u64,
}
fn anchor(f: &mut fs::File, end: u64) -> Result<String> {
    let n = end.min(2048);
    f.seek(SeekFrom::Start(end - n))?;
    let mut buf = vec![0; n as usize];
    f.read_exact(&mut buf)?;
    Ok(format!("{}:{}", f.metadata()?.ino(), blake3::hash(&buf)))
}
pub fn scan(path: &Path, start: u64, guard: &str, since: &str) -> Result<Option<Scan>> {
    let mut f = fs::File::open(path)?;
    if start > 0 {
        ensure!(
            anchor(&mut f, start)? == guard,
            "file identity or prefix changed"
        );
    }
    f.rewind()?;
    let mut reader = BufReader::new(f);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Ok(None);
    }
    let m: Value = serde_json::from_str(&line)?;
    let p = &m["payload"];
    if m["type"] != "session_meta"
        || !matches!(p["source"].as_str(), Some("vscode" | "cli" | "exec"))
        || p["thread_source"] == "agent_created_thread"
        || p.get("forked_from_id").is_some_and(|v| !v.is_null())
    {
        return Ok(None);
    }
    let id = p["id"].as_str().context("no session id")?.to_string();
    Uuid::parse_str(&id)?;
    ensure!(
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .ends_with(&id),
        "id mismatch"
    );
    let ts = m["timestamp"].as_str().context("missing start")?;
    let mut meta = json!({"start":ts,"source":"chat","harness":"codex","session_id":id,"ref_id":format!("conversation:{id}")});
    if let Some(b) = p["git"]["branch"].as_str() {
        meta["branch"] = json!(b);
    }
    // The current schema carries canonical UserMessage events. Only use a legacy
    // fallback on old rollouts, after checking the file for canonical events.
    let old = p["cli_version"]
        .as_str()
        .and_then(|s| s.split('.').nth(1)?.parse::<u32>().ok())
        .is_some_and(|v| v < 100);
    let modern = if old {
        reader
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|s| s.contains("\"UserMessage\""))
    } else {
        true
    };
    let mut end = if start == 0 { line.len() as u64 } else { start };
    reader.seek(SeekFrom::Start(end))?;
    let (mut lines, mut skipped, mut unknown) = (Vec::new(), 0, 0);
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        end += n as u64;
        let v: Value = serde_json::from_str(&line)?;
        if v["timestamp"].as_str().unwrap_or("") < since {
            continue;
        }
        if let Some(row) = message(&v, modern) {
            lines.push(row);
        } else {
            skipped += 1;
            if !matches!(
                v["type"].as_str(),
                Some(
                    "event_msg"
                        | "response_item"
                        | "turn_context"
                        | "compacted"
                        | "session_meta"
                        | "token_usage_record"
                        | "world_state"
                        | "inter_agent_communication_metadata"
                )
            ) || (v["payload"]["role"] == "assistant" && v["payload"]["type"] == "message")
            {
                unknown += 1
            }
        }
        if lines.len() >= 500 {
            break;
        }
    }
    Ok(Some(Scan {
        id,
        meta,
        end,
        anchor: anchor(reader.get_mut(), end)?,
        lines,
        skipped,
        unknown,
        bytes: end - start,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowlist() {
        for ty in [
            "function_call",
            "function_call_output",
            "custom_tool_call",
            "custom_tool_call_output",
            "reasoning",
            "future",
        ] {
            assert!(message(&json!({"timestamp":"t","type":"response_item","payload":{"type":ty,"role":"assistant","content":[{"type":"text","text":"BAD"}]}}),true).is_none())
        }
        for phase in [
            "commentary",
            "final_answer",
            "analysis",
            "reasoning",
            "future",
        ] {
            let v = json!({"timestamp":"t","type":"response_item","payload":{"type":"message","phase":phase,"role":"assistant","content":[{"type":"output_text","text":"OK<hindsight_memory>BAD</hindsight_memory>"}]}});
            let row = message(&v, true);
            assert_eq!(
                row.is_some(),
                matches!(phase, "commentary" | "final_answer")
            );
            if let Some(r) = row {
                assert_eq!(r["content"], "OK");
                assert_eq!(r["timestamp"], "t")
            }
        }
    }
    #[test]
    fn only_user_event() {
        for ty in [
            "CommandExecution",
            "UserMessage",
            "McpToolCall",
            "Reasoning",
            "SubAgentActivity",
        ] {
            let v = json!({"type":"event_msg","timestamp":"t","payload":{"type":"item_completed","item":{"type":ty,"content":[{"type":"text","text":"hello"}]}}});
            assert_eq!(message(&v, true).is_some(), ty == "UserMessage");
        }
    }
}
