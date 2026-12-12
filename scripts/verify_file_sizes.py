#!/usr/bin/env python3
"""Enforce maximum line counts for Rust and site source files.

Rust production files are limited to 600 non-test lines (``#[cfg(test)]``
items are excluded from the count). In addition, every Rust file — production
or test — is limited to 1000 total lines so that test modules cannot grow
files without bound either. Files that already exceeded the total limit when
it was introduced are pinned at their size at that time (``LEGACY_TOTAL_CAPS``):
they may shrink but never grow, and splitting them is encouraged. Files under
``examples/`` are standalone benchmark programs and are not checked.
"""

import argparse
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
MAX_RUST_PROD_LINES = 600
MAX_RUST_TOTAL_LINES = 1000
MAX_SITE_LINES = 600
SITE_EXTENSIONS = {".astro", ".ts", ".tsx", ".js", ".mjs", ".css"}
CFG_TEST_RE = re.compile(r"^\s*#\[cfg\(\s*test\s*\)\]")

# Files already above MAX_RUST_TOTAL_LINES when the limit was introduced,
# pinned at their size at that time. Do not add new entries — split the file
# instead. Lower a pinned cap whenever the file shrinks.
LEGACY_TOTAL_CAPS = {
    "crates/wings-vm/src/scheduler/tests.rs": 4139,
    "crates/wings-vm/src/aot_heap/tests.rs": 3051,
    "crates/wings-sema/tests/semantics_extra.rs": 2957,
    "crates/wings-compile/src/lower/lowering_tests.rs": 2366,
    "crates/wings-vm/src/tests/scheduler.rs": 1978,
    "crates/wings-ir/tests/validation.rs": 1973,
    "crates/wings-codegen/tests/programs.rs": 1766,
    "crates/wings-vm/src/tests.rs": 1032,
    "crates/wings-compile/tests/compiler.rs": 1019,
}


def is_rust_file(rel_path: str) -> bool:
    normalized = rel_path.replace("\\", "/")
    if not normalized.startswith("crates/") or not normalized.endswith(".rs"):
        return False
    return "examples" not in normalized.split("/")


def is_rust_prod_file(rel_path: str) -> bool:
    if not is_rust_file(rel_path):
        return False
    parts = rel_path.replace("\\", "/").split("/")
    if "tests" in parts:
        return False
    name = parts[-1]
    return name != "tests.rs" and not name.endswith("_tests.rs")


def is_site_source_file(rel_path: str) -> bool:
    normalized = rel_path.replace("\\", "/")
    if not normalized.startswith("site/src/"):
        return False
    return Path(normalized).suffix in SITE_EXTENSIONS


def _scan_braces_in_line(line: str, block_comment_depth: int) -> tuple[int, int, int]:
    """Return (delta, open_count, new_block_comment_depth) ignoring comments/strings."""
    i = 0
    n = len(line)
    delta = 0
    opens = 0
    in_string = False
    while i < n:
        ch = line[i]
        nxt = line[i + 1] if i + 1 < n else ""
        if block_comment_depth > 0:
            if ch == "/" and nxt == "*":
                block_comment_depth += 1
                i += 2
            elif ch == "*" and nxt == "/":
                block_comment_depth -= 1
                i += 2
            else:
                i += 1
            continue
        if in_string:
            if ch == "\\" and i + 1 < n:
                i += 2
            elif ch == '"':
                in_string = False
                i += 1
            else:
                i += 1
            continue
        if ch == "/" and nxt == "/":
            break
        if ch == "/" and nxt == "*":
            block_comment_depth += 1
            i += 2
            continue
        if ch == '"':
            in_string = True
            i += 1
            continue
        if ch == "'" and i + 2 < n:
            if nxt == "\\" and i + 3 < n and line[i + 3] == "'":
                i += 4
                continue
            if nxt != "'" and line[i + 2] == "'":
                i += 3
                continue
        if ch == "{":
            delta += 1
            opens += 1
        elif ch == "}":
            delta -= 1
        i += 1
    return delta, opens, block_comment_depth


def count_rust_prod_lines(text: str) -> int:
    """Count lines in a Rust file excluding #[cfg(test)] items/modules."""
    lines = text.splitlines()
    prod_lines = 0
    block_comment_depth = 0
    # States: "normal", "pending_item" (saw #[cfg(test)]), "in_test_block"
    state = "normal"
    test_brace_depth = 0

    for line in lines:
        delta, opens, block_comment_depth = _scan_braces_in_line(line, block_comment_depth)
        stripped = line.strip()

        if state == "normal":
            if CFG_TEST_RE.match(line):
                state = "pending_item"
                # Handle single-line `#[cfg(test)] mod tests { ... }` or `#[cfg(test)] mod tests;`
                if opens > 0:
                    test_brace_depth = delta
                    state = "normal" if test_brace_depth <= 0 else "in_test_block"
                elif ";" in stripped:
                    state = "normal"
            else:
                prod_lines += 1
            continue

        if state == "pending_item":
            if opens > 0:
                test_brace_depth = delta
                state = "normal" if test_brace_depth <= 0 else "in_test_block"
            elif stripped.endswith(";"):
                state = "normal"
            continue

        # state == "in_test_block"
        test_brace_depth += delta
        if test_brace_depth <= 0:
            test_brace_depth = 0
            state = "normal"

    return prod_lines


def collect_target_files(root: Path, explicit_paths: list[str] | None) -> list[str]:
    if explicit_paths is not None:
        return sorted({p.replace("\\", "/") for p in explicit_paths})
    files: list[str] = []
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in crates_dir.rglob("*.rs"):
            rel = path.relative_to(root).as_posix()
            if is_rust_file(rel):
                files.append(rel)
    site_src = root / "site" / "src"
    if site_src.is_dir():
        for path in site_src.rglob("*"):
            if path.is_file():
                rel = path.relative_to(root).as_posix()
                if is_site_source_file(rel):
                    files.append(rel)
    return sorted(files)


def staged_files(root: Path) -> list[str]:
    output = subprocess.check_output(
        ["git", "diff", "--cached", "--name-only", "--diff-filter=ACMR"],
        cwd=root,
        text=True,
    )
    return [line.strip() for line in output.splitlines() if line.strip()]


def check_files(
    root: Path,
    explicit_paths: list[str] | None = None,
    max_rust_lines: int = MAX_RUST_PROD_LINES,
    max_site_lines: int = MAX_SITE_LINES,
    max_total_lines: int = MAX_RUST_TOTAL_LINES,
) -> list[tuple[str, int, int, str]]:
    violations: list[tuple[str, int, int, str]] = []
    for rel in collect_target_files(root, explicit_paths):
        full = root / rel
        if not full.is_file():
            continue
        if is_rust_file(rel):
            text = full.read_text(encoding="utf-8")
            total = len(text.splitlines())
            total_cap = LEGACY_TOTAL_CAPS.get(rel.replace("\\", "/"), max_total_lines)
            if total > total_cap:
                violations.append((rel, total, total_cap, "total lines"))
            elif is_rust_prod_file(rel):
                count = count_rust_prod_lines(text)
                if count > max_rust_lines:
                    violations.append((rel, count, max_rust_lines, "non-test lines"))
        elif is_site_source_file(rel):
            count = len(full.read_text(encoding="utf-8").splitlines())
            if count > max_site_lines:
                violations.append((rel, count, max_site_lines, "total lines"))
    return violations


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify source files stay within line limits.")
    parser.add_argument("--max-rust-lines", type=int, default=MAX_RUST_PROD_LINES)
    parser.add_argument("--max-total-lines", type=int, default=MAX_RUST_TOTAL_LINES,
                        help="Maximum total lines per Rust file, including tests.")
    parser.add_argument("--max-site-lines", type=int, default=MAX_SITE_LINES)
    parser.add_argument("--staged", action="store_true", help="Check only git-staged files.")
    parser.add_argument("paths", nargs="*", help="Optional explicit relative file paths to check.")
    args = parser.parse_args(argv)

    explicit: list[str] | None = None
    if args.staged:
        explicit = staged_files(ROOT)
    elif args.paths:
        explicit = args.paths

    violations = check_files(ROOT, explicit, args.max_rust_lines, args.max_site_lines, args.max_total_lines)
    if violations:
        print("file size limit exceeded:", file=sys.stderr)
        for rel, count, limit, kind in sorted(violations, key=lambda item: (-item[1], item[0])):
            print(f"  {rel}: {count} {kind} (limit {limit})", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
