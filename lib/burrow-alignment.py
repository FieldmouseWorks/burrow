#!/usr/bin/env python3
"""Check burrow flake/workflow pin alignment and AGENTS.md house:* blocks."""

from __future__ import annotations

import json
import pathlib
import re
import sys

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
WORKFLOW_BURROW_RE = re.compile(r"FieldmouseWorks/burrow/[^@\s\"']+?@([^\s\"']+)")
BEGIN_RE = re.compile(r"^<!-- house:([a-z0-9_-]+) v1 begin\b.*-->$")
END_RE = re.compile(r"^<!-- house:([a-z0-9_-]+) end -->$")


def check_pins(root: pathlib.Path, errors: list[str]) -> None:
    lock_path = root / "flake.lock"
    if not lock_path.is_file():
        return

    try:
        lock = json.loads(lock_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        errors.append(f"flake.lock: unreadable JSON: {exc}")
        return

    locked_rev = lock.get("nodes", {}).get("burrow", {}).get("locked", {}).get("rev")
    if not locked_rev:
        return

    if not isinstance(locked_rev, str) or not HEX40_RE.fullmatch(locked_rev):
        errors.append(
            f"flake.lock: nodes.burrow.locked.rev {locked_rev!r} is not a 40-char commit SHA"
        )
        return

    flake_path = root / "flake.nix"
    if flake_path.is_file():
        for lineno, line in enumerate(
            flake_path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            code = line.split("#", 1)[0]
            if "fieldmouseworks/burrow" in code.lower() and "rev=" in code:
                errors.append(
                    f"flake.nix:{lineno}: inputs.burrow.url must not hardcode rev=; let flake.lock pin burrow"
                )

    workflows_dir = root / ".github" / "workflows"
    if workflows_dir.is_dir():
        paths = sorted(
            [*workflows_dir.glob("*.yml"), *workflows_dir.glob("*.yaml")],
            key=lambda p: p.name,
        )
        for wf in paths:
            rel = wf.relative_to(root).as_posix()
            for lineno, line in enumerate(
                wf.read_text(encoding="utf-8").splitlines(), start=1
            ):
                code = line.split("#", 1)[0]
                for ref in WORKFLOW_BURROW_RE.findall(code):
                    if ref != locked_rev:
                        errors.append(
                            f"{rel}:{lineno}: burrow workflow ref {ref} disagrees with flake.lock burrow rev {locked_rev}"
                        )


def load_canonical_house(house_dir: pathlib.Path) -> dict[str, str]:
    canon: dict[str, str] = {}
    for p in sorted(house_dir.glob("*.md")):
        canon[p.stem] = p.read_text(encoding="utf-8").strip()
    return canon


def check_agents_house(
    root: pathlib.Path, canon: dict[str, str], errors: list[str]
) -> None:
    agents_path = root / "AGENTS.md"
    if not agents_path.is_file():
        return

    lines = agents_path.read_text(encoding="utf-8").splitlines()
    seen: set[str] = set()
    active_name: str | None = None
    active_start = 0
    active_lines: list[str] = []

    for lineno, line in enumerate(lines, start=1):
        stripped = line.strip()
        begin = BEGIN_RE.match(stripped)
        if begin:
            name = begin.group(1)
            if active_name is not None:
                errors.append(
                    f"AGENTS.md:{lineno}: nested house:{name} begin inside unclosed house:{active_name} (opened line {active_start})"
                )
                return
            active_name = name
            active_start = lineno
            active_lines = [line]
            continue

        end = END_RE.match(stripped)
        if end:
            name = end.group(1)
            if active_name is None:
                errors.append(
                    f"AGENTS.md:{lineno}: unmatched house:{name} end marker"
                )
                continue
            if name != active_name:
                errors.append(
                    f"AGENTS.md:{lineno}: mismatched house:{name} end marker (expected house:{active_name} end from line {active_start})"
                )
                active_name = None
                active_lines = []
                continue

            active_lines.append(line)
            extracted = "\n".join(active_lines).strip()
            if name in seen:
                errors.append(
                    f"AGENTS.md:{active_start}: duplicate house:{name} block"
                )
            elif name not in canon:
                errors.append(
                    f"AGENTS.md:{active_start}: unknown house:{name} block (no FieldmouseWorks/burrow house/{name}.md)"
                )
            elif extracted != canon[name]:
                errors.append(
                    f"AGENTS.md:{active_start}: house:{name} block drifted from FieldmouseWorks/burrow house/{name}.md"
                )
            seen.add(name)
            active_name = None
            active_lines = []
            continue

        if active_name is not None:
            active_lines.append(line)

    if active_name is not None:
        errors.append(
            f"AGENTS.md:{active_start}: unclosed house:{active_name} begin marker"
        )


def main() -> int:
    if len(sys.argv) != 3:
        print(
            "usage: burrow-alignment.py <repo-root> <house-dir>",
            file=sys.stderr,
        )
        return 2

    root = pathlib.Path(sys.argv[1])
    house_dir = pathlib.Path(sys.argv[2])
    canon = load_canonical_house(house_dir)
    if not canon:
        print(f"{house_dir}: no canonical house/*.md files found", file=sys.stderr)
        return 2

    errors: list[str] = []
    check_pins(root, errors)
    check_agents_house(root, canon, errors)

    for err in errors:
        print(err, file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
