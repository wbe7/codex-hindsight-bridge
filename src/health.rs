use super::*;

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch("
 CREATE TABLE IF NOT EXISTS scan_pass(id INTEGER PRIMARY KEY, generation INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS event_retry(path TEXT PRIMARY KEY, due INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS timing(op TEXT PRIMARY KEY,queued INTEGER DEFAULT(unixepoch()),started INTEGER,mergeable INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS metrics(at INTEGER DEFAULT(unixepoch()),sent INTEGER DEFAULT 0,bytes INTEGER DEFAULT 0,skipped INTEGER DEFAULT 0,delay INTEGER DEFAULT 0,merged INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS sample(seq INTEGER PRIMARY KEY,id TEXT,digest TEXT);
 CREATE INDEX IF NOT EXISTS sample_id ON sample(id,seq);
 CREATE TABLE IF NOT EXISTS audits(id TEXT PRIMARY KEY,due INTEGER,checked INTEGER,failures INTEGER DEFAULT 0,result TEXT DEFAULT 'waiting');
 CREATE TABLE IF NOT EXISTS issues(kind TEXT,subject TEXT,since INTEGER DEFAULT(unixepoch()),PRIMARY KEY(kind,subject));
 ")?;
    db.execute_batch(include_str!("incidents.sql"))?;
    Ok(())
}

pub fn issue(db: &Connection, kind: &str, subject: &str, bad: bool) -> Result<()> {
    if bad {
        db.execute(
            "INSERT INTO issues(kind,subject) VALUES(?,?) ON CONFLICT(kind,subject) DO UPDATE SET since=issues.since",
            [kind, subject],
        )?;
    } else {
        db.execute(
            "DELETE FROM issues WHERE kind=? AND subject=?",
            [kind, subject],
        )?;
    }
    Ok(())
}
pub fn attention(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM actionable)", [], |r| r.get(0))
}

// Claim all currently actionable incidents in one SQLite statement, including
// across concurrent SessionStart processes. Reading status never consumes a notice.
pub fn claim_notice(db: &Connection) -> rusqlite::Result<bool> {
    Ok(db.execute(
        "UPDATE incidents SET notified=unixepoch(),notified_detail=detail WHERE notified IS NULL AND covered=0 AND seq IN (SELECT seq FROM actionable)",
        [],
    )? > 0)
}

pub fn history(db: &Connection, limit: i64) -> Result<()> {
    let mut q = db.prepare(
        "SELECT kind,subject,detail,datetime(started,'unixepoch'),datetime(last_seen,'unixepoch'),
         coalesce(datetime(notified,'unixepoch'),'-'),coalesce(datetime(resolved,'unixepoch'),'-'),observations,
         coalesce(notified_detail,'-'),covered
         FROM incidents ORDER BY max(last_seen,coalesce(resolved,0),coalesce(notified,0)) DESC,
         closed_seq DESC,seq DESC LIMIT ?",
    )?;
    let mut rows = q.query([limit])?;
    while let Some(r) = rows.next()? {
        let field = |i: usize| r.get::<_, String>(i);
        println!(
            "incident={} subject={} detail={} started_utc={} last_utc={} notified_utc={} resolved_utc={} observations={} notified_detail={} covered={}",
            field(0)?,
            field(1)?,
            field(2)?,
            field(3)?,
            field(4)?,
            field(5)?,
            field(6)?,
            r.get::<_, i64>(7)?,
            field(8)?,
            r.get::<_, i64>(9)?
        );
    }
    Ok(())
}

pub fn report(db: &Connection) -> Result<()> {
    println!(
        "version={} attention={}",
        env!("CARGO_PKG_VERSION"),
        attention(db)?
    );
    history(db, 5)?;
    let mut q = db.prepare("SELECT kind,subject,unixepoch()-since FROM issues")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "issue={} subject={} age_s={}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?
        );
    }
    db.query_row("SELECT total(sent),total(bytes),total(skipped),total(merged),coalesce(avg(CASE WHEN sent>0 THEN delay END),0),coalesce(max(delay),0) FROM metrics WHERE at>=unixepoch()-86400",[],|r|{
 println!("24h confirmed={} bytes={} excluded={} merged={} avg_ack_s={:.1} max_ack_s={}",r.get::<_,f64>(0)?,r.get::<_,f64>(1)?,r.get::<_,f64>(2)?,r.get::<_,f64>(3)?,r.get::<_,f64>(4)?,r.get::<_,i64>(5)?);
 Ok(())})?;
    let mut q=db.prepare("SELECT j.id,j.state,unixepoch()-t.queued,j.tries FROM jobs j JOIN timing t ON t.op=j.op WHERE j.n IN (SELECT min(n) FROM jobs GROUP BY id)")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "head={} state={} age_s={} retries={}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?
        );
    }
    let mut q = db.prepare("SELECT id,result,coalesce(checked,0),failures FROM audits")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "audit={} result={} checked_epoch={} failures={}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?
        );
    }
    Ok(())
}

fn digest(line: &str) -> Result<String> {
    let v: Value = serde_json::from_str(line)?;
    Ok(blake3::hash(v.to_string().as_bytes()).to_hex().to_string())
}
pub fn confirmed(db: &Connection, id: &str, op: &str, body: &str) -> Result<()> {
    db.execute("INSERT INTO metrics(sent,bytes,delay) SELECT ?,?,max(0,unixepoch()-queued) FROM timing WHERE op=?",params![body.lines().count(),body.len(),op])?;
    db.execute("DELETE FROM timing WHERE op=?", [op])?;
    for l in body.lines() {
        db.execute(
            "INSERT INTO sample(id,digest) VALUES(?,?)",
            params![id, digest(l)?],
        )?;
    }
    db.execute("DELETE FROM sample WHERE id=? AND seq NOT IN (SELECT seq FROM sample WHERE id=? ORDER BY seq DESC LIMIT 100)",[id,id])?;
    db.execute("INSERT INTO audits(id,due) VALUES(?,unixepoch()+300) ON CONFLICT(id) DO UPDATE SET due=coalesce(due,max(unixepoch()+300,checked+3600))",[id])?;
    Ok(())
}
fn verify(db: &Connection, c: &Value, id: &str) -> Result<&'static str> {
    let mut q = db.prepare("SELECT digest FROM sample WHERE id=? ORDER BY seq")?;
    let expected = q
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(!expected.is_empty(), "no confirmations yet");
    let d = api::doc(c, id)?;
    if d.is_null() {
        return Ok("missing");
    }
    if d["document_metadata"]["session_id"]
        .as_str()
        .is_some_and(|v| v != id)
    {
        return Ok("wrong-session");
    }
    let text = d["original_text"].as_str().context("missing text")?;
    let wanted: std::collections::HashSet<_> = expected.iter().collect();
    let mut actual = Vec::new();
    let mut gap = false;
    for line in text.lines().filter(|v| !v.is_empty()) {
        let hash = digest(line)?;
        if wanted.contains(&hash) {
            actual.push(hash)
        } else if !actual.is_empty() && actual.len() < expected.len() {
            gap = true
        }
    }
    Ok(if actual.len() > expected.len() {
        "duplicate"
    } else if actual.len() < expected.len() {
        "missing"
    } else if gap || actual != expected {
        "order-or-extra"
    } else {
        "ok"
    })
}
pub fn audit(db: &Connection, c: &Value, id: &str) -> Result<()> {
    Uuid::parse_str(id)?;
    let seq: i64 = db
        .query_row("SELECT max(seq) FROM sample WHERE id=?", [id], |r| {
            r.get::<_, Option<i64>>(0)
        })?
        .context("no confirmations yet")?;
    let result = verify(db, c, id).unwrap_or("unavailable");
    println!("audit {id} {result}");
    let tx = db.unchecked_transaction()?;
    // A concurrent confirmation must not lose its scheduled verification.
    let failures: i64 = tx.query_row(
        "UPDATE audits SET checked=unixepoch(),result=?1,
          failures=CASE WHEN ?1='ok' THEN 0 ELSE failures+1 END,
          due=CASE WHEN ?1!='ok' THEN unixepoch()+min(86400,600 << min(failures,8)) END
         WHERE id=?2 AND ?3=(SELECT max(seq) FROM sample WHERE id=?2)
         RETURNING failures",
        params![result, id, seq],
        |r| r.get(0),
    )?;
    issue(&tx, "integrity", id, failures >= 2)?;
    if failures >= 2 {
        tx.execute("UPDATE incidents SET detail=? WHERE kind='integrity' AND subject=? AND resolved IS NULL", params![result, id])?;
    }
    tx.commit()?;
    ensure!(result == "ok", "audit incomplete or mismatch");
    Ok(())
}
pub fn periodic(db: &Connection, c: &Value) -> Result<()> {
    db.execute("DELETE FROM metrics WHERE at<unixepoch()-172800", [])?;
    // In 0.1.2 unknown technical events left permanent alerts.
    db.execute("DELETE FROM issues WHERE kind='schema'", [])?;
    issue(db, "configuration", "hooks", !compatible(c))?;
    let next: Option<String> = db
        .query_row(
            "SELECT id FROM audits WHERE due<=unixepoch() ORDER BY due LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = next {
        let _ = audit(db, c, &id);
    }
    Ok(())
}
fn compatible(c: &Value) -> bool {
    let Ok(sessions) = setting(c, "sessions") else {
        return false;
    };
    let Some(home) = Path::new(sessions).parent() else {
        return false;
    };
    let Ok(dist) = setting(c, "dist") else {
        return false;
    };
    let Some(connector) = Path::new(dist)
        .parent()
        .and_then(Path::parent)
        .and_then(|p| fs::read(p.join("coding-agent.json")).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return false;
    };
    let hc = &connector["harnesses"]["codex"];
    if hc["retainSessions"] != false
        || hc["bankId"] != c["bank"]
        || hc["dynamicBankId"] != false
        || connector["apiUrl"]
            .as_str()
            .map(|s| s.trim_end_matches('/'))
            != c["url"].as_str()
    {
        return false;
    }
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let Some(v) = fs::read(home.join("hooks.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return false;
    };
    for (event, mode, script) in [
        ("SessionStart", "start", "codex-sessionstart-hook.js"),
        ("UserPromptSubmit", "prompt", "codex-hook.js"),
        ("Stop", "stop", "codex-stop-hook.js"),
    ] {
        let cmd = format!("{} hook {mode}", exe.display());
        let commands = v["hooks"][event]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|g| g["hooks"].as_array().into_iter().flatten())
            .filter_map(|h| h["command"].as_str())
            .collect::<Vec<_>>();
        if commands.iter().filter(|s| **s == cmd).count() != 1
            || commands.iter().any(|s| s.contains(script))
            || !Path::new(dist).join(script).is_file()
        {
            return false;
        }
    }
    true
}
