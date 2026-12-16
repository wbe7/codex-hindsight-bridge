"""Check the actual daemon on a private, offline fixture."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

binary = (Path(__file__).resolve().parents[1] / "target/release/codex-hindsight-bridge").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    env = dict(os.environ, BRIDGE_HOME=tmp)
    sessions = root / "sessions"
    sessions.mkdir()
    dist = root / "coding-agents/dist"
    dist.mkdir(parents=True)
    url = "http://127.0.0.1:1"
    config = dict(url=url, bank="demo", since="2026", epoch=0, sessions=str(sessions), dist=str(dist))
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

    def check(bad):
        connector.write_text(json.dumps(dict(apiUrl=url, harnesses=dict(codex=hc))))
        (root / "hooks.json").write_text(json.dumps(dict(hooks=hooks)))
        daemon = subprocess.Popen([binary, "daemon"], env=env)
        try:
            for _ in range(50):
                time.sleep(0.1)
                assert daemon.poll() is None
                if (root / "run.sock").exists():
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
    del hooks["Stop"]
    check(True)
    print("PASS: hook disappearance, second writer and recovery")
