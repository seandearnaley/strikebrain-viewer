"""Shows that removing comments removed nothing else: compares each changed Rust file with HEAD, comments left out.

    python3 same_code.py                         every changed .rs file
    python3 same_code.py crates/viewer/src/drag.rs
"""

import difflib
import re
import subprocess
import sys
from pathlib import Path

TOKEN = re.compile(
    r"""
    (?P<comment>//[^\n]*|/\*)
  | (?P<raw>\b(?:b|c)?r(?P<hashes>\#*)"(?s:.*?)"(?P=hashes))
  | (?P<string>\b(?:b|c)?"(?:[^"\\]|\\.)*"|"(?:[^"\\]|\\.)*")
  | (?P<char>\bb?'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.))'|'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.))')
  | (?P<word>\w+|'\w+)
  | (?P<other>\S)
    """,
    re.VERBOSE | re.DOTALL,
)


def block_end(source, start):
    depth, at = 1, start + 2
    while depth:
        mark = re.compile(r"/\*|\*/").search(source, at)
        if not mark:
            return len(source)
        depth += 1 if mark.group() == "/*" else -1
        at = mark.end()
    return at


def tokens(source):
    found, at = [], 0
    while match := TOKEN.search(source, at):
        at = match.end()
        if match.lastgroup == "comment" or match.group("comment"):
            if match.group("comment") == "/*":
                at = block_end(source, match.start())
            continue
        if match.group() in {"}", ")", "]"} and found and found[-1] == ",":
            found.pop()
        found.append(match.group())
    return found


def main():
    git = lambda *args: subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout
    root = Path(git("rev-parse", "--show-toplevel").strip())
    files = sys.argv[1:] or [f for f in git("diff", "HEAD", "--name-only", "--diff-filter=M").splitlines() if f.endswith(".rs")]
    changed = False
    for file in files:
        name = str(Path(file).resolve().relative_to(root)) if Path(file).exists() else file
        before, after = tokens(git("show", f"HEAD:{name}")), tokens((root / name).read_text(encoding="utf-8"))
        if before == after:
            print(f"same code  {name}")
            continue
        changed = True
        print(f"CHANGED    {name}")
        for kind, a, b, c, d in difflib.SequenceMatcher(None, before, after, autojunk=False).get_opcodes():
            if kind != "equal":
                print(f"    - {' '.join(before[a:b])[:200]}\n    + {' '.join(after[c:d])[:200]}")
    sys.exit(changed)


if __name__ == "__main__":
    main()
