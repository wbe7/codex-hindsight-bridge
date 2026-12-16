use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use uuid::Uuid;
mod api;
mod health;
mod hooks;
mod store;
mod transcript;
fn setting<'a>(c: &'a Value, k: &str) -> Result<&'a str> {
    c[k].as_str().context("missing setting")
}
fn root() -> PathBuf {
    env::var_os("BRIDGE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap())
                .join("Library/Application Support/codex-hindsight-bridge")
        })
}
fn config() -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(
        root().join("config.json"),
    )?)?)
}
fn main() -> Result<()> {
    unsafe {
        libc::umask(0o077);
    }
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => println!("{}", env!("CARGO_PKG_VERSION")),
        Some("inspect") => {
            let mut offset = 0;
            let mut anchor = String::new();
            let (mut user, mut assistant, mut bytes, mut skipped, mut unknown) = (0, 0, 0, 0, 0);
            let mut hash = blake3::Hasher::new();
            while let Some(s) = transcript::scan(Path::new(&args[1]), offset, &anchor, "")? {
                if s.end == offset {
                    break;
                }
                offset = s.end;
                anchor = s.anchor;
                skipped += s.skipped;
                unknown += s.unknown;
                for l in s.lines {
                    if l["role"] == "user" {
                        user += 1
                    } else {
                        assistant += 1
                    }
                    let row = l.to_string();
                    bytes += row.len() + 1;
                    hash.update(row.as_bytes());
                    hash.update(b"\n");
                }
            }
            println!(
                "user={user} assistant={assistant} excluded={skipped} unknown={unknown} read={offset} clean={bytes} hash={}",
                hash.finalize()
            );
        }
        Some("hook") => hooks::hook(&config()?, &args[1])?,
        Some("daemon") => hooks::daemon(&config()?)?,
        #[cfg(target_os = "macos")]
        Some("keychain") => api::keychain(&config()?)?,
        Some("check-api") => api::doctor(&config()?)?,
        Some("verify") => api::verify(&config()?, &args[1])?,
        Some("audit") => {
            let c = config()?;
            health::audit(
                &store::open(&c)?,
                &c,
                args.get(1).context("expected session UUID")?,
            )?;
        }
        Some("tick") => {
            ensure!(
                setting(&config()?, "url")?.starts_with("http://127.0.0.1:"),
                "tick is only for loopback tests"
            );
            let c = config()?;
            let db = store::open(&c)?;
            store::ingest(&db, &c, Path::new(&args[1]))?;
            api::tick(&db, &c)?;
        }
        Some("history") => health::history(&store::open(&config()?)?, -1)?,
        Some("status" | "stats" | "queue" | "doctor") => {
            let c = config()?;
            store::report(&store::open(&c)?, &c)?;
            if args[0] == "doctor" {
                api::doctor(&c)?;
            }
        }
        _ => bail!(
            "expected daemon | hook start/prompt/stop | status | stats | history | queue | doctor | inspect FILE | verify ID | audit ID"
        ),
    }
    Ok(())
}
