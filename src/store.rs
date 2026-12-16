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
    if s.unknown > 0 {
        eprintln!("unrecognized events: {}", s.unknown);
    }
    let mut chunk = String::new();
    let mut count = 0;
    let mut seq = 0;
    let mut push = |chunk: &str, last: bool| -> Result<()> {
        let key = format!("{}:{}:{pos}:{seq}:{chunk}", setting(c, "bank")?, s.id);
        let op = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string();
        seq += 1;
        tx.execute(
            "INSERT INTO jobs(id,op,body,endpos) VALUES(?,?,?,?)",
            params![s.id, op, chunk, if last { s.end } else { 0 }],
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
pub fn report(db: &Connection, c: &Value) -> Result<()> {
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
