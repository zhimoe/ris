#!/usr/bin/env python3
"""Workspace policy checks: lint inheritance and dependency boundaries."""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Internal production dependency allow-list. Dev-dependencies are checked
# separately by cargo and are ignored here.
ALLOWED_INTERNAL_DEPS: dict[str, set[str]] = {
    "ris-protocol": set(),
    "ris-sandbox": set(),
    "ris-skills": set(),
    "ris-mcp": set(),
    "ris-provider": {"ris-protocol"},
    "ris-store": {"ris-protocol"},
    "ris-client": {"ris-protocol"},
    "ris-tui": {"ris-protocol"},
    "ris-core": {
        "ris-protocol",
        "ris-provider",
        "ris-sandbox",
        "ris-mcp",
        "ris-skills",
        "ris-store",
    },
    "ris-server": {"ris-core", "ris-protocol"},
    # The CLI is the application composition root and may depend on all
    # internal crates.
    "ris-cli": {
        "ris-protocol",
        "ris-provider",
        "ris-sandbox",
        "ris-mcp",
        "ris-skills",
        "ris-store",
        "ris-core",
        "ris-client",
        "ris-server",
        "ris-tui",
    },
}


def check_lint_inheritance() -> list[str]:
    errors: list[str] = []
    root_toml = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    members = root_toml.get("workspace", {}).get("members", [])
    if not members:
        errors.append("Root Cargo.toml defines no workspace members")
        return errors

    for member in members:
        manifest_path = ROOT / member / "Cargo.toml"
        data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        lints = data.get("lints")
        if not isinstance(lints, dict) or lints.get("workspace") is not True:
            errors.append(
                f"{member}/Cargo.toml must declare `[lints]` with `workspace = true`"
            )
    return errors


def check_dependency_boundaries() -> list[str]:
    errors: list[str] = []
    try:
        out = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError) as exc:
        return [f"cannot run `cargo metadata`: {exc}"]
    meta = json.loads(out)
    members = {pkg["name"]: pkg for pkg in meta["packages"]}
    internal = set(members)

    for name in sorted(members):
        if name not in ALLOWED_INTERNAL_DEPS:
            errors.append(
                f"dependency policy: workspace crate `{name}` is not listed in "
                "ALLOWED_INTERNAL_DEPS in scripts/check-workspace.py"
            )
            continue
        allowed = ALLOWED_INTERNAL_DEPS[name]
        pkg = members[name]
        for dep in pkg.get("dependencies", []):
            if dep.get("kind") == "dev":
                continue
            target = dep["name"]
            if target not in internal:
                continue
            if target not in allowed:
                errors.append(
                    f"dependency policy violation: source `{name}` -> target `{target}` "
                    f"(rule: allowed internal deps for `{name}` are "
                    f"{sorted(allowed) or 'none'})"
                )

    # Production internal dependency graph must be acyclic.
    graph: dict[str, list[str]] = {name: [] for name in members}
    for name, pkg in members.items():
        for dep in pkg.get("dependencies", []):
            if dep.get("kind") == "dev":
                continue
            if dep["name"] in internal:
                graph[name].append(dep["name"])

    state: dict[str, int] = {}  # 0/absent=unvisited, 1=visiting, 2=done
    stack: list[str] = []

    def visit(node: str) -> None:
        state[node] = 1
        stack.append(node)
        for nxt in sorted(graph[node]):
            if state.get(nxt, 0) == 1:
                cycle = stack[stack.index(nxt) :] + [nxt]
                errors.append(
                    "dependency cycle: " + " -> ".join(cycle)
                )
            elif state.get(nxt, 0) == 0:
                visit(nxt)
        stack.pop()
        state[node] = 2

    for node in sorted(graph):
        if state.get(node, 0) == 0:
            visit(node)
    return errors


def main() -> int:
    errors = check_lint_inheritance()
    errors.extend(check_dependency_boundaries())
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print("Workspace policy checks passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
