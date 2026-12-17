# A scripted ACP agent that speaks the parts of the protocol the real
# products (Claude Code through `claude-code-acp`, Gemini CLI through
# `gemini --acp`) use beyond a plain text turn: a permission request for a
# tool call, `tool_call` and `tool_call_update` reports, a thought chunk, a
# plan, the session usage extension (`usage_update` and the `usage` a prompt
# response carries), and `authenticate` before `session/new`. Petri's own
# test data (`crates/fabro/acceptance/testdata/fake_acp_agent.py` is Fabro's
# copy and stays as pinned).
#
# `ACP_MODE` selects the script:
#   tools (default)  one prompt turn: a thought, a plan, an `edit` tool call
#                    that asks permission (allowed: the file is written and
#                    the call completes; rejected: the call fails), a `read`
#                    tool call that never asks, a usage update, the answer
#                    text, and a prompt response with usage.
#   hold             the answer text and a usage update, then the prompt is
#                    held open, as an adapter waiting on background work it
#                    lost track of does: only `session/cancel` answers it,
#                    with `cancelled` (with `ACP_IGNORE_CANCEL` set, never).
#   silent           the prompt is held open with no answer text; a
#                    cancellation is answered with `cancelled`.
#   slow_tool        a tool call runs silently for `ACP_TOOL_SECONDS`
#                    (default 1.5) before it completes and the turn ends
#                    with its answer.
#   auth             `session/new` is refused with `auth_required` until the
#                    client authenticates with the advertised API-key
#                    method; then a plain text turn.
#
# Records, each written when the variable is set:
#   ACP_PERMISSION          the `result` of the permission answer, as JSON
#   ACP_AUTH_RECORD         the `methodId` the client authenticated with
#   ACP_ENV_RECORD          the agent's values of ACP_ENV_RECORD_KEYS, as JSON
#   ACP_SESSION_NEW_PARAMS  the `session/new` params, as JSON
#   ACP_WRITE_PATH          the file the edit tool writes (default hello.txt)
#
# `ACP_MODEL`, when set, is the model the session reports: `initialize`
# names the agent and `session/new` answers with `models.currentModelId`
# and the `model` and `thought_level` configuration options, as Codex and
# Antigravity do. The `model` option offers `ACP_MODEL` and `other`
# ("Other"); `session/set_config_option` switches it and answers with the
# options again. With `ACP_MODEL_LEGACY` set, `session/new` answers with the
# older model API alone (`models`, offering `ACP_MODEL[high]` and
# `other[high]`), switched by `session/set_model`. With `ACP_MODEL_REFUSE`
# set, either switch is refused; so is a model the agent does not offer.
# `ACP_MODEL_ALIAS=name=value` resolves `name` to the offered `value`, as
# Claude Code's adapter resolves a full model id onto an alias row. `ACP_SET_MODEL_RECORD` records the method
# and params of the switch, as JSON.
import json
import os
import sys

session_id = "sess-1"
authenticated = False

if os.environ.get("ACP_ENV_RECORD"):
    keys = [
        key.strip()
        for key in os.environ.get(
            "ACP_ENV_RECORD_KEYS",
            "ANTHROPIC_API_KEY,GEMINI_API_KEY,OPENAI_API_KEY,AGENT_KEY",
        ).split(",")
        if key.strip()
    ]
    snapshot = {key: os.environ[key] for key in keys if key in os.environ}
    with open(os.environ["ACP_ENV_RECORD"], "w", encoding="utf-8") as record:
        record.write(json.dumps(snapshot, sort_keys=True))
    # The value reaches the agent's own output too: Petri masks it there.
    for key, value in snapshot.items():
        print(f"{key}={value}", file=sys.stderr, flush=True)


def send(message):
    print(json.dumps(message), flush=True)


def respond(message, result):
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})


def update(body):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": body},
    })


def text_chunk(kind, text):
    update({"sessionUpdate": kind, "content": {"type": "text", "text": text}})


def record(variable, value):
    if os.environ.get(variable):
        with open(os.environ[variable], "w", encoding="utf-8") as file:
            file.write(value)


def tools_turn(message):
    text_chunk("agent_thought_chunk", "I should write the file, then read the readme.")
    update({
        "sessionUpdate": "plan",
        "entries": [
            {"content": "Write hello.txt", "priority": "high", "status": "in_progress"},
            {"content": "Read README", "priority": "low", "status": "pending"},
        ],
    })
    path = os.environ.get("ACP_WRITE_PATH", "hello.txt")
    content = "hello from acp\n"
    update({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-1",
        "title": "Write hello.txt",
        "kind": "edit",
        "status": "pending",
        "rawInput": {"path": path, "content": content},
    })
    send({
        "jsonrpc": "2.0",
        "id": "permission-1",
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "call-1", "title": "Write hello.txt", "kind": "edit"},
            "options": [
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "always", "name": "Allow always", "kind": "allow_always"},
            ],
        },
    })
    answer = json.loads(sys.stdin.readline())
    result = answer.get("result", {})
    record("ACP_PERMISSION", json.dumps(result, separators=(",", ":")))
    outcome = result.get("outcome", {})
    allowed = outcome.get("outcome") == "selected" and outcome.get("optionId") in ("once", "always")
    if allowed:
        parent = os.path.dirname(path)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, "w", encoding="utf-8") as file:
            file.write(content)
        update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": f"wrote {path}"}}],
            "rawOutput": {"bytes": len(content)},
        })
    else:
        update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "failed",
            "rawOutput": "permission denied",
        })
    # A read the agent treats as safe: it runs without asking.
    update({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-2",
        "title": "Read README",
        "kind": "read",
        "status": "in_progress",
    })
    update({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-2",
        "status": "completed",
        "rawOutput": "# readme",
    })
    update({
        "sessionUpdate": "usage_update",
        "used": 1200,
        "size": 200000,
        "cost": {"amount": 0.0125, "currency": "USD"},
    })
    text_chunk("agent_message_chunk", "done")
    respond(message, {
        "stopReason": "end_turn",
        "usage": {
            "totalTokens": 182,
            "inputTokens": 100,
            "outputTokens": 50,
            "thoughtTokens": 5,
            "cachedReadTokens": 20,
            "cachedWriteTokens": 7,
        },
    })


def hold_turn(message, answer):
    if answer:
        text_chunk("agent_message_chunk", "done")
        update({
            "sessionUpdate": "usage_update",
            "used": 900,
            "size": 200000,
            "cost": {"amount": 0.01, "currency": "USD"},
        })
    for line in sys.stdin:
        held = json.loads(line)
        if held.get("method") == "session/cancel":
            record("ACP_CANCEL_RECORD", "session/cancel")
            if not os.environ.get("ACP_IGNORE_CANCEL"):
                respond(message, {"stopReason": "cancelled"})
                return


def slow_tool_turn(message):
    import time
    update({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-slow",
        "title": "Run the tests",
        "kind": "execute",
        "status": "in_progress",
    })
    time.sleep(float(os.environ.get("ACP_TOOL_SECONDS", "1.5")))
    update({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-slow",
        "status": "completed",
        "rawOutput": "ok",
    })
    text_chunk("agent_message_chunk", "tested")
    respond(message, {"stopReason": "end_turn"})


def config_options(current):
    model = os.environ.get("ACP_MODEL")
    return [
        {"id": "model", "name": "Model", "category": "model", "type": "select",
         "currentValue": current,
         "options": [{"value": model, "name": "Scripted " + model},
                     {"value": "other", "name": "Other"}]},
        {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
         "currentValue": "high", "options": [{"value": "high", "name": "High"}]},
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
         "currentValue": "agent", "options": []},
    ]


def plain_turn(message):
    for text in ["hello ", "from acp"]:
        text_chunk("agent_message_chunk", text)
    respond(message, {"stopReason": "end_turn"})


mode = os.environ.get("ACP_MODE", "tools")

for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}}
        if os.environ.get("ACP_MODEL"):
            result["agentInfo"] = {"name": "scripted-agent", "version": "1.0"}
        if mode == "auth":
            result["authMethods"] = [
                {"id": "login", "name": "Log in"},
                {
                    "id": "scripted-api-key",
                    "name": "API key",
                    "_meta": {"api-key": {"provider": "scripted"}},
                },
            ]
        respond(message, result)
    elif method == "authenticate":
        method_id = message.get("params", {}).get("methodId")
        record("ACP_AUTH_RECORD", str(method_id))
        if method_id == "scripted-api-key" and os.environ.get("AGENT_KEY"):
            authenticated = True
            respond(message, {})
        else:
            send({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32000, "message": "no key for that method"},
            })
    elif method == "session/new":
        record("ACP_SESSION_NEW_PARAMS", json.dumps(message.get("params", {}), separators=(",", ":")))
        if mode == "auth" and not authenticated:
            send({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32000, "message": "Authentication required"},
            })
            continue
        result = {"sessionId": session_id}
        model = os.environ.get("ACP_MODEL")
        if model:
            result["models"] = {
                "currentModelId": model + "[high]",
                "availableModels": [{"modelId": model + "[high]", "name": model}],
            }
            if os.environ.get("ACP_MODEL_LEGACY"):
                result["models"]["availableModels"].append(
                    {"modelId": "other[high]", "name": "Other"})
            else:
                result["configOptions"] = config_options(model)
        respond(message, result)
    elif method in ("session/set_config_option", "session/set_model"):
        record("ACP_SET_MODEL_RECORD", json.dumps(
            {"method": method, "params": message.get("params", {})}, separators=(",", ":")))
        params = message.get("params", {})
        offered = [model + "[high]", "other[high]"] if method == "session/set_model" else [model, "other"]
        requested = params.get("modelId") if method == "session/set_model" else params.get("value")
        alias, _, target = os.environ.get("ACP_MODEL_ALIAS", "").partition("=")
        if alias and requested == alias:
            requested = target
        if os.environ.get("ACP_MODEL_REFUSE") or requested not in offered:
            send({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32602, "message": "Invalid value for config option model: "
                          + str(requested)},
            })
            continue
        if method == "session/set_model":
            respond(message, {})
        else:
            respond(message, {"configOptions": config_options(requested)})
    elif method == "session/prompt":
        if mode == "tools":
            tools_turn(message)
        elif mode == "hold":
            hold_turn(message, True)
        elif mode == "silent":
            hold_turn(message, False)
        elif mode == "slow_tool":
            slow_tool_turn(message)
        else:
            plain_turn(message)
        break
    elif method == "session/cancel":
        continue
    else:
        send({
            "jsonrpc": "2.0",
            "id": message.get("id"),
            "error": {"code": -32601, "message": "method not found"},
        })
