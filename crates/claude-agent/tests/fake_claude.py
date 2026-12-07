#!/usr/bin/env python3
"""Stand-in for `claude` speaking stream-json + control requests. Behaviour by user text:
  'tools'  -> can_use_tool, hook_callback, mcp_message (init, list, call), elicitation, unknown
  'cancel' -> can_use_tool then control_cancel_request
  'fail'   -> error result and exit 3
  other    -> echo as assistant text
Every completed turn emits assistant + result. Exits 0 when stdin closes."""
import json, sys

def out(v):
    sys.stdout.write(json.dumps(v) + "\n"); sys.stdout.flush()

def read():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

def ask(req_id, request, want=None):
    out({"type": "control_request", "request_id": req_id, "request": request})

def collect(ids):
    got = {}
    while set(ids) - set(got):
        r = read()
        if r is None: sys.exit(0)
        if r["type"] == "control_response": got[r["response"]["request_id"]] = r["response"]
    return got

out({"type": "keep_alive"})
init = None
while True:
    m = read()
    if m is None: break
    if m["type"] == "control_request":
        sub = m["request"]["subtype"]
        if sub == "initialize":
            init = m["request"]
            out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {"commands": [{"name": "x"}], "models": [], "account": {"email": "e"}, "echo": init}}})
        elif sub in ("interrupt", "set_permission_mode", "set_model", "mcp_status", "stop_task", "background_tasks", "rewind_files", "mcp_set_servers"):
            resp = {"got": m["request"]}
            if sub == "mcp_status": resp = {"mcpServers": [{"name": "tools", "status": "connected"}]}
            if sub == "background_tasks": resp = {}
            out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": resp}})
        else:
            out({"type": "control_response", "response": {"subtype": "error", "request_id": m["request_id"], "error": "nope: " + sub}})
        continue
    if m["type"] != "user": continue
    content = m["message"]["content"]
    text = content if isinstance(content, str) else content[0]["text"]
    out({"type": "system", "subtype": "init", "session_id": "sess-1", "tools": ["Bash"], "mcp_servers": [], "slash_commands": [], "skills": [], "model": "m", "permissionMode": "default", "cwd": "/", "apiKeySource": "none", "claude_code_version": "9", "output_style": "default", "future": 1})
    got = {}
    if text == "tools":
        ask("c1", {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "tu1", "permission_suggestions": [{"type": "addRules"}]})
        ask("c2", {"subtype": "hook_callback", "callback_id": "hook_0", "input": {"hook_event_name": "PreToolUse", "tool_name": "Bash"}, "tool_use_id": "tu1"})
        ask("c3", {"subtype": "mcp_message", "server_name": "tools", "message": {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}})
        ask("c4", {"subtype": "mcp_message", "server_name": "tools", "message": {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}})
        ask("c5", {"subtype": "mcp_message", "server_name": "tools", "message": {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "add", "arguments": {"a": 2, "b": 3}}}})
        ask("c6", {"subtype": "mcp_message", "server_name": "tools", "message": {"jsonrpc": "2.0", "method": "notifications/initialized"}})
        ask("c7", {"subtype": "elicitation", "mcp_server_name": "srv", "message": "pick", "requested_schema": {}})
        ask("c8", {"subtype": "hook_callback", "callback_id": "hook_99", "input": {}})
        ask("c9", {"subtype": "teleport", "x": 1})
        got = collect(["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9"])
    elif text == "cancel":
        ask("k1", {"subtype": "can_use_tool", "tool_name": "Write", "input": {}, "tool_use_id": "tu2"})
        out({"type": "control_cancel_request", "request_id": "k1"})
        got = collect(["k1"])
    if text == "fail":
        out({"type": "result", "subtype": "error_during_execution", "is_error": True, "errors": ["boom", "bang"], "duration_ms": 1, "num_turns": 1, "session_id": "sess-1"})
        sys.exit(3)
    out({"type": "assistant", "message": {"id": "msg1", "role": "assistant", "model": "m", "content": [{"type": "text", "text": json.dumps(got, sort_keys=True) if got else "echo:" + text}, {"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "ls"}}], "usage": {"input_tokens": 1}}, "parent_tool_use_id": None, "uuid": "u1", "session_id": "sess-1"})
    out({"type": "system", "subtype": "brand_new_subtype", "x": 1})
    out({"type": "totally_new_type", "y": 2})
    out({"type": "result", "subtype": "success", "is_error": False, "result": "ok", "duration_ms": 5, "num_turns": 1, "total_cost_usd": 0.01, "session_id": "sess-1", "modelUsage": {}})
