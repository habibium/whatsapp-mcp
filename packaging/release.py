#!/usr/bin/env python3
"""Version bumps and the files the release workflow fills in."""

import base64
import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLACEHOLDER_SHA = "0" * 64
REPO = "https://github.com/habibium/whatsapp-mcp"

FORMULA_SHA = {
    "@SHA256_X86_64_UNKNOWN_LINUX_GNU@": "x86_64-unknown-linux-gnu",
    "@SHA256_AARCH64_UNKNOWN_LINUX_GNU@": "aarch64-unknown-linux-gnu",
    "@SHA256_AARCH64_APPLE_DARWIN@": "aarch64-apple-darwin",
    "@SHA256_X86_64_APPLE_DARWIN@": "x86_64-apple-darwin",
}


def main() -> None:
    command, *args = sys.argv[1:]
    if command == "set-version":
        set_version(args[0])
    elif command == "stage-manifest":
        stage_manifest(Path(args[0]), args[1])
    elif command == "fill-server-json":
        fill_server_json(Path(args[0]), Path(args[1]), args[2])
    elif command == "render-formula":
        render_formula(args[0], Path(args[1]), Path(args[2]))
    elif command == "tap-body":
        tap_body(Path(args[0]), args[1], args[2], args[3], Path(args[4]))
    else:
        raise SystemExit(f"unknown command {command}")


def set_version(version: str) -> None:
    require_version(version)
    cargo = ROOT / "Cargo.toml"
    cargo.write_text(replace_workspace_version(cargo.read_text(), version))
    dep = ROOT / "crates" / "whatsapp-mcp" / "Cargo.toml"
    dep.write_text(replace_core_version(dep.read_text(), version))
    manifest = read_json(ROOT / "mcpb" / "manifest.json")
    manifest["version"] = version
    write_json(ROOT / "mcpb" / "manifest.json", manifest)
    server = read_json(ROOT / "server.json")
    server["version"] = version
    package = server["packages"][0]
    package["identifier"] = mcpb_url(version)
    # The real hash is computed when the bundle exists, and shipped as a release asset.
    package["fileSha256"] = PLACEHOLDER_SHA
    write_json(ROOT / "server.json", server)


def stage_manifest(dest: Path, version: str) -> None:
    require_version(version)
    manifest = read_json(ROOT / "mcpb" / "manifest.json")
    manifest["version"] = version
    write_json(dest, manifest)


def fill_server_json(mcpb: Path, dest: Path, version: str) -> None:
    require_version(version)
    digest = sha256(mcpb)
    server = read_json(ROOT / "server.json")
    server["version"] = version
    package = server["packages"][0]
    package["identifier"] = mcpb_url(version)
    package["fileSha256"] = digest
    write_json(dest, server)
    mcpb.with_name(mcpb.name + ".sha256").write_text(f"{digest}  {mcpb.name}\n")


def render_formula(version: str, checksums: Path, dest: Path) -> None:
    require_version(version)
    text = (ROOT / "packaging" / "homebrew" / "whatsapp-mcp.rb.tmpl").read_text()
    text = text.replace("@VERSION@", version)
    for token, target in FORMULA_SHA.items():
        name = f"whatsapp-mcp-{version}-{target}.tar.gz.sha256"
        text = text.replace(token, read_sha(checksums / name))
    if "@" in text:
        raise SystemExit("the formula still has a placeholder")
    dest.write_text(text)


def tap_body(formula: Path, version: str, branch: str, sha: str, dest: Path) -> None:
    require_version(version)
    body = {
        "message": f"whatsapp-mcp {version}",
        "content": base64.b64encode(formula.read_bytes()).decode(),
        "branch": branch,
    }
    if sha:
        body["sha"] = sha
    dest.write_text(json.dumps(body))


def mcpb_url(version: str) -> str:
    return f"{REPO}/releases/download/v{version}/whatsapp-mcp-{version}.mcpb"


def replace_workspace_version(text: str, version: str) -> str:
    lines = text.splitlines(keepends=True)
    in_package = False
    replaced = False
    out = []
    for line in lines:
        stripped = line.strip()
        if stripped == "[workspace.package]":
            in_package = True
        elif stripped.startswith("[") and stripped.endswith("]"):
            in_package = False
        if in_package and re.fullmatch(r'version = "[^"]+"\n?', line):
            line = f'version = "{version}"\n'
            replaced = True
        out.append(line)
    if not replaced:
        raise SystemExit("workspace version was not found")
    return "".join(out)


def replace_core_version(text: str, version: str) -> str:
    pattern = re.compile(r'(whatsapp-core = \{[^}]*\bversion = ")[^"]+(")')
    new, count = pattern.subn(rf"\g<1>{version}\2", text, count=1)
    if count != 1:
        raise SystemExit("whatsapp-core dependency version was not found")
    return new


def read_sha(path: Path) -> str:
    digest = path.read_text().split()[0].lower()
    if re.fullmatch(r"[0-9a-f]{64}", digest) is None:
        raise SystemExit(f"{path} is not a sha256")
    return digest


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def read_json(path: Path) -> dict:
    return json.loads(path.read_text())


def write_json(path: Path, data: dict) -> None:
    path.write_text(json.dumps(data, indent=2) + "\n")


def require_version(version: str) -> None:
    if re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version) is None:
        raise SystemExit(f"version must look like 0.1.0, not {version}")


if __name__ == "__main__":
    main()
