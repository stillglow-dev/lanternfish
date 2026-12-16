"""Informational Rust maintenance report. Run from the repository root.

Counts tracked .rs files under crates, including comments and blank lines.
Rustfmt indentation approximates functions and inline test blocks. This is
a trend indicator, not an AST, a coverage report or a safety assessment.
"""

import argparse
from collections import Counter
import json
from pathlib import Path
import re
import subprocess


FUNCTION = re.compile(
    r"^( *)(?:pub(?:\([^)]*\))? )?(?:(?:async|unsafe|const) )*fn (\w+)"
)
TEST = re.compile(r"^( *)#\[(?:cfg\(test\)|(?:\w+::)?test(?:\(.*\))?)\]")
TOKENS = {
    "unsafe": r"\bunsafe\b",
    "unwrap": r"\.unwrap\s*\(",
    "expect": r"\.expect\s*\(",
    "clippy": r"(?:allow|expect)\s*\([^)]*clippy::",
    "TODO": r"\bTODO\b",
    "FIXME": r"\bFIXME\b",
}


def scan(path, text):
    parts = Path(path).parts
    test_file = "tests" in parts or parts[-1] == "tests.rs" or parts[-1].endswith("_tests.rs")
    counts = Counter()
    functions = []
    test_indent = None
    test_body = False
    function = None
    code = []
    for no, line in enumerate(text.splitlines(), 1):
        if test_indent is None and (match := TEST.match(line)):
            test_indent = match[1]
        if test_file or test_indent is not None:
            counts["test"] += 1
            if test_indent is not None and line.startswith(test_indent):
                item = line[len(test_indent):].rstrip()
                if test_body:
                    if item == "}":
                        test_indent = None
                        test_body = False
                elif item and not item.startswith((" ", "#", "//")):
                    if item.endswith((";", "}")):
                        test_indent = None
                    elif item.endswith("{"):
                        test_body = True
            continue
        counts["source"] += 1
        code.append(line.partition("//")[0])
        if function is None and (match := FUNCTION.match(line)):
            function = (match[1], match[2], no)
        if function:
            indent, name, start = function
            if line.rstrip() == indent + "}" or (no == start and line.endswith("}")):
                functions.append((no - start + 1, f"{path}:{start} {name}"))
                function = None
            elif line.endswith(";") and "{" not in line and no == start:
                function = None
    source = "\n".join(code)
    for label, pattern in TOKENS.items():
        target = text if label in ("TODO", "FIXME") else source
        counts[label] = len(re.findall(pattern, target))
    return counts, functions


def duration(log):
    times = re.findall(r"Summary\s+\[\s*([\d.]+)s\]\s+\d+ tests? run", log)
    return float(times[-1]) if times else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gate-log", type=Path, help="read the last nextest summary")
    parser.add_argument("--json", action="store_true", help="emit a comparable snapshot")
    args = parser.parse_args()
    paths = subprocess.check_output(["git", "ls-files", "-z", "--", "crates/*.rs"])
    totals = Counter()
    files, functions = [], []
    for raw in paths.decode().split("\0"):
        if not raw:
            continue
        path = Path(raw)
        if path.is_symlink():
            continue
        counts, spans = scan(raw, path.read_text(encoding="utf-8"))
        totals.update(counts)
        files.append((counts["source"], raw))
        functions.extend(spans)
    if not files:
        parser.error("no tracked Rust files found under crates/")
    seconds = None
    if args.gate_log:
        seconds = duration(args.gate_log.read_text(encoding="utf-8", errors="replace"))
        if seconds is None:
            parser.error("no completed nextest summary in log")
    largest = {k: sorted(v, reverse=True)[:10] for k, v in
               (("files", files), ("functions", functions))}
    if args.json:
        print(json.dumps(dict(counts=totals, nextest_seconds=seconds, **largest), indent=2))
        return
    print("Rust physical lines (estimated split)")
    print(f"  Source {totals['source']:,}   Tests {totals['test']:,}")
    print("Source token counts (approximate)")
    print("  " + "   ".join(f"{k} {totals[k]}" for k in ("unsafe", "unwrap", "expect", "clippy")))
    print(f"All Rust files   TODO {totals['TODO']}   FIXME {totals['FIXME']}")
    if seconds is not None:
        print(f"Nextest elapsed   {seconds:.3f} s")
    for kind, rows in largest.items():
        print(f"Largest source {kind} (lines)")
        for lines, label in rows:
            print(f"  {lines:6}  {label}")


if __name__ == "__main__":
    main()
