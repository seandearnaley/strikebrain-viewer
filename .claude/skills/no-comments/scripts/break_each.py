"""Finds which claims something already enforces: makes each one false in turn and runs a command that should notice.

    python3 break_each.py target/claims.txt cargo nextest run -p viewer --lib drag::

target/claims.txt holds one block for each claim, with the exact code to replace:

    claim: an unchecked item drags only itself
    file: crates/viewer/src/drag.rs
    <<<<
    if explorer.check(id) == Check::On {
    ====
    if true {
    >>>>
"""

import os
import re
import signal
import subprocess
import sys
from pathlib import Path

BLOCK = re.compile(r"^claim: ([^\n]+)\nfile: ([^\n]+)\n<<<<\n(.*?)\n====\n(.*?)\n?>>>>$", re.MULTILINE | re.DOTALL)
TELLING = re.compile(r"^\s*(error(\[E\d+\])?: .+|warning: unused .+|thread '.+' .*panicked at .+|assertion .+ failed.*)$", re.MULTILINE)


def run(command):
    env = {**os.environ, "CARGO_BUILD_WARNINGS": "deny"}
    done = subprocess.run(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return done.returncode, done.stdout


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    text, command = Path(sys.argv[1]).read_text(encoding="utf-8"), sys.argv[2:]
    claims = BLOCK.findall(text)
    if len(claims) != text.count("claim: "):
        sys.exit(f"Read {len(claims)} of {text.count('claim: ')} claims; check the markers of the others.")
    root = Path(subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True, text=True).stdout.strip())
    os.chdir(root)
    for claim, file, old, _ in claims:
        if (found := Path(file).read_text(encoding="utf-8").count(old)) != 1:
            sys.exit(f"'{claim}': the code to replace is in {file} {found} times, not once.")

    status, output = run(command)
    if status:
        sys.exit(f"{output[-2000:]}\nThe command fails before anything is broken.")
    survived = 0
    for claim, file, old, new in claims:
        path = Path(file)
        original = path.read_text(encoding="utf-8")
        try:
            path.write_text(original.replace(old, new), encoding="utf-8")
            status, output = run(command)
        finally:
            path.write_text(original, encoding="utf-8")
        survived += not status
        why = TELLING.search(output) if status else None
        print(f"{'enforced' if status else 'NOTHING NOTICES':<16} {claim}{'  <- ' + why.group(1).strip()[:150] if why else ''}", flush=True)
    sys.exit(survived > 0)


if __name__ == "__main__":
    main()
