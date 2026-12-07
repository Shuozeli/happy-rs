#!/usr/bin/env python3
"""Scriptable fake ACP agent (newline-delimited JSON-RPC over stdio).

Usage: fake_acp_agent.py <scenario.json> [received.log]

The scenario drives the replies:
  {"startup": [step...],                      # before reading anything (noise, exit, ...)
   "initialize": [reply, reply, ...],         # one per initialize attempt (last one repeats)
   "session_new": [reply, ...],
   "prompts": [[step...], [step...]],         # one script per session/prompt
   "set_config_option": reply, "set_mode": reply, "set_model": reply,
   "counter_file": path,                      # share the prompt index across processes
   "on_cancel": [step...]}
reply = {"result": ...} | {"error": {...}} | {"exit": code} | {"steps": [step...], "result": ...}
step  = {"notify": update} | {"notify_raw": params} | {"raw": "text"} | {"stderr": "text"}
      | {"sleep": ms} | {"request_permission": params} | {"respond": result}
      | {"error": {...}} | {"exit": code} | {"request": {"method": m, "params": p}}
Every received message (and every response to the agent's own requests) is appended to the
log as one JSON line.
"""
import json
import signal
import sys
import time

scenario = json.load(open(sys.argv[1]))
log = open(sys.argv[2], "a") if len(sys.argv) > 2 else None
SESSION = scenario.get("session_id", "sess-1")
counters = {}
next_req = [1000]
pending_prompt = []


def record(obj):
    if log:
        log.write(json.dumps(obj, sort_keys=True) + "\n")
        log.flush()


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def read_msg():
    while True:
        line = sys.stdin.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        record({"recv": msg})
        return msg


def wait_response(req_id):
    """Read until the response to our request arrives; queue anything else."""
    while True:
        msg = read_msg()
        if msg is None:
            sys.exit(0)
        if "method" not in msg and msg.get("id") == req_id:
            return msg
        handle(msg)


def run_steps(steps, req_id=None):
    for s in steps:
        if "notify" in s:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": SESSION, "update": s["notify"]}})
        elif "notify_raw" in s:
            send({"jsonrpc": "2.0", "method": "session/update", "params": s["notify_raw"]})
        elif "raw" in s:
            sys.stdout.write(s["raw"] + "\n")
            sys.stdout.flush()
        elif "stderr" in s:
            sys.stderr.write(s["stderr"])
            sys.stderr.flush()
        elif "sleep" in s:
            time.sleep(s["sleep"] / 1000.0)
        elif "request_permission" in s:
            rid = next_req[0]
            next_req[0] += 1
            params = dict(s["request_permission"])
            params.setdefault("sessionId", SESSION)
            send({"jsonrpc": "2.0", "id": rid, "method": "session/request_permission", "params": params})
            wait_response(rid)
        elif "request" in s:
            rid = next_req[0]
            next_req[0] += 1
            send({"jsonrpc": "2.0", "id": rid, "method": s["request"]["method"], "params": s["request"].get("params", {})})
            wait_response(rid)
        elif "respond" in s:
            send({"jsonrpc": "2.0", "id": req_id, "result": s["respond"]})
        elif "error" in s:
            send({"jsonrpc": "2.0", "id": req_id, "error": s["error"]})
        elif "exit" in s:
            sys.exit(s["exit"])


def reply(req_id, r):
    if r is None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        return
    if "steps" in r:
        run_steps(r["steps"], req_id)
    if "exit" in r:
        sys.exit(r["exit"])
    if "error" in r:
        send({"jsonrpc": "2.0", "id": req_id, "error": r["error"]})
    elif "result" in r:
        send({"jsonrpc": "2.0", "id": req_id, "result": r["result"]})


def nth(key):
    seq = scenario.get(key)
    cf = scenario.get("counter_file")
    if cf and key == "prompts":
        # Shared across agent processes (a model switch restarts the agent).
        try:
            i = int(open(cf).read() or "0")
        except (OSError, ValueError):
            i = 0
        open(cf, "w").write(str(i + 1))
    else:
        i = counters.get(key, 0)
        counters[key] = i + 1
    if isinstance(seq, list):
        if not seq:
            return None
        return seq[min(i, len(seq) - 1)]
    return seq


def handle(msg):
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize":
        reply(rid, nth("initialize") or {"result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        reply(rid, nth("session_new") or {"result": {"sessionId": SESSION}})
    elif method == "session/prompt":
        steps = nth("prompts") or [{"respond": {"stopReason": "end_turn"}}]
        run_steps(steps, rid)
    elif method in ("session/set_config_option", "session/set_mode", "session/set_model"):
        reply(rid, scenario.get(method.split("/")[1]) or {"result": {}})
    elif method == "session/cancel":
        run_steps(scenario.get("on_cancel", []))
    elif rid is not None and method is not None:
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}})


def on_term(signum, frame):
    """Keep reading for a moment so lines written right before SIGTERM (dispose's
    session/cancel) are logged deterministically, then exit."""
    import os
    import threading
    threading.Timer(0.3, lambda: os._exit(0)).start()


signal.signal(signal.SIGTERM, on_term)
if scenario.get("record_env"):
    import os
    record({"env": {k: os.environ.get(k) for k in scenario["record_env"]}, "argv": sys.argv[3:]})
run_steps(scenario.get("startup", []))
while True:
    m = read_msg()
    if m is None:
        break
    handle(m)
