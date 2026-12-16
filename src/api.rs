use super::*;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "macos")]
const SERVICE: &str = concat!(
    "io.github.wbe7.codex-hindsight-bridge.",
    env!("CARGO_PKG_VERSION")
);
fn file_token(c: &Value) -> Result<String> {
    let p = setting(c, "token_file")?;
    ensure!(
        fs::metadata(p)?.permissions().mode() & 0o077 == 0,
        "restrict token file permissions"
    );
    Ok(fs::read_to_string(p)?.trim().to_owned())
}
#[cfg(target_os = "macos")]
pub fn keychain(c: &Value) -> Result<()> {
    security_framework::passwords::set_generic_password(
        SERVICE,
        setting(c, "url")?,
        file_token(c)?.as_bytes(),
    )?;
    Ok(())
}
pub fn token(c: &Value) -> Result<String> {
    #[cfg(target_os = "macos")]
    if c["keychain"] == true {
        // Never stall the intake loop on a login dialog. A locked or denied
        // credential returns an error and the durable job stays queued.
        let _guard =
            security_framework::os::macos::keychain::SecKeychain::disable_user_interaction()?;
        return Ok(String::from_utf8(
            security_framework::passwords::get_generic_password(SERVICE, setting(c, "url")?)?,
        )?);
    }
    file_token(c)
}
fn failure_code(err: &anyhow::Error) -> String {
    // Never persist arbitrary error text (URLs, credentials or response bodies).
    if let Some(status) = err.downcast_ref::<ureq::http::StatusCode>() {
        format!("http-{}", status.as_u16())
    } else if err.downcast_ref::<ureq::Error>().is_some() {
        "transport".into()
    } else if err.downcast_ref::<serde_json::Error>().is_some() {
        "json".into()
    } else {
        "request-or-validation".into()
    }
}
fn request(c: &Value, path: &str, body: Option<Value>) -> Result<Value> {
    let base = setting(c, "url")?;
    let bank = setting(c, "bank")?;
    ensure!(
        (base.starts_with("https://") || base.starts_with("http://127.0.0.1:"))
            && bank
                .bytes()
                .all(|x| x.is_ascii_alphanumeric() || b"-_:".contains(&x)),
        "invalid endpoint"
    );
    let url = format!("{base}/v1/default/banks/{bank}/{path}");
    let a: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let auth = format!("Bearer {}", token(c)?);
    let mut res = if let Some(b) = body {
        a.post(url).header("Authorization", &auth).send_json(&b)?
    } else {
        a.get(url).header("Authorization", &auth).call()?
    };
    if res.status().as_u16() == 404 && path.starts_with("operations/") {
        return Ok(json!({"status":"not_found"}));
    }
    if res.status().as_u16() == 404 && path.starts_with("documents/") {
        return Ok(Value::Null);
    }
    if !res.status().is_success() {
        return Err(anyhow::Error::msg(res.status()));
    }
    Ok(res
        .body_mut()
        .with_config()
        .limit(128 * 1024 * 1024)
        .read_json()?)
}
pub fn doc(c: &Value, id: &str) -> Result<Value> {
    Uuid::parse_str(id)?;
    request(c, &format!("documents/conversation:{id}"), None)
}
pub fn verify(c: &Value, id: &str) -> Result<()> {
    let d = doc(c, id)?;
    let t = d["original_text"]
        .as_str()
        .context("document missing or unavailable")?;
    let mut roles = std::collections::BTreeMap::new();
    let mut hash = blake3::Hasher::new();
    for line in t.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line)?;
        *roles.entry(setting(&v, "role")?.to_owned()).or_insert(0) += 1;
        hash.update(v.to_string().as_bytes());
        hash.update(b"\n");
    }
    println!(
        "bytes={} roles={roles:?} hash={} session_match={}",
        t.len(),
        hash.finalize(),
        d["document_metadata"]["session_id"] == id
    );
    Ok(())
}
pub fn doctor(c: &Value) -> Result<()> {
    let cfg = request(c, "config", None)?;
    ensure!(
        cfg["config"]["store_document_text"] == true,
        "document storage disabled"
    );
    println!("API and document storage OK");
    Ok(())
}
fn payload(c: &Value, mut meta: Value, op: &str, body: &str) -> Value {
    let start = meta.as_object_mut().unwrap().remove("start").unwrap();
    json!({"async":true,"operation_id":op,"items":[{"content":body,"document_id":meta["ref_id"],"timestamp":start,"strategy":"conversation","update_mode":"append","observation_scopes":"shared","tags":c["tags"],"metadata":meta,"context":format!("Conversation between a user and a coding assistant. Keep speaker attribution. REF-ID: {}",meta["ref_id"].as_str().unwrap())}]})
}
fn advance(
    c: &Value,
    id: &str,
    op: &str,
    body: &str,
    state: &str,
    meta: &mut Value,
) -> Result<&'static str> {
    if state == "ready" {
        // Reject unexpected persisted payloads too, even after a future migration.
        for l in body.lines() {
            let row: Value = serde_json::from_str(l)?;
            ensure!(
                matches!(row["role"].as_str(), Some("user" | "assistant"))
                    && row["timestamp"].is_string()
                    && row["content"].is_string()
                    && row.as_object().is_some_and(|o| o.len() == 3),
                "invalid queued row"
            );
        }

        if meta["start"].as_str() < c["since"].as_str() && meta.get("_checked").is_none() {
            let d = doc(c, id)?;
            if !d.is_null() {
                ensure!(
                    d["document_metadata"]["session_id"] == id,
                    "mismatched source"
                );
                if let Some(ts) = d["retain_params"]["event_date"].as_str() {
                    meta["start"] = json!(ts);
                }
                if let Some(m) = d["document_metadata"].as_object() {
                    for (k, v) in m {
                        if k != "start" {
                            meta[k] = v.clone();
                        }
                    }
                }
                if let Some(s) = d["original_text"].as_str() {
                    let last: Value =
                        serde_json::from_str(s.trim_end().lines().next_back().unwrap_or("{}"))?;
                    let first: Value = serde_json::from_str(body.lines().next().unwrap_or("{}"))?;
                    if last["timestamp"].as_str() >= first["timestamp"].as_str() {
                        if s.trim_end().ends_with(body) {
                            return Ok("reconciled");
                        }
                        return Ok("overlap");
                    }
                }
            }
        }
        let mut envelope = meta.clone();
        envelope
            .as_object_mut()
            .context("invalid metadata")?
            .remove("_checked");
        let r = request(c, "memories", Some(payload(c, envelope, op, body)))?;
        ensure!(r["operation_id"] == op, "unexpected operation id");
        return Ok("pending");
    }
    let r = request(c, &format!("operations/{op}"), None)?;
    let status = r["status"].as_str().unwrap_or("");
    if matches!(
        status,
        "pending" | "running" | "processing" | "in_progress" | "queued"
    ) {
        return Ok("pending");
    }
    if status == "completed"
        && r["result_metadata"]["extraction_errors_count"]
            .as_u64()
            .unwrap_or(0)
            == 0
    {
        return Ok("done");
    }
    let d = doc(c, id)?;
    if d["original_text"].as_str().is_some_and(|s| {
        s.lines()
            .collect::<Vec<_>>()
            .windows(body.lines().count())
            .any(|w| w.iter().copied().eq(body.lines()))
    }) {
        return Ok(if status == "not_found" {
            "reconciled"
        } else {
            "partial"
        });
    }
    Ok("blocked")
}
pub fn tick(db: &Connection, c: &Value) -> Result<()> {
    let mut q=db.prepare("SELECT n,j.id,op,body,state,endpos,meta,tries FROM jobs j JOIN sessions s ON j.id=s.id WHERE n IN(SELECT min(n) FROM jobs GROUP BY id) AND next<=unixepoch() AND state IN ('ready','pending') ORDER BY next,n LIMIT 2")?;
    let rows = q
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, u64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, u32>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (n, id, op, body, state, end, meta, tries) in rows {
        db.execute("INSERT OR IGNORE INTO timing(op) VALUES(?)", [&op])?;
        db.execute(
            "UPDATE timing SET started=coalesce(started,unixepoch()),mergeable=0 WHERE op=?",
            [&op],
        )?;
        let stale: bool = db.query_row(
            "SELECT unixepoch()-started>=1800 FROM timing WHERE op=?",
            [&op],
            |r| r.get(0),
        )?;
        let mut saved: Value = serde_json::from_str(&meta)?;
        let result = advance(c, &id, &op, &body, &state, &mut saved);
        let tx = db.unchecked_transaction()?;
        health::issue(
            &tx,
            "stalled",
            &id,
            stale && !matches!(result, Ok("done" | "reconciled")),
        )?;
        match result {
            Ok(outcome @ ("done" | "reconciled")) => {
                tx.execute(
                    "INSERT OR IGNORE INTO receipts VALUES(?,?,?,unixepoch())",
                    params![op, id, outcome],
                )?;
                tx.execute(
                    "DELETE FROM receipts WHERE confirmed_at < unixepoch()-2592000",
                    [],
                )?;
                health::confirmed(&tx, &id, &op, &body)?;
                saved["_checked"] = json!(true);
                tx.execute(
                    "UPDATE sessions SET meta=? WHERE id=?",
                    params![saved.to_string(), id],
                )?;
                tx.execute(
                    "UPDATE sessions SET confirmed=max(confirmed,?),sent=sent+?,err='' WHERE id=?",
                    params![end, body.lines().count(), id],
                )?;
                tx.execute("DELETE FROM jobs WHERE n=?", [n])?;
            }
            Ok(next) => {
                tx.execute(
                    "UPDATE sessions SET meta=? WHERE id=?",
                    params![saved.to_string(), id],
                )?;
                tx.execute(
                    "UPDATE jobs SET state=?,tries=0,next=unixepoch()+? WHERE n=?",
                    params![next, if stale { 60 } else { 5 }, n],
                )?;
                tx.execute(
                    "UPDATE sessions SET err=? WHERE id=?",
                    params![if next == "pending" { "" } else { next }, id],
                )?;
            }
            Err(error) => {
                tx.execute(
                    "UPDATE jobs SET tries=tries+1,next=unixepoch()+? WHERE n=?",
                    params![(2i64 << tries.min(8)).min(300), n],
                )?;
                tx.execute("UPDATE sessions SET err='delivery' WHERE id=?", [&id])?;
                let reason = failure_code(&error);
                tx.execute("UPDATE incidents SET detail=? WHERE kind='delivery' AND subject=? AND resolved IS NULL", params![reason, id])?;
                eprintln!("delivery error ({reason}), retry scheduled")
            }
        }
        tx.commit()?;
    }
    Ok(())
}
