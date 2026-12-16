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
    ensure!(matches!(mode, "start" | "prompt" | "stop"), "invalid hook");
    let result = run_hook(c, mode);
    if result.is_err() || mode != "start" {
        record_hook(c, mode, result.is_err());
    }
    result
}
fn record_hook(c: &Value, mode: &str, bad: bool) {
    if store::open(c)
        .and_then(|db| health::issue(&db, "hook", mode, bad))
        .is_err()
    {
        eprintln!("could not record hook health");
    }
}
fn run_hook(c: &Value, mode: &str) -> Result<()> {
    let input = std::io::read_to_string(std::io::stdin())?;
    let v: Value = serde_json::from_str(&input)?;
    ensure!(v.is_object(), "invalid hook input");
    if mode == "stop" {
        let path = Path::new(
            v["transcript_path"]
                .as_str()
                .context("missing transcript_path")?,
        );
        ensure!(
            path.is_absolute()
                && path.starts_with(setting(c, "sessions")?)
                && !path
                    .components()
                    .any(|x| matches!(x, std::path::Component::ParentDir))
                && path.extension().is_some_and(|x| x == "jsonl"),
            "invalid transcript_path"
        );
        let db = store::open(c)?;
        db.execute(
            "INSERT OR IGNORE INTO events VALUES(?)",
            [path.to_str().context("non UTF-8 path")?],
        )?;
        let _ = UnixDatagram::unbound()?.send_to(b"sync", socket());
        mark(mode, &input, "registered");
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
    let empty = out.stdout.iter().all(u8::is_ascii_whitespace);
    if empty && mode != "start" {
        mark(mode, &input, "empty");
        return Ok(());
    }
    let mut v: Value = if empty {
        json!({})
    } else {
        serde_json::from_slice(&out.stdout)?
    };
    ensure!(
        v.is_object()
            && v.get("systemMessage").is_none_or(Value::is_string)
            && v.get("hookSpecificOutput").is_none_or(
                |o| o.is_object() && o.get("additionalContext").is_none_or(Value::is_string)
            ),
        "invalid recall output"
    );
    if mode == "start" {
        record_hook(c, mode, false);
    }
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
        && health::claim_notice(&db).unwrap_or(false)
    {
        v["systemMessage"] =
            json!("Hindsight bridge needs attention. Check codex-hindsight-bridge status.");
    }
    if !empty || v.get("systemMessage").is_some() {
        println!("{v}");
    }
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
fn walk(db: &Connection, c: &Value, path: &Path) -> Result<bool> {
    let mut ok = true;
    for entry in fs::read_dir(path)? {
        let Ok(e) = entry else {
            ok = false;
            continue;
        };
        match e.file_type() {
            Ok(t) if t.is_dir() => ok &= walk(db, c, &e.path()).unwrap_or(false),
            Ok(t) if t.is_file() => ok &= consider(db, c, &e.path()).is_ok(),
            Err(_) => ok = false,
            _ => {}
        }
    }
    Ok(ok)
}

fn drain(db: &Connection, c: &Value) -> Result<()> {
    let mut q=db.prepare("SELECT e.path FROM events e LEFT JOIN event_retry r USING(path) WHERE r.due IS NULL OR r.due<=unixepoch() ORDER BY e.rowid LIMIT 50")?;
    let paths = q
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for p in paths {
        let path = Path::new(&p);
        let key = blake3::hash(p.as_bytes()).to_hex();
        let error = fs::metadata(path).err();
        let missing = error
            .as_ref()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let failed = error.is_some() || store::ingest(db, c, path).is_err();
        let tx = db.unchecked_transaction()?;
        health::issue(&tx, "metadata", &key[..16], error.is_some() && !missing)?;
        health::issue(&tx, "missing-path", &key[..16], missing)?;
        if failed {
            tx.execute(
                "INSERT OR REPLACE INTO event_retry VALUES(?,unixepoch()+30)",
                [&p],
            )?;
        } else {
            tx.execute("DELETE FROM event_retry WHERE path=?", [&p])?;
            tx.execute("DELETE FROM events WHERE path=?", [&p])?;
        }
        tx.commit()?;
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
    let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = None;
    let mut due = std::collections::HashMap::new();
    let mut last = None;
    let mut last_warning = Instant::now() - Duration::from_secs(3600);
    loop {
        let mut scanned = false;
        if last.is_none_or(|t: Instant| t.elapsed().as_secs() >= 120) {
            if watcher.is_none() {
                watcher = notify::recommended_watcher(tx.clone())
                    .and_then(|mut w| {
                        w.watch(dir, RecursiveMode::Recursive)?;
                        Ok(w)
                    })
                    .ok();
            }
            health::issue(&db, "filesystem", "watch", watcher.is_none())?;
            let ok = walk(&db, c, dir).unwrap_or(false);
            health::issue(&db, "filesystem", "scan", !ok)?;
            if health::periodic(&db, c).is_err() {
                eprintln!("health check failed");
            } else {
                scanned = true;
            }
            last = Some(Instant::now());
        }
        for result in rx.try_iter() {
            match result {
                Ok(event) => {
                    for p in event.paths {
                        due.insert(p, Instant::now());
                    }
                }
                Err(_) => {
                    health::issue(&db, "filesystem", "watch", true)?;
                    watcher = None;
                }
            }
        }
        due.retain(|p, t| {
            if t.elapsed().as_secs() < 20 {
                return true;
            }
            if consider(&db, c, p).is_err() && !matches!(p.try_exists(), Ok(false)) {
                let _ = health::issue(&db, "filesystem", "scan", true);
            }
            false
        });
        drain(&db, c)?;
        if scanned {
            db.execute("INSERT INTO scan_pass VALUES(1,1) ON CONFLICT(id) DO UPDATE SET generation=generation+1",[])?;
        }
        api::tick(&db, c)?;
        if last_warning.elapsed().as_secs() > 600 && health::attention(&db)? {
            eprintln!("bridge needs attention, see status");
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
