#!/usr/bin/env python3
"""PostToolUse hook for Rago SDK: auto-runs rustfmt on edited .rs files if installed."""

import json
import os
import shutil
import subprocess
import sys


def main() -> None:
    try:
        payload = json.load(sys.stdin)
    except Exception:
        print("{}")
        return

    tool_call = payload.get("toolCall") or {}
    args = tool_call.get("args") or {}
    path = str(args.get("Path") or "")

    if path.endswith(".rs") and os.path.isfile(path) and shutil.which("rustfmt"):
        try:
            subprocess.run(
                ["rustfmt", "--edition", "2024", path],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
                check=False,
            )
        except Exception:
            pass

    print("{}")


if __name__ == "__main__":
    main()
