use super::*;
pub fn open(c: &Value) -> Result<Connection> {
    let state = root().join("state.db");
    let marker = root().join("initialized");
    ensure!(
        !marker.exists() || state.metadata().is_ok_and(|m| m.len() > 0),
        "state database missing; restore it before resuming"
    );
    let db = Connection::open(state)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;
 CREATE TABLE IF NOT EXISTS binding(name TEXT PRIMARY KEY);
 CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,path TEXT UNIQUE,pos INTEGER,guard TEXT,meta TEXT,confirmed INTEGER DEFAULT 0,excluded INTEGER DEFAULT 0,unknown INTEGER DEFAULT 0,err TEXT DEFAULT '',sent INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS jobs(n INTEGER PRIMARY KEY,id TEXT,op TEXT UNIQUE,body TEXT,endpos INTEGER,state TEXT DEFAULT 'ready',next INTEGER DEFAULT 0,tries INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS events(path TEXT PRIMARY KEY);
 CREATE TABLE IF NOT EXISTS receipts(op TEXT PRIMARY KEY,id TEXT,status TEXT,confirmed_at INTEGER);
 CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY,size INTEGER);")?;
    health::init(&db)?;
    let binding = format!(
        "{}|{}|{}|v1",
        setting(c, "url")?,
        setting(c, "bank")?,
        setting(c, "since")?
    );
    db.execute(
        "INSERT INTO binding SELECT ? WHERE NOT EXISTS(SELECT 1 FROM binding)",
        [&binding],
    )?;
    ensure!(
        db.query_row("SELECT name FROM binding", [], |r| r.get::<_, String>(0))? == binding,
        "bank, endpoint or cutover changed"
    );
    if !marker.exists() {
        fs::write(marker, b"v1")?;
    }
    Ok(db)
}
pub fn ingest(db: &Connection, c: &Value, path: &Path) -> Result<()> {
    let result = read_delta(db, c, path);
    let key = blake3::hash(path.as_os_str().as_encoded_bytes()).to_hex();
    let subject = path
        .file_stem()
        .and_then(|x| x.to_str())
        .and_then(|x| x.get(x.len().checked_sub(36)?..))
        .filter(|s| Uuid::parse_str(s).is_ok())
        .unwrap_or(&key[..16]);
    health::issue(db, "transcript", subject, result.is_err())?;
    result
}
fn read_delta(db: &Connection, c: &Value, path: &Path) -> Result<()> {
    let path = path.canonicalize()?;
    ensure!(
        path.starts_with(fs::canonicalize(setting(c, "sessions")?)?)
            && path.extension().is_some_and(|x| x == "jsonl"),
        "unexpected path"
    );
    let file = path.to_str().context("non UTF-8 path")?;
    let (pos, guard): (u64, String) = db
        .query_row("SELECT pos,guard FROM sessions WHERE path=?", [file], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?
        .unwrap_or_default();
    let since = c["resume_after"]
        .get(file)
        .and_then(Value::as_str)
        .unwrap_or(setting(c, "since")?);
    let Some(s) = transcript::scan(&path, pos, &guard, since)? else {
        return Ok(());
    };
    if s.bytes == 0 {
        return Ok(());
    }
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO sessions(id,path,pos,guard,meta) VALUES (?,?,0,'',?)",
        params![s.id, file, s.meta.to_string()],
    )?;
    ensure!(tx.execute("UPDATE sessions SET pos=?,guard=?,excluded=excluded+?,unknown=unknown+? WHERE id=? AND path=? AND pos=?",params![s.end,s.anchor,s.skipped,s.unknown,s.id,file,pos])?==1,"concurrent update or moved session");
    if s.skipped > 0 {
        tx.execute("INSERT INTO metrics(skipped) VALUES(?)", [s.skipped])?;
    }
    if s.unknown > 0 {
        health::issue(&tx, "schema", &s.id, true)?;
        eprintln!("unrecognized events: {}", s.unknown);
    }
    // Coalesce only new standalone commentary behind an earlier job.
    let progress = !s.lines.is_empty() && s.only_progress;
    let mut chunk = String::new();
    let mut count = 0;
    let mut seq = 0;
    let mut push = |chunk: &str, last: bool| -> Result<()> {
        let key = format!("{}:{}:{pos}:{seq}:{chunk}", setting(c, "bank")?, s.id);
        let op = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string();
        seq += 1;
        if progress && last && seq == 1 && merge_progress(&tx, &s.id, chunk, s.end, &op)? {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO jobs(id,op,body,endpos) VALUES(?,?,?,?)",
            params![s.id, op, chunk, if last { s.end } else { 0 }],
        )?;
        tx.execute(
            "INSERT INTO timing(op,mergeable) VALUES(?,?)",
            params![op, progress && last && seq == 1],
        )?;
        Ok(())
    };
    for row in s.lines {
        let text = row.to_string();
        if !chunk.is_empty() && (chunk.len() + text.len() + 1 > 65536 || count >= 100) {
            push(&chunk, false)?;
            chunk.clear();
            count = 0
        }
        if count > 0 {
            chunk.push('\n')
        }
        chunk.push_str(&text);
        count += 1;
    }
    if !chunk.is_empty() {
        push(&chunk, true)?
    } else if tx.execute(
        "UPDATE jobs SET endpos=? WHERE n=(SELECT max(n) FROM jobs WHERE id=?)",
        params![s.end, s.id],
    )? == 0
    {
        tx.execute(
            "UPDATE sessions SET confirmed=? WHERE id=?",
            params![s.end, s.id],
        )?;
    }
    tx.commit()?;
    Ok(())
}
fn merge_progress(db: &Connection, id: &str, chunk: &str, end: u64, op: &str) -> Result<bool> {
    let row:Option<(i64,String,String)>=db.query_row("SELECT n,j.op,body FROM jobs j JOIN timing t ON t.op=j.op WHERE j.id=?1 AND n=(SELECT max(n) FROM jobs WHERE id=?1) AND n>(SELECT min(n) FROM jobs WHERE id=?1) AND state='ready' AND tries=0 AND mergeable=1 AND started IS NULL AND queued>=unixepoch()-300",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((n, prev, body)) = row else {
        return Ok(false);
    };
    if body.len() + 1 + chunk.len() > 65536 || body.lines().count() + chunk.lines().count() > 100 {
        return Ok(false);
    }
    let merged = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{prev}:{op}").as_bytes()).to_string();
    db.execute(
        "UPDATE jobs SET op=?,body=?,endpos=? WHERE n=?",
        params![merged, format!("{body}\n{chunk}"), end, n],
    )?;
    db.execute("UPDATE timing SET op=? WHERE op=?", [merged, prev])?;
    db.execute("INSERT INTO metrics(merged) VALUES(1)", [])?;
    Ok(true)
}
pub fn report(db: &Connection, c: &Value) -> Result<()> {
    health::report(db)?;
    println!(
        "bank={} daemon={}",
        setting(c, "bank")?,
        std::os::unix::net::UnixDatagram::unbound()?
            .send_to(b"ping", hooks::socket())
            .is_ok()
    );
    let mut q=db.prepare("SELECT id,pos,confirmed,excluded,unknown,sent,err,(SELECT count(*) FROM jobs j WHERE j.id=s.id),coalesce((SELECT state FROM jobs j WHERE j.id=s.id ORDER BY n LIMIT 1),'idle') FROM sessions s ORDER BY rowid DESC")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "{} read={} confirmed={} excluded={} unknown={} sent={} error={} queued={} {}",
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, String>(8)?
        );
    }
    Ok(())
}
