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
// Match whole directives or terminal envelopes only. Keep quoted examples intact.
fn assistant_text(mut text: &str) -> &str {
    static HEARTBEAT: OnceLock<Regex> = OnceLock::new();
    if let Some(title) = text
        .strip_prefix("::browser-complete{title=")
        .and_then(|v| v.strip_suffix('}'))
        && !title.contains('\n')
        && serde_json::from_str::<String>(title).is_ok()
    {
        return "";
    }
    if text.ends_with("</oai-mem-citation>")
        && let Some((body, tail)) = text.rsplit_once("<oai-mem-citation>")
        && (body.is_empty() || body.ends_with('\n'))
        && tail.trim_start().starts_with("<citation_entries>")
        && tail.contains("</citation_entries>")
    {
        text = body.trim_end();
    }
    if text.ends_with("</heartbeat>")
        && let Some((body, tail)) = text.rsplit_once("<heartbeat>")
        && (body.is_empty() || body.ends_with('\n'))
    {
        let re=HEARTBEAT.get_or_init(||Regex::new(r"(?s)^\s*<automation_id>[^<]+</automation_id>\s*<decision>(NOTIFY|DONT_NOTIFY)</decision>\s*<message>(.*?)</message>\s*</heartbeat>$").unwrap());
        if let Some(c) = re.captures(tail) {
            let body = body.trim_end();
            if &c[1] == "DONT_NOTIFY" || !body.is_empty() {
                return body;
            }
            return c.get(2).unwrap().as_str().trim();
        }
    }
    text
}

fn question_reply(text: &str) -> Option<String> {
    let raw = text
        .strip_prefix("<send_user_message_question_reply>")?
        .strip_suffix("</send_user_message_question_reply>")?;
    let items: Vec<Value> = serde_json::from_str(raw).ok()?;
    let mut lines = Vec::new();
    for item in items {
        if item.as_object()?.len() != 3 || !item["questionItemId"].is_string() {
            return None;
        }
        lines.push(format!(
            "Вопрос: {}\nОтвет: {}",
            item["question"].as_str()?,
            item["answer"].as_str()?
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn allowed_phase(p: &Value) -> bool {
    matches!(
        p.get("phase").and_then(Value::as_str),
        None | Some("commentary" | "final_answer")
    ) && matches!(
        p.get("channel").and_then(Value::as_str),
        None | Some("commentary" | "final" | "final_answer")
    )
}

fn message(v: &Value, modern: bool) -> Option<Value> {
    let p = &v["payload"];
    let (role, blocks) = match (v["type"].as_str()?, p["type"].as_str()?) {
        ("event_msg", "item_completed") if modern && p["item"]["type"] == "UserMessage" => {
            ("user", &p["item"]["content"])
        }
        ("response_item", "message") if p["role"] == "assistant" && allowed_phase(p) => {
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
    let text = if role == "assistant" {
        assistant_text(&text).to_owned()
    } else {
        question_reply(&text).unwrap_or(text)
    };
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
    pub only_progress: bool,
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
    ensure!(
        m["type"] == "session_meta" && p.get("source").is_some(),
        "invalid session header"
    );
    if !matches!(p["source"].as_str(), Some("vscode" | "cli" | "exec"))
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
        let mut found = false;
        for line in reader.by_ref().lines() {
            let line = line?;
            if line.contains("\"UserMessage\"") {
                let event: Value = serde_json::from_str(&line)?;
                if event["payload"]["item"]["type"] == "UserMessage" {
                    found = true;
                    break;
                }
            }
        }
        found
    } else {
        true
    };
    let mut end = if start == 0 { line.len() as u64 } else { start };
    reader.seek(SeekFrom::Start(end))?;
    let mut only_progress = true;
    let (mut lines, mut skipped, mut unknown) = (Vec::new(), 0, 0);
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        end += n as u64;
        let v: Value = serde_json::from_str(&line)?;
        let p = &v["payload"];
        if p["item"]["type"] == "UserMessage" && p["type"] != "item_started" {
            ensure!(
                modern && v["type"] == "event_msg" && p["type"] == "item_completed",
                "unknown user message envelope"
            );
        }
        if (p["role"] == "assistant" || (!modern && p["role"] == "user"))
            && (p["type"] == "message"
                || p.get("phase").is_some()
                || p.get("content").is_some_and(|blocks| {
                    blocks
                        .as_array()
                        .is_some_and(|a| a.iter().any(|b| b.get("text").is_some()))
                }))
            && !matches!(
                p["type"].as_str(),
                Some(
                    "function_call"
                        | "function_call_output"
                        | "custom_tool_call"
                        | "custom_tool_call_output"
                        | "reasoning"
                )
            )
        {
            ensure!(
                v["type"] == "response_item" && p["type"] == "message",
                "unknown message envelope"
            );
        }
        let blocks = if v["type"] == "response_item"
            && p["type"] == "message"
            && (p["role"] == "assistant" || (!modern && p["role"] == "user"))
        {
            Some(&p["content"])
        } else if p["type"] == "item_completed" && p["item"]["type"] == "UserMessage" {
            Some(&p["item"]["content"])
        } else {
            None
        };
        if blocks.is_some() {
            ensure!(
                v["timestamp"]
                    .as_str()
                    .is_some_and(|t| !t.trim().is_empty()),
                "message timestamp missing"
            );
        }
        if v["timestamp"].as_str().is_some_and(|t| t < since) {
            continue;
        }
        if let Some(blocks) = blocks {
            if p["role"] == "assistant" {
                for k in ["phase", "channel"] {
                    ensure!(p[k].is_null() || p[k].is_string(), "invalid message phase");
                }
                if !allowed_phase(p) {
                    ensure!(
                        ["phase", "channel"]
                            .iter()
                            .any(|k| matches!(p[*k].as_str(), Some("analysis" | "reasoning"))),
                        "unknown assistant phase"
                    );
                    skipped += 1;
                    continue;
                }
            }
            let parts = blocks.as_array().context("unrecognized message content")?;
            for part in parts {
                if matches!(
                    part["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                ) {
                    ensure!(part["text"].is_string(), "invalid text");
                } else {
                    ensure!(
                        matches!(
                            part["type"].as_str(),
                            Some(
                                "image"
                                    | "input_image"
                                    | "output_image"
                                    | "local_image"
                                    | "mention"
                                    | "skill"
                            )
                        ) && part.get("text").is_none(),
                        "unknown content block"
                    );
                }
            }
        }
        if let Some(row) = message(&v, modern) {
            only_progress &= row["role"] == "assistant" && v["payload"]["phase"] == "commentary";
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
            ) || (v["payload"]["role"] == "assistant"
                && v["payload"]["type"] == "message"
                && !allowed_phase(&v["payload"]))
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
        only_progress,
        skipped,
        unknown,
        bytes: end - start,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keep_dialogue_and_quoted_examples() {
        let marker = r#"::browser-complete{title="Checked tabs"}"#;
        assert_eq!(assistant_text(marker), "");
        let example = format!("Example\n~~~\n{marker}\n~~~");
        assert_eq!(assistant_text(&example), example);
        let v = json!({"type":"event_msg","timestamp":"t","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":marker}]}}});
        assert_eq!(message(&v, true).unwrap()["content"], marker);
        let citation =
            "<oai-mem-citation><citation_entries>internal</citation_entries></oai-mem-citation>";
        assert_eq!(assistant_text(&format!("Done\n{citation}")), "Done");
        let quoted = format!("~~~\n{citation}\n~~~");
        assert_eq!(assistant_text(&quoted), quoted);
    }

    #[test]
    fn automation_text() {
        let notify = "<heartbeat>\n<automation_id>id</automation_id>\n<decision>NOTIFY</decision>\n<message>Visible\nresult</message>\n</heartbeat>";
        let hidden = notify.replace("NOTIFY", "DONT_NOTIFY");
        assert_eq!(assistant_text(notify), "Visible\nresult");
        assert_eq!(assistant_text(&hidden), "");
        for tail in [notify, &hidden] {
            assert_eq!(
                assistant_text(&format!("Full answer\n\n{tail}")),
                "Full answer"
            );
        }
        let example = format!("~~~\n{notify}\n~~~");
        assert_eq!(assistant_text(&example), example);
    }

    #[test]
    fn keep_question_and_answer() {
        let q = r#"<send_user_message_question_reply>[{"questionItemId":"id","question":"A?","answer":"B"},{"questionItemId":"id2","question":"C?","answer":"D"}]</send_user_message_question_reply>"#;
        assert_eq!(
            question_reply(q).unwrap(),
            "Вопрос: A?\nОтвет: B\nВопрос: C?\nОтвет: D"
        );
        assert!(question_reply(&q.replace("answer", "unknown")).is_none());
    }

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
