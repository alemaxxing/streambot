#!/usr/bin/env python3
"""Fail when the reference docs drift from src/.

Headings are the inventory:

- docs/configuration.md: `### STREAMBOT_NAME` and `### --flag` or `### -h`
- docs/http-api.md: `### GET /path` (also POST, PUT, PATCH, DELETE)

Every such item in src/ must be a heading, and every heading must exist in src/.
Every STREAMBOT_ token in the reference docs must exist in src/.
A --flag on a cargo, docker, or git line is ignored only when it is in the foreign-flag list. Every other --flag must exist in src/main.rs.
Every /api/ path and /assets/ file named in docs/http-api.md must exist in src/http.rs.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SRC = ROOT / "src"

ENV_RE = re.compile(r"STREAMBOT_[A-Z0-9_]+")
FLAG_RE = re.compile(r"--[a-z0-9]+(?:-[a-z0-9]+)*")
HEAD_ENV_RE = re.compile(r"^### (STREAMBOT_[A-Z0-9_]+)$", re.M)
HEAD_FLAG_RE = re.compile(r"^### (--[a-z0-9]+(?:-[a-z0-9]+)*|-h)$", re.M)
HEAD_ROUTE_RE = re.compile(r"^### (GET|POST|PUT|PATCH|DELETE) (\S+)$", re.M)
ROUTE_RE = re.compile(r'^[ \t]*\.route\(\s*"([^"]+)"\s*,(.*)\)[ \t]*$', re.M)
METHOD_RE = re.compile(r"(?:^|[^A-Za-z])(get|post|put|patch|delete)\(")
FENCE_RE = re.compile(r"^```.*?^```", re.M | re.S)
ASSET_FN_RE = re.compile(r"fn asset_response\(path: &str\).*?\n\}", re.S)
ASSET_ARM_RE = re.compile(r'"([^"]+)"\s*=>')
# Flags that belong to another tool. They are ignored only on a line whose
# first token is that tool, so a Stream Bot flag still has to exist in main.rs.
FOREIGN_FLAGS = {
    "--all-features",
    "--all-targets",
    "--bin",
    "--build",
    "--color",
    "--detach",
    "--env-file",
    "--example",
    "--features",
    "--locked",
    "--message",
    "--name",
    "--offline",
    "--quiet",
    "--release",
    "--rm",
    "--verbose",
}

ENV_DOCS = (
    "docs/configuration.md",
    "docs/http-api.md",
    "docs/security.md",
    "docs/architecture.md",
    "docs/decisions.md",
    "docs/v1-proof.md",
)
FLAG_DOCS = (
    "docs/configuration.md",
    "docs/http-api.md",
    "docs/security.md",
    "docs/architecture.md",
)
FOREIGN_COMMANDS = {"cargo", "docker", "git", "python3", "sudo", "apt-get", "npm"}


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def code_envs(text: str) -> set[str]:
    return set(ENV_RE.findall(text))


def code_flags(main: str) -> set[str]:
    flags = set(FLAG_RE.findall(main))
    if '"-h"' in main:
        flags.add("-h")
    return flags


def code_routes(http: str) -> set[tuple[str, str]]:
    calls = len(re.findall(r"\.route\(", http))
    matches = ROUTE_RE.findall(http)
    if len(matches) != calls:
        raise SystemExit(
            f"parsed {len(matches)} .route calls, found {calls}; update the route parser"
        )
    found: set[tuple[str, str]] = set()
    for path, rest in matches:
        methods = {method.upper() for method in METHOD_RE.findall(rest)}
        if not methods:
            raise SystemExit(f"no HTTP method parsed for route {path}")
        for method in methods:
            found.add((method, path))
    if not found:
        raise SystemExit("no routes parsed from src/http.rs")
    return found


def asset_files(http: str) -> set[str]:
    match = ASSET_FN_RE.search(http)
    if not match:
        raise SystemExit("fn asset_response not found in src/http.rs")
    files = set(ASSET_ARM_RE.findall(match.group(0)))
    if not files:
        raise SystemExit("no asset files parsed from asset_response")
    return files


def heading_envs(text: str) -> set[str]:
    return set(HEAD_ENV_RE.findall(text))


def heading_flags(text: str) -> set[str]:
    return set(HEAD_FLAG_RE.findall(text))


def heading_routes(text: str) -> set[tuple[str, str]]:
    return {(method, path) for method, path in HEAD_ROUTE_RE.findall(text)}


def compare(kind: str, code: set, docs: set) -> list[str]:
    errors = []
    for item in sorted(code - docs, key=str):
        errors.append(f"{kind} in code but not in the docs: {item}")
    for item in sorted(docs - code, key=str):
        errors.append(f"{kind} in the docs but not in code: {item}")
    return errors


def prose_and_fences(text: str) -> tuple[str, list[str]]:
    fences = FENCE_RE.findall(text)
    prose = FENCE_RE.sub("", text)
    return prose, fences


def foreign_command(line: str) -> bool:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        return True
    first = stripped.split()[0]
    if first in {"$", ">", "\\"}:
        return False
    return first in FOREIGN_COMMANDS or first.startswith("docker")


def flag_errors(text: str, code: set[str], label: str) -> list[str]:
    errors = []
    prose, fences = prose_and_fences(text)
    for name in sorted(set(FLAG_RE.findall(prose)) - code):
        errors.append(f"flag in {label} but not in src/main.rs: {name}")
    for block in fences:
        for line in block.splitlines():
            allowed = FOREIGN_FLAGS if foreign_command(line) else set()
            for name in sorted(set(FLAG_RE.findall(line)) - code - allowed):
                errors.append(f"flag in {label} but not in src/main.rs: {name}")
    return errors


def path_errors(http_doc: str, routes: set[tuple[str, str]], assets: set[str]) -> list[str]:
    code_paths = {path for _, path in routes}
    errors = []
    seen: set[str] = set()
    for line in http_doc.splitlines():
        if line.startswith("### "):
            continue
        for match in re.finditer(r"`([^`\n]+)`", line):
            token = match.group(1)
            method_path = re.fullmatch(
                r"(?:GET|POST|PUT|PATCH|DELETE)[ ]+(\S+)", token
            )
            path = method_path.group(1) if method_path else token
            if path in seen:
                continue
            if path.startswith("/api/") or path in {"/", "/favicon.svg", "/area-capture.js"}:
                seen.add(path)
                if path not in code_paths:
                    errors.append(f"path in docs/http-api.md but not in src/http.rs: {path}")
            elif path.startswith("/assets/"):
                seen.add(path)
                rest = path.removeprefix("/assets/")
                if rest != "{*path}" and rest not in assets:
                    errors.append(
                        f"asset in docs/http-api.md but not in asset_response: {path}"
                    )
    return errors


def self_test() -> None:
    errors: list[str] = []
    sample = (
        '.route("/api/whip", post(whip_offer).delete(whip_stop))\n'
        '.route("/api/destinations/{id}", axum::routing::delete(remove))\n'
    )
    routes = code_routes(sample)
    expect = {
        ("POST", "/api/whip"),
        ("DELETE", "/api/whip"),
        ("DELETE", "/api/destinations/{id}"),
    }
    if routes != expect:
        errors.append(f"routes parsed as {routes}")
    flags = code_flags('"--listen" => {}\n"--help" | "-h" => {}\n')
    if flags != {"--listen", "--help", "-h"}:
        errors.append(f"flags parsed as {flags}")
    text = (
        "### STREAMBOT_HTTP\n### --listen\n### -h\n"
        "### GET /api/status\n### DELETE /api/whip\n"
    )
    if heading_envs(text) != {"STREAMBOT_HTTP"}:
        errors.append("env headings")
    if heading_flags(text) != {"--listen", "-h"}:
        errors.append("flag headings")
    if heading_routes(text) != {("GET", "/api/status"), ("DELETE", "/api/whip")}:
        errors.append("route headings")
    if compare("env", {"STREAMBOT_HTTP"}, set()) == []:
        errors.append("missing env did not fail")
    if compare("env", set(), {"STREAMBOT_GONE"}) == []:
        errors.append("extra env did not fail")
    prose = "The interval is fixed.\n```bash\ncargo build --release\nstreambot --listen 127.0.0.1:1935\n```\n"
    flagged = flag_errors(prose, {"--listen"}, "sample")
    if flagged:
        errors.append(f"cargo --release was rejected: {flagged}")
    bogus = flag_errors("See `--gone` in prose.", {"--listen"}, "sample")
    if not bogus:
        errors.append("prose --gone was accepted")
    sneaky = flag_errors(
        "```bash\ncargo build --gone\n```\n",
        {"--listen"},
        "sample",
    )
    if not sneaky:
        errors.append("cargo --gone was accepted")
    assets = asset_files(
        'fn asset_response(path: &str) -> Response {\n    match path {\n'
        '        "tokens.css" => css("x"),\n        _ => missing,\n    }\n}\n'
    )
    if assets != {"tokens.css"}:
        errors.append(f"assets parsed as {assets}")
    if errors:
        raise SystemExit("check-docs self-test failed:\n" + "\n".join(errors))


def main() -> int:
    self_test()
    main_rs = read(SRC / "main.rs")
    http_rs = read(SRC / "http.rs")
    src_text = "\n".join(read(path) for path in sorted(SRC.rglob("*.rs")))
    config = read(ROOT / "docs" / "configuration.md")
    http_doc = read(ROOT / "docs" / "http-api.md")
    envs = code_envs(src_text)
    flags = code_flags(main_rs)
    routes = code_routes(http_rs)
    assets = asset_files(http_rs)
    errors: list[str] = []
    errors += compare("env", envs, heading_envs(config))
    errors += compare("flag", flags, heading_flags(config))
    errors += compare(
        "route",
        {f"{method} {path}" for method, path in routes},
        {f"{method} {path}" for method, path in heading_routes(http_doc)},
    )
    for rel in ENV_DOCS:
        text = read(ROOT / rel)
        for name in sorted(code_envs(text) - envs):
            errors.append(f"env in {rel} but not in src: {name}")
    for rel in FLAG_DOCS:
        errors += flag_errors(read(ROOT / rel), flags, rel)
    errors += path_errors(http_doc, routes, assets)
    if errors:
        print("\n".join(errors))
        return 1
    print(
        f"docs check ok: {len(envs)} env, {len(flags)} flags, "
        f"{len(routes)} routes, {len(assets)} assets"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
