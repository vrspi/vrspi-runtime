#!/usr/bin/env python3
"""Insert or replace one managed server block in the shared nginx.conf.

Scripted edits to this file have gone wrong here before by doing index
arithmetic on nested blocks and reporting success while changing nothing, so
this verifies rather than trusts:
- Without `--replace`, an existing marker is a clean no-op.
- With `--replace`, an existing managed block is located by its marker and its
  enclosing `server { ... }` braces are counted explicitly before replacement.
- Brace balance is checked across the entire file, a timestamped backup is kept,
  and `nginx -t` runs immediately with automatic rollback on failure.
"""
from __future__ import annotations

import datetime
import os
import pathlib
import shutil
import subprocess
import sys

# Overridable so the exact edit can be rehearsed against a copy first.
CONF = pathlib.Path(os.environ.get("NGINX_CONF", "/usr/local/nginx/nginx.conf"))
CONTAINER = os.environ.get("NGINX_CONTAINER", "nginx_reverse_proxy")


def replace_managed_block(text: str, block: str, marker: str) -> tuple[str, int, int]:
    """Replaces the comment header + `server { ... }` block tagged by `marker`.

    Returns `(updated_text, removed_open_braces, removed_close_braces)`.
    """
    marker_pos = text.find(marker)
    if marker_pos == -1:
        raise ValueError(f"marker '{marker}' not found")

    # Walk back to the start of the contiguous comment block right above the
    # marker so repeated replacements do not accumulate duplicate comment headers.
    lines = text.splitlines(keepends=True)
    offset = 0
    marker_line = None
    for idx, line in enumerate(lines):
        if offset <= marker_pos < offset + len(line):
            marker_line = idx
            break
        offset += len(line)
    if marker_line is None:
        raise ValueError(f"could not locate line for marker '{marker}'")

    start_line = marker_line
    while start_line > 0 and lines[start_line - 1].lstrip().startswith("#"):
        start_line -= 1
    start_idx = sum(len(line) for line in lines[:start_line])

    # Find the `server {` opening brace after the marker and count braces to
    # the matching closing `}` of that server block.
    server_pos = text.find("server", marker_pos)
    if server_pos == -1:
        raise ValueError(f"no 'server' block follows marker '{marker}'")
    first_open = text.find("{", server_pos)
    if first_open == -1:
        raise ValueError(f"unclosed 'server' header after marker '{marker}'")

    depth = 0
    end_idx = None
    in_comment = False
    for pos in range(first_open, len(text)):
        ch = text[pos]
        if ch == "\n":
            in_comment = False
            continue
        if in_comment:
            continue
        if ch == "#":
            in_comment = True
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                end_idx = pos + 1
                break
            if depth < 0:
                raise ValueError("unbalanced closing brace inside managed block")

    if end_idx is None:
        raise ValueError(f"unterminated 'server' block for marker '{marker}'")
    if end_idx < len(text) and text[end_idx] == "\n":
        end_idx += 1

    removed = text[start_idx:end_idx]
    replacement = block.rstrip() + "\n"
    updated = text[:start_idx] + replacement + text[end_idx:]
    return updated, removed.count("{"), removed.count("}")


def main() -> int:
    args = sys.argv[1:]
    replace = False
    if "--replace" in args:
        replace = True
        args.remove("--replace")
    if len(args) != 2:
        print("usage: insert-nginx-block.py [--replace] <block file> <marker>", file=sys.stderr)
        return 2

    block_path, marker = pathlib.Path(args[0]), args[1]
    text = CONF.read_text(encoding="utf-8")
    block = block_path.read_text(encoding="utf-8")

    if marker not in block:
        print(f"refusing: '{marker}' is not in {block_path.name}", file=sys.stderr)
        return 1

    if marker in text:
        if not replace:
            print(f"'{marker}' is already in nginx.conf; nothing to do")
            return 0
        try:
            updated, removed_open, removed_close = replace_managed_block(text, block, marker)
        except ValueError as error:
            print(f"refusing: {error}", file=sys.stderr)
            return 1
        if updated == text:
            print(f"'{marker}' in nginx.conf already matches {block_path.name}; nothing to do")
            return 0
        expected_open = text.count("{") - removed_open + block.count("{")
        expected_close = text.count("}") - removed_close + block.count("}")
    else:
        stripped = text.rstrip()
        close = stripped.rfind("}")
        if close == -1:
            print("could not find the closing brace of http {}", file=sys.stderr)
            return 1
        updated = text[:close] + "\n" + block.rstrip() + "\n\n" + text[close:]
        expected_open = text.count("{") + block.count("{")
        expected_close = text.count("}") + block.count("}")

    for brace, expected in (("{", expected_open), ("}", expected_close)):
        if updated.count(brace) != expected:
            print(
                f"refusing: '{brace}' count is {updated.count(brace)}, expected {expected}",
                file=sys.stderr,
            )
            return 1

    backup = CONF.with_name(
        f"nginx.conf.bak-{datetime.datetime.now():%Y-%m-%d-%H%M%S}"
    )
    shutil.copy2(CONF, backup)
    CONF.write_text(updated, encoding="utf-8")

    if marker not in CONF.read_text(encoding="utf-8"):
        shutil.copy2(backup, CONF)
        print("refusing: the edit did not land; restored the backup", file=sys.stderr)
        return 1

    if os.environ.get("SKIP_NGINX_TEST") != "1":
        test = subprocess.run(
            ["docker", "exec", CONTAINER, "nginx", "-t"],
            capture_output=True,
            text=True,
        )
        if test.returncode != 0:
            shutil.copy2(backup, CONF)
            print(test.stdout + test.stderr, file=sys.stderr)
            print("nginx -t failed; restored the backup and changed nothing", file=sys.stderr)
            return 1
        print("nginx -t passed")

    action = "updated" if replace and marker in text else "inserted"
    print(f"{action} {block_path.name}; backup at {backup}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
