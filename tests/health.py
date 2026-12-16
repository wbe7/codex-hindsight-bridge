"""Check the actual daemon on a private, offline fixture."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import sqlite3
import sys
import uuid

binary = (Path(__file__).resolve().parents[1] / "target/release/codex-hindsight-bridge").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    env = dict(os.environ, BRIDGE_HOME=tmp,HINDSIGHT_API_TOKEN="synthetic")
    sessions = root / "sessions"
    sessions.mkdir()
    dist = root / "coding-agents/dist"
    dist.mkdir(parents=True)
    url = "http://127.0.0.1:1"
    config = dict(node=sys.executable,url=url, bank="demo", since="2026", epoch=0, sessions=str(sessions), dist=str(dist))
    (root / "config.json").write_text(json.dumps(config))
    hc = dict(retainSessions=False, bankId="demo", dynamicBankId=False)
    connector = root / "coding-agent.json"
    hooks = {}
    for event, mode, file in [
        ("SessionStart", "start", "codex-sessionstart-hook.js"),
        ("UserPromptSubmit", "prompt", "codex-hook.js"),
        ("Stop", "stop", "codex-stop-hook.js"),
    ]:
        (dist / file).touch()
        hooks[event] = [dict(hooks=[dict(type="command", command=f"{binary} hook {mode}")])]

    def run(*args, data=None):
        return subprocess.run([binary, *args], env=env, capture_output=True,
                              input=json.dumps(data).encode() if data is not None else None)

    # Pre-0.1.4 issues survive upgrade. Status reads are not observations.
    db = sqlite3.connect(root / "state.db")
    db.execute("create table issues(kind text,subject text,since integer default(unixepoch()),primary key(kind,subject))")
    db.execute("insert into issues values('hook','prompt',unixepoch()-3600)")
    db.commit()
    for _ in range(2):
        assert b"attention=false" in run("status").stdout
    assert db.execute("select observations from incidents").fetchall() == [(1,)]
    db.execute("delete from issues")
    db.commit()

    def generation():
        return db.execute("select coalesce(max(generation),0) from scan_pass").fetchone()[0]

    def check(bad):
        connector.write_text(json.dumps(dict(apiUrl=url, harnesses=dict(codex=hc))))
        (root / "hooks.json").write_text(json.dumps(dict(hooks=hooks)))
        previous = generation()
        daemon = subprocess.Popen([binary, "daemon"], env=env)
        try:
            for _ in range(50):
                time.sleep(0.1)
                assert daemon.poll() is None
                if generation() > previous:
                    out = subprocess.check_output([binary, "status"], env=env)
                    if b"daemon=true" in out and (b"issue=configuration" in out) == bad:
                        return
            raise AssertionError("Configuration check failed")
        finally:
            daemon.terminate()
            daemon.wait(timeout=5)
    check(False)
    hc["retainSessions"] = True
    check(True)
    hc["retainSessions"] = False
    check(False)
    db.execute("insert into metrics(at,sent) values(unixepoch()-86401,70)")
    db.execute("insert into metrics(at,sent) values(unixepoch()-86300,2)")
    db.commit()
    assert b"24h confirmed=2 " in run("stats").stdout
    sid = str(uuid.uuid4())
    data = dict(session_id=sid,prompt="DO_NOT_LOG")
    for mode, name in [("prompt","codex-hook.js"),("start","codex-sessionstart-hook.js")]:
        script = dist / name
        for code in ["raise SystemExit(2)", "print('bad json')", "print('[]')"]:
            script.write_text(code)
            assert run("hook",mode,data=data).returncode
            assert f"issue=hook subject={mode}".encode() in run("status").stdout
        output = dict(systemMessage="Hindsight · goal: recall demo",
                      hookSpecificOutput=dict(additionalContext="retained context"))
        script.write_text(f"print({json.dumps(output)!r})")
        result = run("hook",mode,data=data)
        assert json.loads(result.stdout) == dict(hookSpecificOutput=output["hookSpecificOutput"])
        assert b"issue=hook" not in run("status").stdout
        assert "DO_NOT_LOG" not in (root/f"last-{mode}.json").read_text()
    def start(_=None):
        result = run("hook", "start", data=data)
        assert result.returncode == 0, result.stderr
        value = json.loads(result.stdout)
        assert value["hookSpecificOutput"]["additionalContext"] == "retained context"
        return "bridge needs attention" in value.get("systemMessage", "")

    # One failure, even if old, is not a sustained incident.
    prompt = dist / "codex-hook.js"
    prompt.write_text("raise SystemExit(2)")
    assert run("hook", "prompt", data=data).returncode
    db.execute("update incidents set started=unixepoch()-301 where resolved is null")
    db.commit()
    assert not start()
    assert run("hook", "prompt", data=data).returncode
    assert b"attention=true" in run("status").stdout
    with ThreadPoolExecutor(4) as pool:
        assert sum(pool.map(start, range(8))) == 1
    assert not start()
    prompt.write_text(f"print({json.dumps(output)!r})")
    assert run("hook", "prompt", data=data).returncode == 0
    assert b"attention=false" in run("status").stdout
    assert db.execute("select count(*) from incidents where notified is not null and resolved is not null").fetchone() == (1,)
    assert b"DO_NOT_LOG" not in run("history").stdout

    # Terminal errors are immediate. A recovery re-arms the same cause.
    for _ in range(2):
        db.execute("insert into issues(kind,subject) values('integrity',?)", (sid,))
        db.commit()
        assert start() and not start()
        db.execute("delete from issues where kind='integrity'")
        db.commit()
    print("PASS: persistent errors, concurrent hooks, re-arm and context preservation")
    db.execute("CREATE TRIGGER fail_health BEFORE DELETE ON issues WHEN OLD.kind='hook' BEGIN SELECT RAISE(ABORT,'synthetic'); END")
    for mode in ["start","prompt"]:
        db.execute("insert or ignore into issues(kind,subject) values('hook',?)",(mode,))
        db.commit()
        result = run("hook",mode,data=data)
        assert result.returncode==0 and json.loads(result.stdout)["hookSpecificOutput"]["additionalContext"]=="retained context"
        assert b"could not record hook health" in result.stderr
    db.execute("DROP TRIGGER fail_health")
    db.commit()
    for mode in ["prompt","start"]:
        assert run("hook",mode,data=data).returncode == 0
    assert run("hook","stop",data=data).returncode
    assert b"issue=hook subject=stop" in run("status").stdout
    path = sessions / f"rollout-{sid}.jsonl"
    data["transcript_path"] = str(path)
    assert run("hook","stop",data=data).returncode == 0
    assert b"issue=hook" not in run("status").stdout
    check(False)
    assert b"issue=missing-path" in run("status").stdout
    assert db.execute("select count(*) from events").fetchone()[0] == 1
    path.write_text(json.dumps(dict(type="session_meta",timestamp="2026-01-01",
                    payload=dict(id=sid,source="cli"))) + "\n")
    db.execute("update event_retry set due=0")
    db.commit()
    check(False)
    assert db.execute("select count(*) from events").fetchone()[0] == 0
    assert b"attention=false" in run("status").stdout
    if os.geteuid() != 0:
        with path.open("a") as f:
            f.write(json.dumps(dict(type="event_msg",timestamp="2026-01-02",payload={}))+"\n")
        path.chmod(0)
        try:
            assert run("hook","stop",data=data).returncode == 0
            check(False)
            out = run("status").stdout
            assert b"issue=transcript" in out and b"issue=missing-path" not in out
            assert db.execute("select count(*) from events").fetchone()[0] == 1
        finally:
            path.chmod(0o600)
        db.execute("update event_retry set due=0")
        db.commit()
        check(False)
        assert b"attention=false" in run("status").stdout
        assert db.execute("select count(*) from events").fetchone()[0] == 0
        assert run("hook","stop",data=data).returncode==0
        sessions.chmod(0)
        try:
            check(False)
            out=run("status").stdout
            assert b"issue=filesystem" in out and b"issue=metadata" in out
            assert db.execute("select count(*) from events").fetchone()[0] == 1
        finally:
            sessions.chmod(0o700)
        db.execute("update event_retry set due=0")
        db.commit()
        check(False)
        assert b"attention=false" in run("status").stdout
        print("PASS: file and directory denial and recovery")
    print("PASS: 24h expiry, AutoRecall context, error visibility, Stop retry and recovery")
    del hooks["Stop"]
    check(True)
    print("PASS: hook disappearance, second writer and recovery")

    # Exercise the journal bounds independently of active errors.
    for i in range(505):
        db.execute("insert into issues(kind,subject) values('hook','prompt')")
        db.execute("delete from issues where kind='hook'")
    db.commit()
    assert db.execute("select count(*) from incidents where resolved is not null").fetchone() == (500,)
    assert db.execute("select count(*) from incidents where resolved is null and kind='configuration'").fetchone() == (1,)
    print("PASS: bounded history retains active issues")

    db.execute("delete from issues where kind='configuration'")
    db.commit()
    assert db.execute("select kind from incidents order by closed_seq desc limit 1").fetchone() == ("configuration",)
    assert db.execute("select count(*) from incidents where resolved is not null").fetchone() == (500,)

    db.execute("insert or ignore into sessions(id,err) values(?, '')", (sid,))
    db.execute("update sessions set err='delivery'")
    db.execute("update incidents set started=unixepoch()-301,detail='http-429' where resolved is null")
    for _ in range(3):
        db.execute("update sessions set err='delivery'")
    db.commit()
    assert not start()
    db.execute("update sessions set err='delivery'")
    db.commit()
    assert start()
    db.execute("update incidents set detail='http-500' where resolved is null")
    db.execute("insert into issues(kind,subject) values('stalled',?)", (sid,))
    db.commit()
    assert not start()
    db.execute("update sessions set err=''")
    db.commit()
    assert not start()
    history = run("history").stdout
    assert b"notified_detail=http-429" in history and b"detail=http-500" in history
    db.execute("delete from issues where kind='stalled'")
    db.commit()
    assert b"attention=false" in run("status").stdout
    print("PASS: delivery threshold, warning snapshot, stall escalation, long incident recovery")

    # A job first encounters an HTTP failure just before reaching the stall limit.
    db.execute("update sessions set err='delivery'")
    db.execute("insert into issues(kind,subject) values('stalled',?)", (sid,))
    db.commit()
    assert start()
    db.execute("update incidents set started=unixepoch()-301 where resolved is null")
    for _ in range(5):
        db.execute("update sessions set err='delivery'")
    db.commit()
    assert not start()
    assert db.execute("select covered from incidents where kind='delivery' and resolved is null").fetchone() == (1,)
    print("PASS: early stall covers a later retry threshold")
