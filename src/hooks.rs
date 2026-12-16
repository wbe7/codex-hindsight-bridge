use super::*;
use notify::{RecursiveMode, Watcher};
use std::{
    os::unix::net::UnixDatagram,
    process::Stdio,
    time::{Instant, UNIX_EPOCH},
};
pub fn socket() -> PathBuf {
    root().join("run.sock")
}
fn quiet(v: &mut Value) {
    if let Some(msg) = v["systemMessage"].as_str() {
        let plain = regex::Regex::new(r"\x1b\[[0-9;]*m")
            .unwrap()
            .replace_all(msg, "");
        if (plain.contains("Hindsight is tracking the decisions")
            || plain.contains("Hindsight is learning this repo")
            || plain.contains("Hindsight · goal: recall"))
            && !plain.contains("warning")
            && !plain.contains("legacy plugin")
        {
            v.as_object_mut().unwrap().remove("systemMessage");
        }
    }
}
// One local marker per mode. Never write hook input, returned context or previews.
fn mark(mode: &str, input: &str, outcome: &str) {
    let Ok(v) = serde_json::from_str::<Value>(input) else {
        return;
    };
    let Some(id) = v["session_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return;
    };
    let dir = root();
    let tmp = dir.join(format!(".hook-{}", Uuid::new_v4()));
    let marker =
        json!({"version":env!("CARGO_PKG_VERSION"),"session_id":id.to_string(),"outcome":outcome});
    if fs::write(&tmp, marker.to_string()).is_ok() {
        let _ = fs::rename(tmp, dir.join(format!("last-{mode}.json")));
    }
}

pub fn hook(c: &Value, mode: &str) -> Result<()> {
    let input = std::io::read_to_string(std::io::stdin())?;
    if mode == "stop" {
        let v: Value = serde_json::from_str(&input)?;
        if let Some(path) = v["transcript_path"].as_str() {
            let db = store::open(c)?;
            db.execute("INSERT OR IGNORE INTO events VALUES(?)", [path])?;
            let _ = UnixDatagram::unbound()?.send_to(b"sync", socket());
            mark(mode, &input, "registered");
        }
        return Ok(());
    }
    let script = match mode {
        "start" => "codex-sessionstart-hook.js",
        "prompt" => "codex-hook.js",
        _ => bail!("invalid hook"),
    };
    let mut cmd = Command::new(setting(c, "node")?);
    if env::var_os("HINDSIGHT_API_TOKEN").is_none() {
        cmd.env("HINDSIGHT_API_TOKEN", api::token(c)?);
    }
    let mut child = cmd
        .arg(Path::new(setting(c, "dist")?).join(script))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "recall hook failed");
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        mark(mode, &input, "empty");
        return Ok(());
    }
    let mut v: Value = serde_json::from_slice(&out.stdout)?;
    let had_notice = v.get("systemMessage").is_some();
    quiet(&mut v);
    mark(
        mode,
        &input,
        if had_notice && v.get("systemMessage").is_none() {
            "suppressed"
        } else {
            "passed"
        },
    );
    if mode == "start"
        && v.get("systemMessage").is_none()
        && let Ok(db) = store::open(c)
        && db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE err!='')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
    {
        v["systemMessage"] =
            json!("Hindsight delivery needs attention. Check codex-hindsight-bridge status.");
    }
    println!("{v}");
    Ok(())
}
fn consider(db: &Connection, c: &Value, path: &Path) -> Result<()> {
    if path.extension().is_none_or(|x| x != "jsonl")
        || !path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .starts_with("rollout-")
    {
        return Ok(());
    }
    let m = fs::symlink_metadata(path)?;
    if !m.is_file()
        || (c["resume_after"]
            .get(path.to_string_lossy().as_ref())
            .is_none()
            && m.modified()?.duration_since(UNIX_EPOCH)?.as_secs()
                < c["epoch"].as_u64().context("no cutoff")?)
    {
        return Ok(());
    }
    let name = path.to_str().context("invalid path")?;
    if db
        .query_row(
            "SELECT 1 FROM files WHERE path=? AND size=?",
            params![name, m.len()],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        return Ok(());
    }
    if store::ingest(db, c, path).is_err() {
        eprintln!("transcript paused: invalid input or changed prefix");
        return Ok(());
    }
    let pos: Option<u64> = db
        .query_row("SELECT pos FROM sessions WHERE path=?", [name], |r| {
            r.get(0)
        })
        .optional()?;
    if pos.is_none_or(|v| v >= m.len()) {
        db.execute(
            "INSERT OR REPLACE INTO files VALUES(?,?)",
            params![name, m.len()],
        )?;
    }
    Ok(())
}
fn walk(db: &Connection, c: &Value, path: &Path) -> Result<()> {
    for e in fs::read_dir(path)?.flatten() {
        if e.file_type()?.is_dir() {
            walk(db, c, &e.path())?
        } else if e.file_type()?.is_file() {
            let _ = consider(db, c, &e.path());
        }
    }
    Ok(())
}
pub fn daemon(c: &Value) -> Result<()> {
    let _lock = fs::File::create(root().join("lock"))?;
    use std::os::fd::AsRawFd;
    ensure!(
        unsafe { libc::flock(_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "already running"
    );
    let _ = fs::remove_file(socket());
    let sock = UnixDatagram::bind(socket())?;
    sock.set_read_timeout(Some(Duration::from_secs(1)))?;
    let db = store::open(c)?;
    let dir = Path::new(setting(c, "sessions")?);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |r: notify::Result<notify::Event>| {
        if let Ok(e) = r {
            for path in e.paths {
                let _ = tx.send(path);
            }
        }
    })?;
    watcher.watch(dir, RecursiveMode::Recursive)?;
    let mut due = std::collections::HashMap::new();
    let mut last = None;
    let mut last_warning = Instant::now() - Duration::from_secs(3600);
    loop {
        if last.is_none_or(|t: Instant| t.elapsed().as_secs() >= 120) {
            walk(&db, c, dir)?;
            last = Some(Instant::now());
        }
        for p in rx.try_iter() {
            due.insert(p, Instant::now());
        }
        due.retain(|p, t| {
            if t.elapsed().as_secs() < 20 {
                return true;
            }
            let _ = consider(&db, c, p);
            false
        });
        let mut q = db.prepare("SELECT path FROM events LIMIT 50")?;
        let paths = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for p in paths {
            if Path::new(&p).exists() {
                store::ingest(&db, c, Path::new(&p))
                    .unwrap_or_else(|_| eprintln!("event: cannot ingest"));
            }
            db.execute("DELETE FROM events WHERE path=?", [p])?;
        }
        api::tick(&db, c)?;
        if last_warning.elapsed().as_secs() > 600
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE err!='')",
                [],
                |r| r.get::<_, bool>(0),
            )?
        {
            eprintln!("delivery paused or retrying, see status");
            last_warning = Instant::now();
        }
        let _ = sock.recv(&mut [0; 32]);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notices() {
        let mut v = json!({"systemMessage":"Hindsight · goal: recall example","hookSpecificOutput":{"additionalContext":"unchanged"}});
        quiet(&mut v);
        assert!(v.get("systemMessage").is_none());
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "unchanged");
        let mut v = json!({"systemMessage":"Hindsight unreachable"});
        quiet(&mut v);
        assert!(v.get("systemMessage").is_some());
    }
}
