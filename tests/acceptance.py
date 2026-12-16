"""Black-box protocol checks using synthetic, temporary data and a loopback API."""

import http.server
import json
import os
import pathlib
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid

P = pathlib.Path
binary = P(__file__).resolve().parents[1] / "target/release/codex-hindsight-bridge"
posts = []
status = "completed"
fail = 0
doc = ""


class Handler(http.server.BaseHTTPRequestHandler):
    def reply(self, body, code=200):
        self.send_response(code)
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_POST(self):
        global fail
        assert self.path.endswith("/memories")
        b = json.loads(self.rfile.read(int(self.headers["content-length"])))
        posts.append(b)
        if fail:
            self.reply({}, fail)
            fail = 0
            return
        self.reply({"operation_id": b["operation_id"]})

    def do_GET(self):
        if "/documents/" in self.path:
            self.reply({"original_text": doc})
        elif "/operations/" in self.path:
            self.reply({"status": status})
        else:
            self.reply({"config": {"store_document_text": True}})

    def log_message(self, *args):
        pass


with (
    tempfile.TemporaryDirectory() as tmp,
    http.server.HTTPServer(("127.0.0.1", 0), Handler) as srv,
):
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    root = P(tmp)
    token = root / "token"
    token.write_text("synthetic")
    token.chmod(0o600)
    (root / "config.json").write_text(
        json.dumps(
            dict(
                url="http://127.0.0.1:" + str(srv.server_port),
                bank="synthetic",
                sessions=tmp,
                since="2026-01-01",
                epoch=0,
                token_file=str(token),
                tags=["source:chat"],
            )
        )
    )

    def run(*a, check=True):
        return subprocess.run(
            [binary, *a],
            env=dict(os.environ, BRIDGE_HOME=tmp),
            capture_output=True,
            check=check,
        )

    run("status")
    db = sqlite3.connect(root / "state.db")
    sid = str(uuid.uuid4())
    path = root / f"rollout-{sid}.jsonl"

    def add(ty, **payload):
        with path.open("a") as f:
            f.write(
                json.dumps(
                    dict(type=ty, timestamp="2026-02-01T12:00:00.000Z", payload=payload)
                )
                + "\n"
            )

    def answer(i):
        add(
            "response_item",
            type="message",
            role="assistant",
            phase="final_answer",
            content=[dict(type="output_text", text=f"answer {i}")],
        )

    def tick():
        db.execute("update jobs set next=0")
        db.commit()
        run("tick", path)

    add("session_meta", id=sid, source="vscode", cli_version="0.177.1")
    add(
        "event_msg",
        type="item_completed",
        item=dict(type="UserMessage", content=[dict(type="text", text="test")]),
    )
    for t in [
        "function_call",
        "function_call_output",
        "custom_tool_call",
        "custom_tool_call_output",
        "reasoning",
        "unknown",
    ]:
        add("response_item", type=t, content="DO_NOT_SEND")
    answer(0)
    fail = 429
    tick()
    assert b"detail=http-429" in run("history").stdout
    fail = 500
    tick()
    assert b"attention=false" in run("status").stdout
    tick()
    assert db.execute("select detail,observations,resolved is not null,notified from incidents where kind='delivery'").fetchone() == ("http-500",2,1,None)
    assert (
        len(posts) == 3
        and posts[0] == posts[1] == posts[2]
        and "DO_NOT_SEND" not in str(posts)
    )
    assert len(posts[0]["items"][0]["content"].splitlines()) == 2
    status = "pending"
    tick()
    answer(1)
    tick()
    assert len(posts) == 3
    status = "completed"
    tick()
    tick()
    tick()
    for i in range(2, 10):
        answer(i)
        tick()
        tick()
        tick()
    assert len(posts) == 12 and len({b["operation_id"] for b in posts}) == 10
    for i, b in enumerate(posts[3:], 1):
        item = b["items"][0]
        assert (
            item["update_mode"] == "append"
            and item["document_id"] == "conversation:" + sid
        )
        assert json.loads(item["content"])["content"] == f"answer {i}"
    add("response_item", type="function_call", name="DO_NOT_SEND")
    tick()
    assert len(posts) == 12
    def assistant(text):
        add("response_item", type="message", role="assistant", phase="commentary",
            content=[dict(type="output_text", text=text)])

    hidden = ("<heartbeat><automation_id>DO_NOT_SEND</automation_id>"
              "<decision>DONT_NOTIFY</decision><message>Useful</message></heartbeat>")
    assistant('::browser-complete{title="DO_NOT_SEND"}')
    assistant(hidden)
    tick()
    tick()
    assert len(posts) == 12
    assert db.execute("select pos,unknown from sessions").fetchone() == (path.stat().st_size, 0)
    assistant(hidden.replace("DONT_NOTIFY", "NOTIFY"))
    assistant("Result\n<oai-mem-citation><citation_entries>DO_NOT_SEND</citation_entries></oai-mem-citation>")
    tick()
    tick()
    tick()
    assert len(posts) == 13 and "DO_NOT_SEND" not in str(posts)
    item = posts[-1]["items"][0]
    assert item["update_mode"] == "append" and item["document_id"] == "conversation:" + sid
    assert [json.loads(line)["content"] for line in item["content"].splitlines()] == ["Useful", "Result"]
    with path.open("a") as f:
        f.write('{"type":"other"')
    tick()
    assert len(posts) == 13
    with path.open("a") as f:
        f.write("}\n")
    answer(10)
    tick()
    doc = posts[-1]["items"][0]["content"]
    status = "not_found"
    tick()
    assert db.execute("select count(*) from jobs").fetchone()[0] == 0
    # Verify against the original payloads, excluding the two rejected attempts.
    clean = "\n".join(p["items"][0]["content"] for p in posts[2:])
    before = len(posts)
    doc = clean
    assert b" ok" in run("audit", sid).stdout
    doc = clean + "\n" + clean.splitlines()[0]
    assert b"duplicate" in run("audit", sid, check=False).stdout
    doc = "\n".join(clean.splitlines()[1:])
    assert b"missing" in run("audit", sid, check=False).stdout
    assert b"issue=integrity" in run("stats").stdout
    doc = "\n".join(reversed(clean.splitlines()))
    assert b"order-or-extra" in run("audit", sid, check=False).stdout
    doc = clean
    run("audit", sid)
    assert b"issue=integrity" not in run("status").stdout
    assert len(posts) == before

    # Trigger the scheduled GET with real SQLite state. No manual audit command.
    db.execute("update audits set due=0, result='waiting'")
    db.execute("insert into issues(kind,subject) values ('schema',?)", (sid,))
    db.commit()
    daemon = subprocess.Popen([binary, "daemon"], env=dict(os.environ, BRIDGE_HOME=tmp))
    try:
        for _ in range(100):
            if db.execute("select generation from scan_pass").fetchone():
                break
            time.sleep(.05)
        assert db.execute("select result from audits").fetchone() == ("ok",)
        assert not db.execute("select 1 from issues where kind='schema'").fetchone()
        assert len(posts) == before
    finally:
        daemon.terminate()
        daemon.wait(timeout=5)

    # A malformed row must stop before advancing the cursor, even in a mixed batch.
    pos = path.stat().st_size
    answer("first")
    good_end = path.stat().st_size
    for stamp, block, phase in [
        ("", dict(type="text", text="lost"), "final_answer"),
        ("2026-02-01", dict(type="output_text_v2", value="lost"), "final_answer"),
        ("2026-02-01", dict(type="text", text="lost"), "future_phase"),
    ]:
        with path.open("a") as f:
            f.write(json.dumps(dict(timestamp=stamp, type="response_item", payload=dict(
                type="message", role="assistant", phase=phase, content=[block]))) + "\n")
        assert run("tick", path, check=False).returncode
        assert db.execute("select pos from sessions").fetchone() == (pos,)
        assert b"issue=transcript" in run("status").stdout
        assert len(posts) == before
        with path.open("r+b") as f:
            f.truncate(good_end)
    user = dict(type="UserMessage", content=[dict(type="local_image", path="ignored"),
                                             dict(type="image", url="ignored"),
                                             dict(type="text",text="second")])
    add("future_event",type="item_completed",item=user)
    assert run("tick",path,check=False).returncode
    assert db.execute("select pos from sessions").fetchone() == (pos,)
    assert len(posts) == before
    with path.open("r+b") as f:
        f.truncate(good_end)
    status="completed"
    add("event_msg",type="item_completed",item=user)
    tick()
    tick()
    tick()
    assert len(posts)==before+1
    recovered = posts[-1]["items"][0]["content"]
    assert [json.loads(row)["content"] for row in recovered.splitlines()]==["answer first","second"]
    before=len(posts)
    add("unrelated_technical_event", role="assistant", type="future_status")
    add("response_item", role="assistant", type="function_call", content="DO_NOT_SEND")
    tick()
    assert b"issue=transcript" not in run("status").stdout
    assert b"issue=schema" not in run("status").stdout
    assert len(posts) == before
    print("PASS: automatic audit, schema migration, cursor safety and recovery")

    # A slow prior job must never be resubmitted or bypassed.
    status = "pending"
    answer("slow")
    tick()
    db.execute("update timing set started=unixepoch()-1801")
    for i in range(6):
        assistant(f"progress {i}")
        tick()
    assert b"issue=stalled" in run("status").stdout
    answer("final")
    tick()
    assert len(posts) == before + 1
    status = "completed"
    for _ in range(6):
        tick()
    assert b"issue=stalled" not in run("status").stdout
    assert b"merged=5" in run("stats").stdout
    assert len(posts) == before + 3
    lines = posts[-2]["items"][0]["content"].splitlines()
    assert [json.loads(x)["content"] for x in lines] == [f"progress {i}" for i in range(6)]
    assert json.loads(posts[-1]["items"][0]["content"])["content"] == "answer final"
    assert db.execute("select pos,confirmed from sessions").fetchone() == (path.stat().st_size,)*2
    print("PASS: integrity, 30 min stall, no replay, 6 progress updates in 1 append")
    answer(11)
    tick()
    status = "failed"
    tick()
    answer(12)
    tick()
    assert db.execute("select state from jobs order by n").fetchall() == [
        ("blocked",),
        ("ready",),
    ]
    assert b"attention=true" in run("status").stdout
    assert b"incident=blocked" in run("history").stdout
    path.write_text("{}\n")
    assert run("tick", path, check=False).returncode != 0
    assert b"issue=transcript" in run("status").stdout
    print(
        "PASS: retries, ordered deltas, restart, 10 turns, partial line, reconciliation, failure isolation, truncation"
    )
    srv.shutdown()
