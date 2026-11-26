#!/usr/bin/env python3
"""Make Clippy JSON span paths relative to each crate manifest.

Cargo prints workspace diagnostics relative to the workspace root. SonarQube
joins that path with the crate manifest directory, which doubles a member
prefix. Paths outside the repository are left unchanged.
"""

import json
import sys
from pathlib import Path


def resolved_in_repo(file_name, repo_root):
    path = Path(file_name)
    if not path.is_absolute():
        path = repo_root / path
    try:
        resolved = path.resolve()
        resolved.relative_to(repo_root)
    except (OSError, ValueError):
        return None
    return resolved


def rewrite_span(span, manifest_dir, repo_root):
    file_name = span.get("file_name")
    if isinstance(file_name, str) and file_name:
        resolved = resolved_in_repo(file_name, repo_root)
        if resolved is not None:
            try:
                span["file_name"] = resolved.relative_to(manifest_dir).as_posix()
            except ValueError:
                span["file_name"] = resolved.as_posix()
    expansion = span.get("expansion")
    if isinstance(expansion, dict):
        inner = expansion.get("span")
        if isinstance(inner, dict):
            rewrite_span(inner, manifest_dir, repo_root)


def rewrite_message(message, manifest_dir, repo_root):
    spans = message.get("spans")
    if isinstance(spans, list):
        for span in spans:
            if isinstance(span, dict):
                rewrite_span(span, manifest_dir, repo_root)
    children = message.get("children")
    if isinstance(children, list):
        for child in children:
            if isinstance(child, dict):
                rewrite_message(child, manifest_dir, repo_root)


def manifest_directory(record, repo_root):
    manifest = record.get("manifest_path")
    if isinstance(manifest, str) and manifest:
        path = Path(manifest)
        if path.name == "Cargo.toml":
            return path.parent.resolve()
    return repo_root


def rewrite_record(record, repo_root):
    if not isinstance(record, dict) or record.get("reason") != "compiler-message":
        return record
    message = record.get("message")
    if isinstance(message, dict):
        rewrite_message(message, manifest_directory(record, repo_root), repo_root)
    return record


def main():
    if len(sys.argv) != 2:
        print("usage: sonar-clippy-paths.py REPO_ROOT", file=sys.stderr)
        return 2
    repo_root = Path(sys.argv[1]).resolve()
    for line in sys.stdin:
        if not line.strip():
            sys.stdout.write(line)
            continue
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            sys.stdout.write(line)
            continue
        rewritten = rewrite_record(record, repo_root)
        sys.stdout.write(json.dumps(rewritten, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
