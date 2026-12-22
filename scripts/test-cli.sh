#!/bin/sh
set -eu

# CLI surface test: spins up two throwaway daemons and exercises every idfon
# command and flag not already covered by the specialized e2e scripts
# (stream-e2e.sh / fanout-e2e.sh cover live streaming; this covers the rest).
#
# Verified: status, shutdown, identity (list/rename; create/delete refused),
# tag (add/list/set/rename/remove/delete), visibility, card (send --wait), peer
# (add/list/show/resolve/status/update/remove), access
# (allow/grant/check/ticket; grant by name, endpoint id, unknown name or key,
# ambiguous name),
# answer --from (name, unknown, ambiguous; no call connects), request (list/accept/decline --block/unblock: a one-way
# add held as a contact request), send --text (+ --idempotency-key), send --file,
# recv (+ --out/--from), put (+ --resource-id/--json), get, events (+ --type),
# wait, operation (get/wait/cancel), --json envelopes, and documented failure
# paths (missing peers, bogus tickets/operations, recv timeout). Also: skill,
# inbox --new, ask (allow / deny / no answer), error hints, and the restart of
# a stale autostarted daemon.
#
# PASS requires every check to pass; exits non-zero on the first failure.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

# Same build/sign preamble as test-e2e.sh: the thin idfond links the vendored
# dylib, and a relink can leave a stale ad-hoc signature the kernel kills.
  core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

work=$(mktemp -d /tmp/idfon-cli.XXXXXX)
pids=""
cleanup() {
  if [ -n "$pids" ]; then kill $pids 2>/dev/null || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

NUF="$core_target/release/idfon"
A="$work/a/idfond.sock"
B="$work/b/idfond.sock"
Q() { # idfon against a socket, passthrough
  "$NUF" --socket "$1" "${@:2}"
}

mkdir -p "$work/a" "$work/b"
"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" &
pids="$pids $!"
"$core_target/release/idfond" --socket "$B" --data-dir "$work/b" &
pids="$pids $!"

wait_ready() { # socket label
  for _ in $(seq 1 100); do
    if "$NUF" --socket "$1" status --json >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "FAIL: daemon $2 not ready" >&2
  exit 1
}
wait_ready "$A" A
wait_ready "$B" B

ok() { # label cmd...
  label=$1; shift
  if "$@" >/dev/null 2>&1; then
    echo "PASS: $label"
  else
    echo "FAIL: $label" >&2
    exit 1
  fi
}
fails() { # label cmd...  (command must exit non-zero)
  label=$1; shift
  if "$@" >/dev/null 2>&1; then
    echo "FAIL: $label (expected non-zero exit)" >&2
    exit 1
  else
    echo "PASS: $label"
  fi
}

# --- status -----------------------------------------------------------------
ok "status (human)" sh -c "\"$NUF\" --socket '$A' status | grep -q ready"
S=$(Q "$A" status --json)
echo "$S" | jq -e '.ok == true and .result.ready == true and .result.identity.name' >/dev/null
echo "PASS: status --json envelope"

ok "skill prints the guide" sh -c "\"$NUF\" skill | grep -q 'When things fail'"

# --- identity: one you (docs/identity.md in idfon-core) -----------------------
ORIG_ID=$(echo "$S" | jq -r '.result.identity.name')
ok "identity list" Q "$A" identity list --json
# Every store also holds the anonymous identity (since 2026-12-09).
Q "$A" identity list --json | jq -e '.result.identities | map(select(.id != "anonymous")) | length == 1' >/dev/null
echo "PASS: one identity"
ok "identity rename" Q "$A" identity rename "Ann Example" --json
Q "$A" status --json | jq -e '.result.identity.name == "Ann Example"' >/dev/null
echo "PASS: identity rename shows in status"
ok "identity rename back" Q "$A" identity rename "$ORIG_ID" --json
fails "identity create refused" Q "$A" rpc identity.create '{"name":"travel"}' --json

# --- peer -------------------------------------------------------------------
A_EP=$(Q "$A" status --json | jq -r .result.identity.endpoint_id)
A_SET=$(Q "$A" status --json | jq -r .result.identity.device_set)
A_PID=$(Q "$A" status --json | jq -r .result.identity.public_key)
A_ADDR=$(Q "$A" status --json | jq -r '.result.ticket | implode')
B_EP=$(Q "$B" status --json | jq -r .result.identity.endpoint_id)
B_SET=$(Q "$B" status --json | jq -r .result.identity.device_set)
B_PID=$(Q "$B" status --json | jq -r .result.identity.public_key)
B_ADDR=$(Q "$B" status --json | jq -r '.result.ticket | implode')
ok "peer add" Q "$A" peer add "$B_PID" --name bob --endpoint-id "$B_EP" --device-set "$B_SET" --endpoint-addr "$B_ADDR" --json
ok "peer add (reverse)" Q "$B" peer add "$A_PID" --name alice --endpoint-id "$A_EP" --device-set "$A_SET" --endpoint-addr "$A_ADDR" --json
Q "$A" peer list --json | jq -e '.result.peers | map(select(.name == "bob")) | length == 1' >/dev/null
echo "PASS: peer list"
S=$(Q "$A" peer show bob --json)
echo "$S" | jq -e '.result.peer.name == "bob" and .result.peer.endpoint_id == "'"$B_EP"'"' >/dev/null
echo "PASS: peer show"
ok "peer resolve" Q "$A" peer resolve bob --json
ok "peer status" Q "$A" peer status bob --json
ok "peer update" Q "$A" peer update bob --name robert --json
S=$(Q "$A" peer show robert --json)
echo "$S" | jq -e '.result.peer.name == "robert"' >/dev/null
echo "PASS: peer update visible in show"
ok "peer update name back" Q "$A" peer update robert --name bob --json

# --- tags and visibility ------------------------------------------------------
ok "tag add" Q "$A" tag add bob Work --json
Q "$A" peer show bob --json | jq -e '.result.peer.tags == ["Work"]' >/dev/null
echo "PASS: tag on contact"
ok "visibility presence on" Q "$A" visibility --presence on --json # off by default
Q "$A" rpc visibility.audience '{"aspect":"presence"}' --json | jq -e '.result.peers | length == 1' >/dev/null
echo "PASS: bob sees presence once it is on"
ok "tag set hides presence" Q "$A" tag set Work --hide-presence --json
Q "$A" tag list --json | jq -e '.result.tags | map(select(.name == "Work" and .count == 1 and .hide_presence == true)) | length == 1' >/dev/null
echo "PASS: tag list"
Q "$A" rpc visibility.audience '{"aspect":"presence"}' --json | jq -e '.result.peers | length == 0' >/dev/null
Q "$A" rpc visibility.audience '{"aspect":"photo"}' --json | jq -e '.result.peers | length == 1' >/dev/null
echo "PASS: Work hides presence from bob, not the photo"
ok "visibility off" Q "$A" visibility --photo off --json
Q "$A" visibility --json | jq -e '.result.visibility.photo == false and .result.visibility.presence == true' >/dev/null
echo "PASS: visibility reads back"
ok "visibility on" Q "$A" visibility --photo on --json
ok "tag rename" Q "$A" tag rename Work Office --json
Q "$A" peer show bob --json | jq -e '.result.peer.tags == ["Office"]' >/dev/null
echo "PASS: tag rename reaches contacts"
ok "tag remove" Q "$A" tag remove bob Office --json
ok "tag delete" Q "$A" tag delete Office --json
Q "$A" tag list --json | jq -e '.result.tags | length == 0' >/dev/null
echo "PASS: tag delete"
fails "peer show missing" Q "$A" peer show nobody --json
fails "peer resolve missing" Q "$A" peer resolve nobody --json
fails "peer status missing" Q "$A" peer status nobody --json

# --- access -----------------------------------------------------------------
ok "access allow (A->B send)" Q "$A" access allow --subject "$B_PID" --capability message.send --json
ok "access allow (B->A send)" Q "$B" access allow --subject "$A_PID" --capability message.send --json
ok "access allow (B->A receive)" Q "$B" access allow --subject "$A_PID" --capability message.receive --json
S=$(Q "$A" access check --subject "$B_PID" --capability message.send --json)
echo "$S" | jq -e '.result.allowed == true' >/dev/null
echo "PASS: access check granted"
S=$(Q "$A" access check --subject "$A_PID" --capability message.send --json)
echo "$S" | jq -e '.result.allowed == false' >/dev/null
echo "PASS: access check not granted"
# Capability names are open (M5): an ungranted name is valid, just not allowed.
S=$(Q "$A" access check --subject "$B_PID" --capability bogus.cap --json)
echo "$S" | jq -e '.ok == true and .result.allowed == false' >/dev/null
echo "PASS: open capability with no grant reports not-allowed"
T=$(Q "$A" access ticket --subject "$B_PID" --capability message.send)
[ -n "$T" ] && [ "$T" != null ]
echo "PASS: access ticket prints the ticket"
# M5: capability names are open namespaced strings, not a fixed enum.
ok "access allow (open namespaced capability)" Q "$A" access allow --subject "$B_PID" --capability vendor.custom.thing --json
S=$(Q "$A" access check --subject "$B_PID" --capability vendor.custom.thing --json)
echo "$S" | jq -e '.result.allowed == true and .result.capability == "vendor.custom.thing"' >/dev/null
echo "PASS: open namespaced capability round-trips"
# Grants resolve PEER to a saved peer and key on its peer id, which is what the
# daemon's checks look up.
S=$(Q "$A" access grant bob vendor.by.name --json)
echo "$S" | jq -e '.result.peer == "bob" and .result.grants[0].grant.subject == "'"$B_PID"'"' >/dev/null
echo "PASS: access grant by name keys on the peer id"
# Like an MCP contact, this peer's id (an account id) is not its endpoint id:
# a grant by endpoint id must land on the peer id.
M_EP=$(printf '%064d' 7)
ok "peer add (id differs from endpoint id)" Q "$A" peer add mcp-like --name mcpish --endpoint-id "$M_EP" --json
S=$(Q "$A" access grant "$M_EP" vendor.by.endpoint --json)
echo "$S" | jq -e '.result.grants[0].grant.subject == "mcp-like"' >/dev/null
Q "$A" rpc access.check '{"subject":"mcp-like","capability":"vendor.by.endpoint"}' --json | jq -e '.result.allowed == true' >/dev/null
# The daemon reads a contact's endpoint as the contact (idfon-core
# docs/protocol.md "Peers"), so the raw check by endpoint finds the grant too.
Q "$A" rpc access.check '{"subject":"'"$M_EP"'","capability":"vendor.by.endpoint"}' --json | jq -e '.result.allowed == true' >/dev/null
Q "$A" access check "$M_EP" vendor.by.endpoint --json | jq -e '.result.allowed == true' >/dev/null
echo "PASS: access grant/check by endpoint id resolve to the peer id"
S=$(Q "$A" access grant nobody message.send --json || true)
echo "$S" | jq -e '.ok == false and .error.code == "invalid_request" and .error.message == "no peer named \"nobody\" (see `idfon peer list`)"' >/dev/null
echo "PASS: access grant to an unknown name fails, naming the next step"
# A key that is no saved peer yet is granted verbatim (agents grant a holder
# before its contact is added).
S=$(Q "$A" access grant "$A_PID" vendor.pre.added --json)
echo "$S" | jq -e '.result.grants[0].grant.subject == "'"$A_PID"'"' >/dev/null
echo "PASS: access grant to an unknown key keeps the key"
# A reference two peers share is refused, never guessed.
ok "peer update (alias shared with bob's name)" Q "$A" peer update mcpish --alias bob --json
S=$(Q "$A" access grant bob message.send --json || true)
echo "$S" | jq -e '.ok == false and .error.code == "ambiguous_peer" and (.error.message | contains("names more than one peer")) and (.error.next[0] | contains("idfon peer list"))' >/dev/null
echo "PASS: access grant with an ambiguous name fails (ambiguous_peer)"
S=$(Q "$A" answer --from bob --timeout 1s --json || true)
echo "$S" | jq -e '.ok == false and .error.code == "ambiguous_peer"' >/dev/null
echo "PASS: answer --from with an ambiguous name fails (ambiguous_peer)"
ok "peer remove (the MCP-like peer)" Q "$A" peer remove mcpish --json
# answer --from resolves a name to the contact's endpoints: with no call it
# waits out --timeout (an unresolved name used to fail as a bad endpoint id).
S=$(Q "$A" answer --from bob --timeout 1s --json || true)
echo "$S" | jq -e '.ok == false and (.error.message | contains("no incoming call"))' >/dev/null
echo "PASS: answer --from by name waits for that contact"
S=$(Q "$A" answer --from nobody --timeout 1s --json || true)
echo "$S" | jq -e '.ok == false and .error.message == "peer not found" and (.error.next[0] | contains("idfon peer list"))' >/dev/null
echo "PASS: answer --from an unknown name fails, naming the next step"

# --- send --text / events / wait / operation --------------------------------
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
S=$(Q "$A" send bob --text "hello from cli test" --json)
echo "$S" | jq -e '.ok == true and .result.operation_id != ""' >/dev/null
echo "PASS: send --text --json"
OPID=$(echo "$S" | jq -r .result.operation_id)
W=$(Q "$B" wait --type message.received --after "$CURSOR" --json)
echo "$W" | jq -e '.result.events[0].data.text == "hello from cli test"' >/dev/null
echo "PASS: wait receives text event with body"
S=$(Q "$B" events --json --type message.received)
echo "$S" | jq -e '.result.events | length >= 1' >/dev/null
echo "PASS: events --type filter"
S=$(Q "$B" events --json --type test.never)
echo "$S" | jq -e '.result.events | length == 0' >/dev/null
echo "PASS: events --type with no matches is empty"
if Q "$B" wait --type test.never --timeout 300ms 2>"$work/wait.err"; then
  echo "FAIL: wait with no match should exit non-zero" >&2
  exit 1
fi
grep -q 'no test.never within 300ms' "$work/wait.err"
echo "PASS: wait with no match fails after --timeout"
fails "wait rejects --timeout-ms" Q "$B" wait --timeout-ms 300
S=$(Q "$A" operation get "$OPID" --json)
echo "$S" | jq -e '.result.operation.status == "delivered"' >/dev/null
echo "PASS: operation get delivered"
S=$(Q "$A" operation wait "$OPID" --timeout 1m30s --json)
echo "$S" | jq -e '.result.operation.status == "delivered"' >/dev/null
echo "PASS: operation wait terminal"
fails "operation get missing" Q "$A" operation get op_nope --json
fails "operation cancel missing" Q "$A" operation cancel op_nope --json
ok "send --text --idempotency-key" Q "$A" send bob --text dedupe --idempotency-key cli-test-k1 --json
ok "send --text --idempotency-key (resend)" Q "$A" send bob --text dedupe --idempotency-key cli-test-k1 --json
fails "send without PEER" Q "$A" send --text hi --json
ok "send to an unknown contact names the next step" sh -c "\"$NUF\" --socket '$A' send nobody hi 2>&1 | grep -q 'idfon peer list'"
# An error prints once: the error, then its hint (no trailing "request failed").
Q "$A" send nobody hi 2>"$work/err.txt" >/dev/null || true
head -1 "$work/err.txt" | grep -q '^idfon: InvalidRequest: peer not found$'
sed -n 2p "$work/err.txt" | grep -q '^hint: .*idfon peer list'
[ "$(wc -l < "$work/err.txt" | tr -d ' ')" = 2 ]
echo "PASS: an error prints once, then its hint"
# --json: one envelope on stdout for errors too, the hint in error.next.
if Q "$A" send nobody hi --json >"$work/err.json" 2>/dev/null; then echo "FAIL: send to nobody exited 0" >&2; exit 1; fi
jq -e '.ok == false and .error.code == "invalid_request" and (.error.next[0] | contains("idfon peer list"))' "$work/err.json" >/dev/null
echo "PASS: --json errors are an envelope with the hint in error.next"
Q "$A" --json bogus-command >"$work/usage.json" 2>/dev/null && exit 1
jq -e '.ok == false and (.error.message | contains("bogus-command"))' "$work/usage.json" >/dev/null
echo "PASS: --json usage errors are an envelope"
Q "$A" doctor --json | jq -e '.ok and .operation == "doctor" and (.result.peers | length >= 1)' >/dev/null
Q "$A" config path --json | jq -e --arg s "$A" '.ok and .result.socket == $s' >/dev/null
Q "$A" config show --json | jq -e '.ok and (.result.settings | length > 0)' >/dev/null
Q "$A" skill --json | jq -e '.ok and (.result.text | contains("idfon CLI"))' >/dev/null
Q "$B" inbox --json | jq -e '.ok and .operation == "inbox" and (.result.messages | length >= 1)' >/dev/null
Q "$A" contact export --peer bob --json | jq -e '.ok and (.result.vcard | contains("BEGIN:VCARD"))' >/dev/null
fails "contact export --peer nobody" Q "$A" contact export --peer nobody
echo "PASS: doctor, config, skill, inbox and contact export --json are envelopes"

# --- inbox --new: only what you haven't seen (the mark lives in IDFON_HOME) --
H() { IDFON_HOME="$work/home" "$NUF" --socket "$1" "${@:2}"; }
H "$B" inbox --new >"$work/new1.txt" 2>/dev/null
grep -q 'hello from cli test' "$work/new1.txt"
echo "PASS: inbox --new shows unseen messages"
[ -z "$(H "$B" inbox --new 2>/dev/null)" ]
echo "PASS: inbox --new again shows nothing"
OPID=$(Q "$A" send bob --text "fresh one" --json | jq -r .result.operation_id)
Q "$A" operation wait "$OPID" --json | jq -e '.result.operation.status == "delivered"' >/dev/null
[ "$(H "$B" inbox --new 2>/dev/null)" = "alice: fresh one" ]
echo "PASS: inbox --new shows only the message since"

# --- card send --wait: bob answers like the phone does ------------------------
Q "$A" card send bob "Lunch?" --id cli-card-1 --action yes=Yes --field note=Note --wait --timeout 30s --json > "$work/card.json" &
card_pid=$!
sleep 2
Q "$B" inbox --json | grep -q 'IDFON-UI/1' || { echo "FAIL: card not received"; exit 1; }
values=$(printf '{"note":"noon"}' | base64)
ok "card answer" Q "$B" send alice --text "$(printf 'IDFON-UI-ACTION/1\ncard=cli-card-1\naction=yes\nvalues=%s' "$values")" --json
wait "$card_pid"
jq -e '.ok and .operation == "card.send" and .result.card == "cli-card-1" and .result.action == "yes" and .result.values.note == "noon"' "$work/card.json" >/dev/null
echo "PASS: card send --wait reads the answer and its values"

# --- ask: an Allow/Deny card; exit 0 only on allow --------------------------
newest_card() { # socket: id of the newest card in its inbox
  Q "$1" inbox --json | jq -r '.result.messages[] | select(.data.text | startswith("IDFON-UI/1")) | .data.text' \
    | sed -n 's/^payload=//p' | tail -1 | base64 --decode | jq -r .id
}
await_ask() { # previous card id: waits for a newer ask card on B, prints its id
  for _ in $(seq 1 100); do
    id=$(newest_card "$B")
    case "$id" in ask-*) [ "$id" != "$1" ] && { echo "$id"; return 0; } ;; esac
    sleep 0.1
  done
  echo "FAIL: no ask card reached bob" >&2
  exit 1
}
answer_card() { # card id, action
  Q "$B" send alice --text "$(printf 'IDFON-UI-ACTION/1\ncard=%s\naction=%s' "$1" "$2")" --json >/dev/null
}
Q "$A" ask "Delete old.log?" --to bob --detail "rm old.log" --timeout 30s >"$work/ask1.out" 2>/dev/null &
ask_pid=$!
CARD=$(await_ask "")
Q "$B" inbox --json | jq -r '.result.messages[] | select(.data.text | startswith("IDFON-UI/1")) | .data.text' \
  | sed -n 's/^payload=//p' | tail -1 | base64 --decode | jq -e '.kind == "ask" and ([.actions[].id] == ["allow", "deny"])' >/dev/null
echo "PASS: ask sends an ask card with allow and deny"
answer_card "$CARD" allow
wait "$ask_pid"
grep -q 'allowed by bob' "$work/ask1.out"
echo "PASS: ask exits 0 when allowed"
Q "$A" ask "Push to main?" --to bob --timeout 30s >"$work/ask2.out" 2>&1 &
ask_pid=$!
CARD=$(await_ask "$CARD")
answer_card "$CARD" deny
if wait "$ask_pid"; then echo "FAIL: ask exited 0 when denied" >&2; exit 1; fi
grep -q 'denied by bob' "$work/ask2.out"
echo "PASS: ask fails when denied"
fails "ask with no answer is no" Q "$A" ask "Anyone there?" --to bob --timeout 2s
expired=false
for _ in $(seq 1 50); do
  if Q "$B" inbox --json | jq -r '.result.messages[] | select(.data.text | startswith("IDFON-UI/1")) | .data.text' \
    | sed -n 's/^payload=//p' | tail -1 | base64 --decode \
    | jq -e '(.id | startswith("ask-")) and .actions == null and (.subtitle | startswith("Expired"))' >/dev/null 2>&1; then
    expired=true; break
  fi
  sleep 0.1
done
[ "$expired" = true ] || { echo "FAIL: unanswered ask not marked expired" >&2; exit 1; }
echo "PASS: an unanswered ask is marked expired on their side"
ok "ask with no one to ask says how to set one" sh -c "IDFON_HOME='$work/home' \"$NUF\" --socket '$A' ask hi 2>&1 | grep -q 'ask.peer'"

# --- put/get variations (chunked round trip lives in test-e2e.sh) ------------
printf 'cli-test-payload' > "$work/payload.bin"
T=$(Q "$A" put --resource-id cli-test-res < "$work/payload.bin")
Q "$A" get "$T" > "$work/payload.roundtrip"
cmp -s "$work/payload.bin" "$work/payload.roundtrip"
echo "PASS: put --resource-id / get round trip"
S=$(Q "$A" put --json < "$work/payload.bin")
echo "$S" | jq -e '.result.blob_ticket != "" and .result.size_bytes > 0' >/dev/null
echo "PASS: put --json envelope"
fails "get bogus ticket" Q "$A" get blob-does-not-exist
fails "get garbage ticket" Q "$A" get not-a-ticket
S=$(Q "$A" get "$T" --json)
echo "$S" | jq -e '.ok and .result.bytes == 16' >/dev/null
cmp -s "$work/payload.bin" "$(echo "$S" | jq -r .result.out)"
rm -f "$(echo "$S" | jq -r .result.out)"
echo "PASS: get --json saves to a file the envelope names"
Q "$A" get "$T" -o "$work/no-such-dir/x" 2>&1 | grep -q "cannot write $work/no-such-dir/x"
echo "PASS: get -o names the file it cannot write"
Q "$A" put </dev/null 2>&1 | grep -q 'no data on stdin; pass FILE'
echo "PASS: put with empty stdin refuses to store nothing"
Q "$A" contact import "$work/no-such.vcf" 2>&1 | grep -q "cannot read $work/no-such.vcf"
echo "PASS: contact import names the file it cannot read"

# --- signaled transfer with recv --out/--from --------------------------------
# recv baselines on the latest cursor when it starts, so it must be running
# (with its baseline taken) before the send completes.
Q "$B" recv --out "$work/signaled.received" --from "$A_PID" --timeout 30s 2>/dev/null < /dev/null &
recv_pid=$!
sleep 1
Q "$A" send bob --file --retries 2 < "$work/payload.bin" > /dev/null
if wait "$recv_pid"; then
  cmp -s "$work/payload.bin" "$work/signaled.received"
  echo "PASS: recv --out --from"
else
  echo "FAIL: recv --out --from" >&2
  exit 1
fi
fails "recv timeout" Q "$A" recv --timeout 300ms --json
# The apps show an IDFON-FILE/1 message as a file to open, by its name. The
# same bytes under another name are another file.
cp "$work/payload.bin" "$work/plan: v2.bin"
for file in "$work/payload.bin" "$work/plan: v2.bin"; do
  Q "$A" send bob --file "$file" >/dev/null
  Q "$B" inbox --json | jq -r '.result.messages[].data.text' | grep -qx "name=${file##*/}" \
    || { echo "FAIL: ${file##*/} did not arrive as a named file" >&2; exit 1; }
done
echo "PASS: send --file arrives as a named file"

# --- stream --list (publish/dial covered by stream-e2e.sh) -------------------
ok "send --stream --list" Q "$A" send --stream --list --json

# --- contact requests: a one-way add -----------------------------------------
# C adds B one way; B doesn't know C. B's daemon holds C's first message as a
# contact request, and C's outbox still sees it delivered. Accepting delivers
# it as message.received; after that B can reply and C's messages pass.
start_daemon() { # label
  mkdir -p "$work/$1"
  "$core_target/release/idfond" --socket "$work/$1/idfond.sock" --data-dir "$work/$1" &
  pids="$pids $!"
  wait_ready "$work/$1/idfond.sock" "$1"
}
C="$work/c/idfond.sock"
D="$work/d/idfond.sock"
start_daemon c
start_daemon d
C_PID=$(Q "$C" status --json | jq -r .result.identity.public_key)
D_PID=$(Q "$D" status --json | jq -r .result.identity.public_key)
D_EP=$(Q "$D" status --json | jq -r .result.identity.endpoint_id)
D_ADDR=$(Q "$D" status --json | jq -r '.result.ticket | implode')
ok "peer add (one way)" Q "$C" peer add "$B_PID" --name bob --endpoint-id "$B_EP" --device-set "$B_SET" --endpoint-addr "$B_ADDR" --json
ok "send without a grant names the next step" sh -c "\"$NUF\" --socket '$C' send bob 'too soon' 2>&1 | grep -q 'access grant'"
ok "access allow (C->B send)" Q "$C" access allow "$B_PID" message.send --json
Q "$B" request list --json | jq -e '.result.requests | length == 0' >/dev/null
echo "PASS: request list empty"
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
S=$(Q "$C" send bob --text "hi, we met at the meetup" --json)
OPID=$(echo "$S" | jq -r .result.operation_id)
Q "$C" operation wait "$OPID" --json | jq -e '.result.operation.status == "delivered"' >/dev/null
echo "PASS: a held message is delivered for the sender"
W=$(Q "$B" wait --type contact.request --after "$CURSOR" --json)
echo "$W" | jq -e '.result.events[0].data.text == "hi, we met at the meetup" and .result.events[0].data.peer_id == "'"$C_PID"'"' >/dev/null
echo "PASS: contact.request event"
S=$(Q "$B" request list --json)
echo "$S" | jq -e '.result.requests | length == 1' >/dev/null
echo "$S" | jq -e '.result.requests[0].peer_id == "'"$C_PID"'" and (.result.requests[0].messages | length == 1) and (.result.requests[0].endpoint_addr | type == "string")' >/dev/null
echo "PASS: request list holds the message and the sender's address"
REQ=$(echo "$S" | jq -r '.result.requests[0].request_id')
ok "request list (human)" sh -c "\"$NUF\" --socket '$B' request list | grep -q '$REQ'"
Q "$B" peer list --json | jq -e '.result.peers | map(select(.id == "'"$C_PID"'")) | length == 0' >/dev/null
echo "PASS: nothing accepted automatically"
Q "$B" events --json --type message.received | jq -e '.result.events | map(select(.data.peer_id == "'"$C_PID"'")) | length == 0' >/dev/null
echo "PASS: no message.received before accept"
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
S=$(Q "$B" request accept "$REQ" --name carol --json)
echo "$S" | jq -e '.ok == true and .result.peer.name == "carol" and .result.peer.id == "'"$C_PID"'"' >/dev/null
echo "PASS: request accept adds the contact"
W=$(Q "$B" wait --type message.received --after "$CURSOR" --json)
echo "$W" | jq -e '.result.events[0].data.text == "hi, we met at the meetup" and .result.events[0].data.peer_id == "'"$C_PID"'"' >/dev/null
echo "PASS: accept delivers the held message as message.received"
Q "$B" request list --json | jq -e '.result.requests | length == 0' >/dev/null
echo "PASS: accepted request is gone"
S=$(Q "$B" send carol --text "nice to meet you" --json)
OPID=$(echo "$S" | jq -r .result.operation_id)
Q "$B" operation wait "$OPID" --json | jq -e '.result.operation.status == "delivered"' >/dev/null
echo "PASS: B replies at the address the request kept"
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
ok "send after accept" Q "$C" send bob --text "second message" --json
W=$(Q "$B" wait --type message.received --after "$CURSOR" --json)
echo "$W" | jq -e '.result.events[0].data.text == "second message"' >/dev/null
echo "PASS: later messages pass directly"
fails "request accept missing" Q "$B" request accept req_nope --json

# C moves to a new phone: the same identity, a new endpoint key (Transfer to
# New iPhone leaves the old one behind). C's daemon tells B at start, and
# B's takes it in silently: B reaches C's new endpoint with nothing shown
# and without C sending B a message (idfon-core docs/multi-device.md §5).
C_OLD_EP=$(Q "$C" status --json | jq -r .result.identity.endpoint_id)
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
ok "shutdown C (to move it)" Q "$C" shutdown
for _ in $(seq 1 50); do [ -S "$C" ] || break; sleep 0.1; done
rm "$work/c/endpoint-default.key"
start_daemon c
C_EP=$(Q "$C" status --json | jq -r .result.identity.endpoint_id)
[ "$C_EP" != "$C_OLD_EP" ] && [ "$(Q "$C" status --json | jq -r .result.identity.public_key)" = "$C_PID" ]
echo "PASS: a moved identity keeps its account and gets a new endpoint"
moved=""
for _ in $(seq 1 100); do
  if Q "$B" peer show carol --json | jq -e '.result.peer.endpoint_id == "'"$C_EP"'"' >/dev/null; then moved=1; break; fi
  sleep 0.2
done
[ -n "$moved" ] || { echo "FAIL: B still dials C's old endpoint" >&2; exit 1; }
echo "PASS: the contact learns the moved device from the announcement"
Q "$B" events --json --after "$CURSOR" | jq -e '[.result.events[] | select(.type == "message.received" or .type == "contact.request")] | length == 0' >/dev/null
echo "PASS: the announcement shows nothing on the contact's side"
CURSOR=$(Q "$C" events --json | jq -r '.result.events | last | .cursor // empty')
ok "send to the moved contact" Q "$B" send carol --text "found you" --json
W=$(Q "$C" wait --type message.received --after "$CURSOR" --json)
echo "$W" | jq -e '.result.events[0].data.text == "found you"' >/dev/null
echo "PASS: the contact's messages reach the moved device"

# Decline with --block: D's later messages are refused, with no new request.
# The card as JSON (what `status` prints as contact_ticket): its device set
# proves the endpoint, so no other flag is needed.
B_CARD=$(Q "$B" status --json | jq -c .result.contact_ticket)
ok "peer add (D one way, card JSON)" Q "$D" peer add "$B_CARD" --name bob --json
Q "$D" peer show bob --json | jq -e '.result.peer.id == "'"$B_PID"'" and .result.peer.endpoint_id == "'"$B_EP"'" and (.result.peer.device_set | startswith("d1."))' >/dev/null
echo "PASS: a card's JSON adds the contact at its signed endpoint"
# A card naming an endpoint its account did not sign is refused.
FORGED=$(echo "$B_CARD" | jq -c --arg ep "$D_EP" --arg addr "$D_ADDR" '.endpoint_id = $ep | .endpoint_addr = $addr | del(.device_set)')
S=$(Q "$D" peer add "$FORGED" --name mallory --json || true)
# (D holds B's signed set by now: "not one of the contact's signed devices".)
echo "$S" | jq -e '.ok == false and .error.code == "invalid_request" and (.error.message | contains("signed"))' >/dev/null
echo "PASS: a card naming an endpoint its account did not sign is refused"
ok "access allow (D->B send)" Q "$D" access allow "$B_PID" message.send --json
CURSOR=$(Q "$B" events --json | jq -r '.result.events | last | .cursor // empty')
ok "send (D, unknown to B)" Q "$D" send bob --text "buy now" --json
Q "$B" wait --type contact.request --after "$CURSOR" --json | jq -e '.result.events[0].data.peer_id == "'"$D_PID"'"' >/dev/null
REQ=$(Q "$B" request list --json | jq -r '.result.requests[0].request_id')
ok "request decline --block" sh -c "\"$NUF\" --socket '$B' request decline '$REQ' --block | grep -q blocked"
S=$(Q "$D" send bob --text "buy now!!" --retries 0 --json)
OPID=$(echo "$S" | jq -r .result.operation_id)
Q "$D" operation wait "$OPID" --json | jq -e '.result.operation.status == "failed"' >/dev/null
echo "PASS: a blocked sender is refused"
Q "$B" request list --json | jq -e '.result.requests | length == 0' >/dev/null
echo "PASS: no request from a blocked sender"
ok "request unblock" sh -c "\"$NUF\" --socket '$B' request unblock '$D_PID' | grep -qx unblocked"

# --- doorbell: an ask to a sleeping phone rings it ---------------------------
# G plays the phone: it gives F its doorbell key (IDFON-DOORBELL/1) and goes
# offline. F's daemon points at a stand-in edge; `ask` waits a moment, then
# rings G's doorbell (peer.doorbell): one POST to /<G>/_push/doorbell with
# F's own statement and a sealed name.
cat >"$work/edge.py" <<'PY'
import http.server, json, sys
log, portfile = sys.argv[1], sys.argv[2]
class Edge(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        with open(log, "a") as f:
            f.write(json.dumps({"path": self.path, "ticket": self.headers.get("x-idfon-ticket", ""),
                                "body": json.loads(body or b"{}")}) + "\n")
        reply = json.dumps({"rung": 1}).encode()
        self.send_response(200); self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(reply))); self.end_headers(); self.wfile.write(reply)
    def log_message(self, *args): pass
server = http.server.HTTPServer(("127.0.0.1", 0), Edge)
open(portfile, "w").write(str(server.server_address[1]))
server.serve_forever()
PY
python3 "$work/edge.py" "$work/edge.log" "$work/edge.port" &
pids="$pids $!"
for _ in $(seq 1 50); do [ -s "$work/edge.port" ] && break; sleep 0.1; done
F="$work/f/idfond.sock"
G="$work/g/idfond.sock"
mkdir -p "$work/f"
IDFON_EDGE_URL="http://127.0.0.1:$(cat "$work/edge.port")" "$core_target/release/idfond" --socket "$F" --data-dir "$work/f" &
pids="$pids $!"
wait_ready "$F" f
start_daemon g
F_EP=$(Q "$F" status --json | jq -r .result.identity.endpoint_id)
F_SET=$(Q "$F" status --json | jq -r .result.identity.device_set)
F_PID=$(Q "$F" status --json | jq -r .result.identity.public_key)
F_ADDR=$(Q "$F" status --json | jq -r '.result.ticket | implode')
G_EP=$(Q "$G" status --json | jq -r .result.identity.endpoint_id)
G_SET=$(Q "$G" status --json | jq -r .result.identity.device_set)
G_PID=$(Q "$G" status --json | jq -r .result.identity.public_key)
G_ADDR=$(Q "$G" status --json | jq -r '.result.ticket | implode')
Q "$F" peer add "$G_PID" --name phone --endpoint-id "$G_EP" --device-set "$G_SET" --endpoint-addr "$G_ADDR" --json >/dev/null
Q "$G" peer add "$F_PID" --name agent --endpoint-id "$F_EP" --device-set "$F_SET" --endpoint-addr "$F_ADDR" --json >/dev/null
Q "$F" access allow "$G_PID" message.send message.receive --json >/dev/null
Q "$G" access allow "$F_PID" message.send message.receive --json >/dev/null
# An X-Wing public key, which the daemon checks: ML-KEM-768's 1152 bytes of
# 12-bit coefficients below 3329 and its 32-byte seed, then X25519's 32 bytes.
DOORBELL_KEY=$(python3 -c '
import base64, os
c = [int.from_bytes(os.urandom(2), "little") % 3329 for _ in range(768)]
ek = b"".join(bytes([a & 255, a >> 8 | (b & 15) << 4, b >> 4]) for a, b in zip(c[::2], c[1::2]))
print(base64.b64encode(ek + os.urandom(64)).decode())')
Q "$G" send agent --text "$(printf 'IDFON-DOORBELL/2\nkey=%s' "$DOORBELL_KEY")" --json >/dev/null
kept=""
for _ in $(seq 1 50); do
  kept=$(Q "$F" peer show phone --json | jq -r '.result.peer.doorbell_key // empty')
  [ -n "$kept" ] && break
  sleep 0.1
done
[ "$kept" = "$DOORBELL_KEY" ] || { echo "FAIL: doorbell key not kept on the contact" >&2; exit 1; }
echo "PASS: a contact's doorbell key is kept"
ok "phone goes offline" Q "$G" shutdown
if Q "$F" ask "Deploy now?" --to phone --timeout 6s --json >"$work/ask-asleep.json" 2>/dev/null; then
  echo "FAIL: an unanswered ask exited 0" >&2; exit 1
fi
jq -e '.ok == false and .error.code == "timeout" and (.error.message | contains("it rang"))' "$work/ask-asleep.json" >/dev/null
jq -e --arg p "/$G_PID/_push/doorbell" --arg c "$F_PID" \
  'select(.path == $p) | (.ticket | length > 0) and .body.caller_id == $c and (.body.sealed | length > 44)' "$work/edge.log" >/dev/null
echo "PASS: an ask to a sleeping phone rings its doorbell"
ok "shutdown F" Q "$F" shutdown

# --- peer remove --------------------------------------------------------------
ok "peer remove" Q "$A" peer remove bob --json
Q "$A" peer list --json | jq -e '.result.peers | length == 0' >/dev/null
echo "PASS: peer remove leaves list empty"
S=$(Q "$A" access check --subject "$B_PID" --capability message.send --json)
echo "$S" | jq -e '.ok == true and .result.allowed == false' >/dev/null
echo "PASS: peer remove ends the contact's grants"

# --- blobs survive the provider's restart ------------------------------------
# The daemon serves its blob store from start, not only after a put in this run,
# so a ticket from before a restart still downloads (for others and for itself).
T2=$(Q "$A" put "$work/payload.bin")
ok "shutdown A (to restart it)" Q "$A" shutdown
"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" &
pids="$pids $!"
wait_ready "$A" A
Q "$B" get "$T2" >"$work/after-restart.bin"
cmp -s "$work/payload.bin" "$work/after-restart.bin"
echo "PASS: a ticket from before the provider restarted still downloads"
Q "$A" get "$T2" >"$work/after-restart-own.bin"
cmp -s "$work/payload.bin" "$work/after-restart-own.bin"
echo "PASS: the provider reads its own pre-restart ticket"

# --- a stale autostarted daemon restarts, unless busy -----------------------
# The CLI autostarts idfond for a socket nobody serves; once the daemon code
# on disk changes (touching the dylib stands in for a rebuild), the next
# command restarts it, but not while another client is connected.
# scripts/lib/core.sh sets IDFON_NO_AUTOSTART=1 (no daemon behind a script's
# back); this section turns autostart back on.
N="$work/n/idfond.sock"
mkdir -p "$work/n"
if Q "$N" status 2>"$work/n.err"; then
  echo "FAIL: IDFON_NO_AUTOSTART=1 started a daemon" >&2
  exit 1
fi
grep -q 'IDFON_NO_AUTOSTART' "$work/n.err" && [ ! -S "$N" ]
echo "PASS: IDFON_NO_AUTOSTART=1 refuses to start a daemon"
QA() { IDFON_NO_AUTOSTART=0 "$NUF" --socket "$1" "${@:2}"; }
E="$work/e/idfond.sock"
mkdir -p "$work/e"
QA "$E" status --json | jq -e '.result.autostarted == true and .result.host == "idfond" and .result.build.stale == false and (.result.build.image | endswith("libiroh_c_ffi.dylib"))' >/dev/null
echo "PASS: an autostarted daemon reports its build"
QA "$E" wait --timeout 4s --json >/dev/null 2>&1 &
waiter=$!
sleep 0.5
touch "$core_target/release/libiroh_c_ffi.dylib"
QA "$E" status 2>"$work/e.busy" >/dev/null
grep -q busy "$work/e.busy" && ! grep -q restarted "$work/e.busy"
echo "PASS: a busy stale daemon keeps running"
wait "$waiter" || true # no event in 4s: exits non-zero
QA "$E" status 2>"$work/e.idle" >/dev/null
grep -q 'restarted the daemon' "$work/e.idle"
QA "$E" status --json | jq -e '.result.build.stale == false and .result.autostarted == true' >/dev/null
echo "PASS: an idle stale daemon restarts on the next command"
ok "shutdown (autostarted)" QA "$E" shutdown

# --- shutdown (last: A goes away here; do not touch A afterwards) ------------
ok "shutdown" Q "$A" shutdown
fails "shutdown when down (no auto-start)" Q "$A" shutdown

echo "PASS: idfon CLI surface test"
