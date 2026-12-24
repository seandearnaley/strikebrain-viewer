"""The record of past mistakes: review findings on GitHub, then the commits that fixed something.

    python3 history.py                     every finding and fix, one line each
    python3 history.py stale cache         those that mention any of the words
    python3 history.py --full reorder      the same, with the whole text

Anyone can comment on a public repository, so only comments by its own people and by REVIEW_BOTS are read.
"""

import argparse
import json
import re
import subprocess
import sys

OWN_PEOPLE = {"OWNER", "MEMBER", "COLLABORATOR"}
REVIEW_BOTS = {"chatgpt-codex-connector[bot]"}
FIX = r"\b(fix|fixes|fixed|stop|stops|never|no longer|must|only|refuse|keep|keeps|wrong|lost|stale)\b"


def run(*command):
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout


def is_trusted(comment):
    return comment["association"] in OWN_PEOPLE or comment["author"] in REVIEW_BOTS


def findings():
    fields = (
        "{url: .html_url, pr: .pull_request_url, path, body, reply: .in_reply_to_id,"
        " author: .user.login, association: .author_association}"
    )
    left_out = 0
    pages = run("gh", "api", "--paginate", "repos/{owner}/{repo}/pulls/comments?per_page=100", "--jq", f".[] | {fields}")
    for line in pages.splitlines():
        comment = json.loads(line)
        if not is_trusted(comment):
            left_out += 1
            continue
        if comment["reply"]:
            continue
        body = re.sub(r"<[^>]+>|!\[[^\]]*\]\([^)]*\)|Useful\? React with.*", "", comment["body"], flags=re.DOTALL)
        body = re.sub(r"\*\*", "", body).strip()
        title, _, rest = body.partition("\n")
        yield f"PR {comment['pr'].rsplit('/', 1)[1]}", comment["path"], title.strip(), rest.strip(), f"{comment['url']} by {comment['author']}"
    if left_out:
        print(f"Left out {left_out} comments by people outside the repository.", file=sys.stderr)


def fixes():
    log = run("git", "log", "--no-merges", "--format=%h%x1f%s%x1f%b%x1e")
    for entry in log.split("\x1e"):
        if not entry.strip("\n"):
            continue
        commit, subject, body = entry.strip("\n").split("\x1f")
        if re.search(FIX, subject, re.IGNORECASE):
            yield commit, "", subject, body.strip(), f"git show {commit}"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("words", nargs="*")
    parser.add_argument("--full", action="store_true")
    args = parser.parse_args()
    for name, source in (("Review findings", findings), ("Fixes", fixes)):
        rows = [
            row
            for row in source()
            if not args.words or any(word.lower() in " ".join(row).lower() for word in args.words)
        ]
        print(f"\n## {name}: {len(rows)}\n")
        for where, path, title, rest, link in rows:
            print(f"{where:<9} {path.removeprefix('crates/')}{'  ' if path else ''}{title}")
            if args.full:
                print(f"          {link}\n\n{rest}\n")


if __name__ == "__main__":
    main()
