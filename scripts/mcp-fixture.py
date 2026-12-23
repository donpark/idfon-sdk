#!/usr/bin/env python3
"""Fixture MCP server and stdio drivers for the idfon-mcp end-to-end tests.

Modes:

  server            a minimal newline-delimited JSON-RPC MCP server implementing
                    server/discover, tools/list, tools/call (echo), and
                    subscriptions/listen (acknowledged + one list_changed
                    notification, then idle)

  drive-uds BIN SOCKET  spawn `BIN connect --uds SOCKET` (the daemon relay's
                    local socket) and speak MCP over its stdio, asserting the
                    wire checks

  drive-server IDFON DAEMON_SOCKET PHONE_SOCKET FILES_DIR OUTSIDE_FILE
                    drive `idfon mcp server` as an MCP client, the daemon at
                    PHONE_SOCKET answering its approvals

idfon-core's `scripts/mcp-fixture.py` keeps the `server`/`drive` pair for its
bridge-only test (`scripts/mcp-e2e.sh`).

The server is a fixture, not a full spec implementation, but it follows the
2026-07-28 `_meta` rules (required per-request version/capabilities,
`serverInfo` under `_meta`, the `subscriptions/listen` acknowledgment) so the
tests exercise a conformant counterpart rather than a home-grown shape.
"""

import base64
import json
import os
import select
import subprocess
import sys
import threading
import time

PROTOCOL = "2026-07-28"
UNSUPPORTED_VERSION = -32022
INVALID_PARAMS = -32602

# Reserved `_meta` keys (MCP 2026-07-28, basic/index#_meta).
META_VERSION = "io.modelcontextprotocol/protocolVersion"
META_CLIENT_INFO = "io.modelcontextprotocol/clientInfo"
META_CLIENT_CAPABILITIES = "io.modelcontextprotocol/clientCapabilities"
META_SERVER_INFO = "io.modelcontextprotocol/serverInfo"
META_SUBSCRIPTION_ID = "io.modelcontextprotocol/subscriptionId"


def client_meta():
    """The `_meta` every client request MUST carry."""
    return {
        META_VERSION: PROTOCOL,
        META_CLIENT_INFO: {"name": "idfon-fixture", "version": "0.1.0"},
        META_CLIENT_CAPABILITIES: {},
    }


def server_meta():
    return {META_SERVER_INFO: {"name": "idfon-mcp-fixture", "version": "0.1.0"}}


def meta_error(req, code, message, data=None):
    error = {"code": code, "message": message}
    if data is not None:
        error["data"] = data
    return {"jsonrpc": "2.0", "id": req.get("id"), "error": error}


def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def run_server():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        rid = req.get("id")
        method = req.get("method")
        params = req.get("params") or {}
        if rid is None:
            # Notification; nothing to answer.
            continue
        meta = params.get("_meta") or {}
        # Missing required `_meta` is malformed; wrong version is -32022. Both
        # are the server's decision: the bridge only relays them.
        if META_VERSION not in meta or META_CLIENT_CAPABILITIES not in meta:
            send(
                meta_error(
                    req,
                    INVALID_PARAMS,
                    "missing required _meta fields (protocolVersion, clientCapabilities)",
                )
            )
            continue
        version = meta.get(META_VERSION)
        if version != PROTOCOL:
            send(
                meta_error(
                    req,
                    UNSUPPORTED_VERSION,
                    "Unsupported protocol version",
                    {"supported": [PROTOCOL], "requested": version},
                )
            )
            continue
        if method == "server/discover":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {
                        "resultType": "complete",
                        "supportedVersions": [PROTOCOL],
                        "capabilities": {"tools": {}},
                        "_meta": server_meta(),
                    },
                }
            )
        elif method == "tools/list":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {
                        "resultType": "complete",
                        "tools": [
                            {
                                "name": "echo",
                                "description": "echo a string",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {"text": {"type": "string"}},
                                    "required": ["text"],
                                },
                            }
                        ],
                        "_meta": server_meta(),
                    },
                }
            )
        elif method == "tools/call":
            arguments = params.get("arguments") or {}
            send(
                {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": str(arguments.get("text", ""))}],
                        "_meta": server_meta(),
                    },
                }
            )
        elif method == "subscriptions/listen":
            # Streaming request. The server MUST acknowledge first, then it MAY
            # stream notifications the client asked for; all carry the
            # subscription id in `_meta`. Stay open (no result) until the peer
            # closes the stream.
            requested = params.get("notifications") or {}
            acknowledged = {k: requested[k] for k in ("toolsListChanged",) if requested.get(k)}
            send(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/subscriptions/acknowledged",
                    "params": {
                        "_meta": {META_SUBSCRIPTION_ID: rid},
                        "notifications": acknowledged,
                    },
                }
            )
            if requested.get("toolsListChanged"):
                send(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed",
                        "params": {"_meta": {META_SUBSCRIPTION_ID: rid}},
                    }
                )
        else:
            send(
                {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "error": {"code": -32601, "message": f"Method not found: {method}"},
                }
            )


class LineReader:
    """Reads newline-delimited bytes from a non-blocking fd with a timeout."""

    def __init__(self, fd):
        self.fd = fd
        self.buffer = b""

    def readline(self, timeout):
        deadline = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("timed out waiting for a line")
            ready, _, _ = select.select([self.fd], [], [], remaining)
            if not ready:
                raise TimeoutError("timed out waiting for a line")
            chunk = os.read(self.fd, 4096)
            if not chunk:
                line, self.buffer = self.buffer, b""
                return line or None
            self.buffer += chunk
        line, _, self.buffer = self.buffer.partition(b"\n")
        return line


def run_drive(connect_args):
    proc = subprocess.Popen(
        connect_args,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        bufsize=0,
    )
    reader = LineReader(proc.stdout.fileno())

    def request(obj):
        params = obj.setdefault("params", {})
        params.setdefault("_meta", client_meta())
        proc.stdin.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())
        proc.stdin.flush()
        line = reader.readline(timeout=15)
        if line is None:
            raise AssertionError(f"stream closed before replying to {obj.get('method')}")
        return json.loads(line)

    try:
        # server/discover (result identity lives under `_meta`).
        discover = request({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}})
        result = discover["result"]
        assert PROTOCOL in result["supportedVersions"], result
        assert result["resultType"] == "complete", result
        assert "tools" in result["capabilities"], result
        assert result["_meta"][META_SERVER_INFO]["name"] == "idfon-mcp-fixture", result

        # tools/list
        listing = request({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        names = [tool["name"] for tool in listing["result"]["tools"]]
        assert "echo" in names, names
        assert listing["result"]["_meta"][META_SERVER_INFO]["name"] == "idfon-mcp-fixture", listing

        # tools/call — the payload carries an escaped newline and quote, so a
        # re-framing pump would split the line and this read would break.
        text = "line1\\nline2 \"quoted\" \\u00e9\\ttab"
        echoed = request(
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "echo", "arguments": {"text": text}},
            }
        )
        assert echoed["result"]["content"][0]["text"] == text, echoed

        # missing required `_meta` -> -32602, malformed
        malformed = request(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/list",
                "params": {"_meta": {}},
            }
        )
        assert malformed["error"]["code"] == INVALID_PARAMS, malformed

        # version mismatch -> relayed -32022 with the supported list
        mismatch = request(
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/list",
                "params": {
                    "_meta": {
                        META_VERSION: "1999-01-01",
                        META_CLIENT_CAPABILITIES: {},
                    }
                },
            }
        )
        assert mismatch["error"]["code"] == UNSUPPORTED_VERSION, mismatch
        assert mismatch["error"]["data"]["requested"] == "1999-01-01", mismatch
        assert PROTOCOL in mismatch["error"]["data"]["supported"], mismatch

        # subscriptions/listen — ack first, then a requested notification, both
        # tagged with the subscription id.
        proc.stdin.write(
            (
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 6,
                        "method": "subscriptions/listen",
                        "params": {
                            "_meta": client_meta(),
                            "notifications": {"toolsListChanged": True},
                        },
                    },
                    separators=(",", ":"),
                )
                + "\n"
            ).encode()
        )
        proc.stdin.flush()
        ack_line = reader.readline(timeout=15)
        assert ack_line is not None, "stream closed before the ack"
        ack = json.loads(ack_line)
        assert ack["method"] == "notifications/subscriptions/acknowledged", ack
        assert ack["params"]["_meta"][META_SUBSCRIPTION_ID] == 6, ack
        assert ack["params"]["notifications"]["toolsListChanged"] is True, ack
        notification_line = reader.readline(timeout=15)
        assert notification_line is not None, "stream closed before the notification"
        notification = json.loads(notification_line)
        assert notification["method"] == "notifications/tools/list_changed", notification
        assert notification["params"]["_meta"][META_SUBSCRIPTION_ID] == 6, notification

        proc.stdin.close()
        assert proc.wait(timeout=15) == 0, f"connect exited with {proc.returncode}"
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


def cli(binary, socket, *args):
    out = subprocess.run([binary, "--socket", socket, *args], capture_output=True, text=True, timeout=30)
    assert out.returncode == 0, out
    return out.stdout


def answer_next_ask(binary, phone_socket, asker, action, seen):
    """Play the user's phone: answer the next ask card it gets, once."""
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        for message in json.loads(cli(binary, phone_socket, "inbox", "--json"))["result"]["messages"]:
            text = message["data"]["text"]
            if not text.startswith("IDFON-UI/1\npayload="):
                continue
            card = json.loads(base64.b64decode(text.split("payload=", 1)[1]))
            if card["kind"] == "ask" and card["id"] not in seen:
                seen[card["id"]] = card
                answer = f"IDFON-UI-ACTION/1\ncard={card['id']}\naction={action}"
                cli(binary, phone_socket, "send", asker, "--text", answer)
                return
        time.sleep(0.1)


def check_files(call, binary, socket, phone_socket, files_dir, outside):
    """The file limits (crates/idfon-cli/src/mcp_files.rs). `ask.peer` is the
    daemon at `phone_socket`, which knows this one as `mac`."""
    seen = {}

    def with_answer(action, name, arguments):
        phone = threading.Thread(target=answer_next_ask, args=(binary, phone_socket, "mac", action, seen))
        phone.start()
        result = call(name, arguments)
        phone.join()
        return result

    # In the folder: no question.
    is_error, text = call("send", {"peer": "bob", "file": "blob.txt"})
    assert not is_error, text
    # A phone that can't get the question, or send its answer: how to fix it.
    for capability in ("message.send", "message.receive"):
        shown = json.loads(cli(binary, socket, "peer", "show", "phone", "--json"))
        params = {"subject": shown["result"]["peer"]["id"], "capability": capability}
        cli(binary, socket, "rpc", "access.revoke", json.dumps(params))
        is_error, text = call("send", {"peer": "bob", "file": outside})
        assert is_error and "nobody was asked" in text and "idfon access grant" in text, text
        cli(binary, socket, "access", "grant", "phone")
    # Anywhere else: only after an Allow, and the phone sees the real path.
    is_error, text = with_answer("deny", "send", {"peer": "bob", "file": outside})
    assert is_error and "denied by" in text, text
    is_error, text = with_answer("allow", "send", {"peer": "bob", "file": outside})
    assert not is_error, text
    assert len(seen) == 2 and all(outside in card["subtitle"] for card in seen.values()), seen
    # Another contact given the phone's name can't answer for it.
    for name, arguments in (
        ("peer_update", {"ref": "phone", "name": "old-phone"}),
        ("peer_update", {"ref": "bob", "name": "phone"}),
    ):
        is_error, text = call(name, arguments)
        assert not is_error, text
    is_error, text = with_answer("deny", "put", {"file": outside})
    assert is_error and "denied by old-phone" in text, text
    call("peer_update", {"ref": "phone", "name": "bob"})

    # Saves: in the folder, on a new name.
    is_error, ticket = call("put", {"file": "blob.txt"})
    assert not is_error, ticket
    is_error, text = call("get", {"ticket": ticket, "out": "copy.txt"})
    assert not is_error, text
    with open(os.path.join(files_dir, "copy.txt")) as copy:
        assert copy.read() == "hello blob\n"
    is_error, text = call("get", {"ticket": ticket, "out": "copy.txt"})
    assert is_error and "already exists" in text, text
    before = open(outside).read()
    is_error, text = call("get", {"ticket": ticket, "out": outside})
    assert is_error and "saved only in" in text, text
    assert open(outside).read() == before, "a refused save left the file alone"
    # A card saved in the folder is read back by the same name.
    is_error, text = call("contact_export", {"peer": "carol", "out": "carol.vcf"})
    assert not is_error, text
    for name, arguments in (
        ("contact_import", {"file": "carol.vcf"}),
        ("peer_add", {"input": "carol.vcf", "name": "carol"}),
    ):
        is_error, text = call(name, arguments)
        assert not is_error, (name, text)


def children(pid):
    """The processes `pid` started."""
    found = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout
    return [int(line) for line in found.split()]


def wait_for(what, condition):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        result = condition()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(what)


def run_server_drive(binary, socket, phone_socket, files_dir, outside):
    """Drive `idfon mcp server` (every CLI command a tool) as an MCP client."""
    command = [binary, "--socket", socket, "mcp", "server"]
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    reader = LineReader(proc.stdout.fileno())

    def request(obj, meta=True):
        params = obj.setdefault("params", {})
        if meta:
            params.setdefault("_meta", client_meta())
        proc.stdin.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())
        proc.stdin.flush()
        line = reader.readline(timeout=30)
        if line is None:
            raise AssertionError(f"server closed before {obj.get('method')}")
        return json.loads(line)

    def call(name, arguments):
        response = request(
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}
        )
        assert "error" not in response, response
        result = response["result"]
        return result.get("isError", False), result["content"][0]["text"]

    try:
        discover = request({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}})
        assert PROTOCOL in discover["result"]["supportedVersions"], discover
        assert "tools" in discover["result"]["capabilities"], discover
        assert discover["result"]["_meta"][META_SERVER_INFO]["name"] == "idfon", discover
        assert "When things fail" in discover["result"]["instructions"], "the skill is the instructions"

        listing = request({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        tools = {tool["name"]: tool for tool in listing["result"]["tools"]}
        for name in ("send", "inbox", "peer_list", "put", "card_send", "ask", "request_accept"):
            assert name in tools, (name, sorted(tools))
        for name in ("shutdown", "mcp_server"):
            assert name not in tools, name
        assert "follow" not in tools["inbox"]["inputSchema"]["properties"], tools["inbox"]

        # Conformance: missing required `_meta` -> -32602; wrong version -> -32022.
        malformed = request({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {"_meta": {}}})
        assert malformed["error"]["code"] == INVALID_PARAMS, malformed
        mismatched = request(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/list",
                "params": {"_meta": {META_VERSION: "1999-01-01", META_CLIENT_CAPABILITIES: {}}},
            }
        )
        assert mismatched["error"]["code"] == UNSUPPORTED_VERSION, mismatched
        assert PROTOCOL in mismatched["error"]["data"]["supported"], mismatched

        is_error, text = call("peer_list", {})
        assert not is_error and "bob" in text, text

        assert files_dir in discover["result"]["instructions"], "the instructions name the files folder"
        is_error, text = call("put", {"file": "blob.txt"})
        assert not is_error and text.startswith("blob"), text
        check_files(call, binary, socket, phone_socket, files_dir, outside)

        is_error, text = call("send", {"peer": "bob", "bogus": True})
        assert is_error and "unknown argument" in text, text

        # Consent is the daemon's: bob is granted, carol is not; the denial
        # carries the CLI's hint.
        is_error, text = call("send", {"peer": "carol", "message": "nope"})
        assert is_error and "capability" in text.lower() and "hint:" in text, text

        # json: the text is exactly one envelope, errors too, the hint in next.
        is_error, text = call("send", {"peer": "carol", "message": "nope", "json": True})
        envelope = json.loads(text)
        assert is_error and envelope["ok"] is False and envelope["error"]["next"], text

        # A tool call has no stdin: reading it is an error, not an empty send.
        is_error, text = call("put", {})
        assert is_error and "no data on stdin" in text, text

        is_error, text = call("send", {"peer": "bob", "message": "hi from mcp"})
        assert not is_error and "queued for bob" in text, text

        # A cancelled call: its process ends and it gets no response, so the
        # next line is the next request's.
        def start(rid, name, arguments):
            params = {"name": name, "arguments": arguments, "_meta": client_meta()}
            line = json.dumps({"jsonrpc": "2.0", "id": rid, "method": "tools/call", "params": params})
            proc.stdin.write((line + "\n").encode())
            return wait_for(f"{name} never started", lambda: children(proc.pid))[0]

        start("cancel-me", "card_wait", {"peer": "bob", "timeout": "5m"})
        proc.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cancel-me"}}\n')
        wait_for("a cancelled call runs on", lambda: not children(proc.pid))
        listing = request({"jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {}})
        assert listing["id"] == 5, listing
        # The client goes away while a call waits: its process goes too.
        waiting = start(6, "answer", {"timeout": "5m", "out": "call.wav"})
        proc.stdin.close()
        proc.wait(timeout=10)
        try:
            os.kill(waiting, 0)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError("a call outlived its client")
    finally:
        if proc.stdin:
            proc.stdin.close()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    # Clients on the older `initialize` handshake: no `_meta` needed after it.
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    reader = LineReader(proc.stdout.fileno())
    try:
        init = request(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}},
            },
            meta=False,
        )
        assert init["result"]["protocolVersion"] == "2025-06-18", init
        assert init["result"]["serverInfo"]["name"] == "idfon", init
        proc.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        # Lines it can't take are refused, and the server goes on.
        for line, code in [(b'\xff\xfe', -32700), (b"[" * 5000, -32700), (b'[{"jsonrpc":"2.0","id":9,"method":"ping"}]', -32600)]:
            proc.stdin.write(line + b"\n")
            refused = json.loads(reader.readline(10))
            assert refused["error"]["code"] == code, refused
        listing = request({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}, meta=False)
        assert any(tool["name"] == "send" for tool in listing["result"]["tools"]), listing
    finally:
        if proc.stdin:
            proc.stdin.close()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def main():
    if len(sys.argv) >= 2 and sys.argv[1] == "server":
        run_server()
    elif len(sys.argv) == 4 and sys.argv[1] == "drive-uds":
        run_drive([sys.argv[2], "connect", "--uds", sys.argv[3]])
    elif len(sys.argv) == 7 and sys.argv[1] == "drive-server":
        run_server_drive(*sys.argv[2:])
    else:
        print(
            "usage: mcp-fixture.py server | drive-uds BIN SOCKET | drive-server IDFON DAEMON_SOCKET PHONE_SOCKET FILES_DIR OUTSIDE_FILE",
            file=sys.stderr,
        )
        sys.exit(2)


if __name__ == "__main__":
    main()