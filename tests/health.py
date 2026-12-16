"""Check the actual daemon on a private, offline fixture."""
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

    assert run("status").returncode == 0
    db = sqlite3.connect(root / "state.db")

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
