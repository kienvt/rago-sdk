#!/usr/bin/env python3
"""PreToolUse hook for Rago SDK: blocks destructive commands and raw API key leaks."""

import json
import re
import sys


def main() -> None:
    try:
        payload = json.load(sys.stdin)
    except Exception:
        print(json.dumps({"decision": "allow"}))
        return

    tool_call = payload.get("toolCall") or {}
    args = tool_call.get("args") or {}
    cmd = str(args.get("CommandLine") or "")

    deny_patterns = [
        (r"\brm\s+-rf\s+/(?:\s|$)", "Blocked destructive root deletion command."),
        (
            r"\bgit\s+push\b[^\n]*(--force|-f)\b",
            "Blocked force-push; ask the user explicitly before rewriting remote history.",
        ),
        (
            r"\bgit\s+reset\s+--hard\b",
            "Blocked hard reset; verify no uncommitted work is lost.",
        ),
        (
            r"(?i)(echo|printf)\s+[^\n]*sk-[A-Za-z0-9_-]{20,}",
            "Blocked potential raw API key literal in shell command.",
        ),
    ]

    for pattern, reason in deny_patterns:
        if re.search(pattern, cmd):
            print(json.dumps({"decision": "deny", "reason": reason}))
            return

    print(json.dumps({"decision": "allow"}))


if __name__ == "__main__":
    main()
