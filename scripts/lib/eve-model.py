"""Prints the model an Eve agent's build was compiled for.

Usage: python3 scripts/lib/eve-model.py agents/<agent>

Prints the model id, `dynamic` when the agent picks its model at runtime
(`defineDynamic`: one build serves every model), or nothing when the agent is
not built or its manifest entry is not found.

Eve compiles the model into the agent manifest, embedded in the Nitro server
as an escaped JSON string under the agent's package name. Instances of one
agent share that build (scripts/live-voice-serve.sh, scripts/agent.sh).
"""

import json
import re
import sys
from pathlib import Path

agent_dir = Path(sys.argv[1])
manifest = agent_dir / ".output/server/_chunks/node-server.mjs"
if not manifest.is_file():
    sys.exit(0)
text = manifest.read_text(encoding="utf-8").replace('\\"', '"')
name = json.loads((agent_dir / "package.json").read_text(encoding="utf-8"))["name"]
start = text.find(f'"name":"{name}"')
if start < 0:
    sys.exit(0)
# The agent's own entry ends where the compiled manifest's kind follows it.
end = text.find('"kind":"eve-agent-compiled-manifest"', start)
entry = text[start : end if end > 0 else start + 4000]
if '"dynamicModel":' in entry:
    print("dynamic")
    sys.exit(0)
match = re.search(r'"model"\s*:\s*\{[^{}]*?"id"\s*:\s*"([^"]+)"', entry)
print(match.group(1) if match else "")
