"""Prints the model an Eve agent's build was compiled for (empty if unbuilt).

Usage: python3 scripts/lib/eve-model.py agents/<agent>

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
name = re.escape(json.loads((agent_dir / "package.json").read_text(encoding="utf-8"))["name"])
match = re.search(r'"name"\s*:\s*"' + name + r'"[\s\S]*?"model"\s*:\s*\{[^{}]*?"id"\s*:\s*"([^"]+)"', text)
print(match.group(1) if match else "")
