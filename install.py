"""Install or roll back a per-user macOS LaunchAgent. Python 3.11+."""

import argparse
import datetime
import hashlib
import json
import os
import plistlib
import re
import shlex
import shutil
import subprocess as sp
import sys
import tempfile
import tomllib
from pathlib import Path

home = Path.home()
root = home / "Library/Application Support/codex-hindsight-bridge"
config = root / "config.json"
label = "io.github.wbe7.codex-hindsight-bridge"
service = f"gui/{os.getuid()}"
plist = home / "Library/LaunchAgents" / f"{label}.plist"
binary = home / ".local/bin/codex-hindsight-bridge"
cod = home / ".codex"
hooks = cod / "hooks.json"
prefs = cod / "config.toml"
connector = home / ".hindsight/coding-agent.json"
originals = (hooks, prefs, connector)
backup = root / "backup"


def write(p, data, mode=0o600):
    with tempfile.NamedTemporaryFile(dir=p.parent, delete=False) as f:
        f.write(data)
    os.chmod(f.name, mode)
    os.replace(f.name, p)


def digest(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def states(cli):
    with tempfile.TemporaryDirectory() as cwd:
        proc = sp.Popen(
            [cli, "app-server"],
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            stderr=sp.DEVNULL,
            text=True,
            cwd=cwd,
        )
        try:
            requests = [
                (
                    "initialize",
                    {
                        "clientInfo": {"name": "bridge-install", "version": "1.0"},
                        "capabilities": {"experimentalApi": True},
                    },
                ),
                ("hooks/list", {"cwds": [cwd]}),
            ]
            for i, (method, params) in enumerate(requests):
                proc.stdin.write(
                    json.dumps(dict(method=method, id=i, params=params)) + "\n"
                )
                proc.stdin.flush()
                for line in proc.stdout:
                    res = json.loads(line)
                    if res.get("id") == i:
                        if "error" in res:
                            raise RuntimeError("Cannot inspect hooks")
                        break
                else:
                    raise RuntimeError("Codex closed")
            return {h["key"]: h for h in res["result"]["data"][0]["hooks"]}
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def run(*args):
    sp.run([str(x) for x in args], check=True)


def rollback():
    installed = json.loads((backup / "installed.json").read_text())
    if any(digest(p) != installed[p.name] for p in originals):
        sys.exit(
            "Settings changed after installation. Merge backups manually to avoid overwriting newer changes."
        )
    run("launchctl", "bootout", service + "/" + label)
    for p in originals:
        write(p, (backup / p.name).read_bytes())
    plist.unlink()
    print(
        "Original hooks restored. State and Keychain retained. Check cursor compatibility before resuming chats."
    )


def install(args):
    if sys.platform != "darwin" or os.getuid() == 0:
        sys.exit("Run as a macOS user")
    if config.exists() and (backup / "installed.json").exists():
        run(binary, "doctor")
        print("Already installed. No changes.")
        return
    if any(p.exists() for p in [binary, plist, backup]):
        sys.exit("Existing installation or backup. Inspect before continuing.")
    h = json.loads(connector.read_text())
    hc = h["harnesses"]["codex"]
    if (
        hc.get("dynamicBankId", True)
        or hc.get("autoSeed", True)
        or hc.get("manageBankConfig", True)
        or h.get("paths")
        or h.get("banks")
    ):
        sys.exit(
            "Requires a single static bank, autoSeed and manageBankConfig disabled."
        )
    data = json.loads(hooks.read_text())
    changes = {}
    for event, mode, key, script in [
        ("SessionStart", "start", "session_start", "codex-sessionstart-hook.js"),
        ("UserPromptSubmit", "prompt", "user_prompt_submit", "codex-hook.js"),
        ("Stop", "stop", "stop", "codex-stop-hook.js"),
    ]:
        matches = []
        for i, group in enumerate(data["hooks"][event]):
            for j, hook in enumerate(group["hooks"]):
                cmd = shlex.split(hook.get("command", ""))
                if (
                    len(cmd) == 2
                    and Path(cmd[0]).name == "node"
                    and Path(cmd[1]) == home / ".hindsight/coding-agents/dist" / script
                ):
                    matches.append((f"{hooks}:{key}:{i}:{j}", hook))
        if len(matches) != 1:
            sys.exit("Expected one official hook per event")
        k, entry = matches[0]
        entry["command"] = shlex.quote(str(binary)) + " hook " + mode
        changes[k] = entry["command"]
    if not args.confirm:
        sys.exit(
            "Review the three hook commands, then pass --confirm to register them: "
            + str(changes)
        )
    if not args.node:
        sys.exit("Specify --node")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    backup.mkdir(mode=0o700)
    for p in originals:
        write(backup / p.name, p.read_bytes())
    binary.parent.mkdir(parents=True, exist_ok=True)
    write(binary, args.binary.read_bytes(), 0o700)
    logs = home / "Library/Logs/codex-hindsight-bridge"
    logs.mkdir(mode=0o700, exist_ok=True)
    plist.parent.mkdir(parents=True, exist_ok=True)
    agent = dict(
        Label=label,
        ProgramArguments=[str(binary), "daemon"],
        RunAtLoad=True,
        KeepAlive=True,
        ThrottleInterval=10,
        ProcessType="Background",
        StandardErrorPath=str(logs / "errors.log"),
    )
    write(plist, plistlib.dumps(agent))
    cfg = dict(
        node=args.node,
        dist=str(home / ".hindsight/coding-agents/dist"),
        sessions=str(cod / "sessions"),
        bank=hc["bankId"],
        url=h["apiUrl"].rstrip("/"),
        token_file=str(args.token),
        keychain=True,
        tags=list(
            dict.fromkeys(hc.get("retainTags", []) + ["source:chat", "harness:codex"])
        ),
    )

    def cutoff():
        now = datetime.datetime.now(datetime.timezone.utc)
        cfg.update(
            epoch=int(now.timestamp()),
            since=now.isoformat(timespec="milliseconds").replace("+00:00", "Z"),
        )
        write(config, json.dumps(cfg, indent=2).encode())

    cutoff()
    run(binary, "keychain")
    # Check API credentials without initializing the production cursor binding.
    run(binary, "check-api")
    text = prefs.read_text()
    old = tomllib.loads(text)["hooks"]["state"]
    if any(not old.get(k, {}).get("enabled") for k in changes):
        sys.exit("Existing hooks must be enabled")
    if args.resume:
        cfg["resume_after"] = json.loads(args.resume.read_text())
    if any(digest(p) != digest(backup / p.name) for p in originals):
        sys.exit("Configuration changed, aborting")
    cutoff()
    hc["retainSessions"] = False
    try:
        write(connector, json.dumps(h, indent=2, ensure_ascii=False).encode())
        write(hooks, json.dumps(data, indent=2).encode())
        new = states(args.cli)
        for k, cmd in changes.items():
            if new[k]["command"] != cmd:
                raise RuntimeError("unexpected hook command")
            pat = (
                r'(\[hooks\.state\."'
                + re.escape(k)
                + r'"\]\s*trusted_hash\s*=\s*")[^"]+'
            )
            text, n = re.subn(pat, lambda m: m[1] + new[k]["currentHash"], text)
            if n != 1:
                raise RuntimeError("unexpected config format")
        tomllib.loads(text)
        write(prefs, text.encode())
        active = states(args.cli)
        if any(active[k]["trustStatus"] != "trusted" for k in changes):
            raise RuntimeError("hook review required")
        run("launchctl", "bootstrap", service, plist)
    except BaseException:
        for p in originals:
            write(p, (backup / p.name).read_bytes())
        raise
    write(
        backup / "installed.json",
        json.dumps({p.name: digest(p) for p in originals}).encode(),
    )
    print("LaunchAgent registered, three hook commands verified")


if __name__ == "__main__":
    os.umask(0o077)
    p = argparse.ArgumentParser()
    p.add_argument("--confirm", action="store_true")
    p.add_argument("--rollback", action="store_true")
    p.add_argument("--cli", default=shutil.which("codex"))
    p.add_argument("--token", type=Path, default=home / ".hindsight/codex-launch/token")
    p.add_argument("--node", default=shutil.which("node"))
    p.add_argument(
        "--binary",
        type=Path,
        default=Path(__file__).resolve().parent / "target/release" / binary.name,
    )
    p.add_argument(
        "--resume",
        type=Path,
        help="reviewed mapping of absolute rollout paths to first new timestamps",
    )
    a = p.parse_args()
    if a.rollback:
        rollback()
    else:
        install(a)
