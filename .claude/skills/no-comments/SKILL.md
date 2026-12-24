---
name: no-comments
description: "Use when comments in Strikebrain Viewer's Rust code should go, or before you write one: the user says 'no comments', 'strip the comments', 'clean up the comments' or 'comments go stale', `just comments` or `just lint` fails on the comment budget, a comment turns out to be wrong, or you are about to explain code with a `//`, `///` or `//!` line."
---

# No comments

Nothing fails when a comment stops being true. So a comment is either noise, which goes, or a constraint that nobody enforces, which becomes code. About one in a hundred is neither. This covers `//`, `///` and `//!` alike: nothing here is published, so the readers of the docs have the source.

`just comments`, part of `just lint`, holds the number of comment lines at `comment_budget` in the `justfile`. It only goes down.

## Read each comment as a claim

Ask what would break if someone made the sentence false.

**Nothing.** It says what the code says, narrates steps, titles a section, tells history or cites a ticket. Delete it. Git has the history.

**A reader would misread the code.** Fix the code: a better name, a function with a name, `Duration` in place of a number of milliseconds.

**Something would break.** It is a constraint, so find what enforces it:

| The comment says | What enforces it |
| --- | --- |
| callers must, may only, must never | visibility, a newtype, a constructor that is the only way in |
| the caller has to do something with what comes back | `#[must_use = "what happens if it is dropped"]` |
| this order, this stays true, never more than | a test named for the sentence |
| these two numbers go together | `const _: () = assert!(A < B);`, or one computed from the other |
| this cannot fail | `.expect("why it cannot")` |
| this lint is wrong here | `#[expect(lint, reason = "...")]` |

One sentence can hold several claims, and a rule kept in two functions is two claims.

Many are enforced already. To find out, write down for each claim the edit that would make it false, and let the script make them one at a time (the format is at its top):

```bash
python3 .claude/skills/no-comments/scripts/break_each.py target/claims.txt cargo nextest run -p viewer --lib <module>
```

`enforced` means the comment was a copy: delete it. `NOTHING NOTICES` means you have found a missing check: add one from the table and run the script again. Read the error it prints beside each; an edit that merely fails to build has shown nothing, unless the compiler is what enforces the claim.

A claim that is already false is worth more than the rest. Say so, and leave the behavior alone unless asked.

**It is a fact from outside**, such as a bug in macOS or how another program behaves, and no test here could show it. This is the one in a hundred: one line, with a link to the source. Without a link nobody can tell when it stops being true.

Moving the sentence into a document, AGENTS.md or a very long name does not count. It is still prose that nothing checks.

## Order of work

1. Take the files the user named, or one module. `git grep -cE '(^|[[:space:]])//' -- '*.rs' | sort -t: -k2 -nr | head` finds the heaviest.
2. Go through every comment and sort it as above before deleting any. The list is easy to make now and gone afterwards.
3. Encode the constraints, and commit that alone.
4. Move any code block in a `///` into a test: it runs as a doc-test, and deleting it deletes a test.
5. Delete the comments, then show that nothing else changed, and commit that alone:

   ```bash
   python3 .claude/skills/no-comments/scripts/same_code.py
   ```

   `same code` for each file means a reviewer can skip this commit. `CHANGED` prints the difference: either rustfmt closed up a line, or something went that should not have.
6. Set `comment_budget` to the number `just comments` gives, with the deletion. `just check` must pass.

Do not weaken a test, or delete one, while doing this.

## Report

Tell the user how many lines went, and list each constraint: what the comment said, what enforces it now, and how you saw that fail. List the comments you kept and why.
