---
name: model-a-race
description: "Use when a bug in Strikebrain Viewer depends on order or timing: a race, an item lost or handled twice, a late result, a hang, a cancel or retry path, a state machine that gets stuck, a flaky test, or a test that loops or sleeps and hopes to hit the case. Use it too when the user asks for a formal model, formal verification, model checking, shuttle, loom, or proof that concurrent code is right."
---

# Model a race

An ordinary test tries one order of events. A model tries all of them, or enough that the bug has nowhere to hide. It is worth having only if it fails on a bug that really happened, so start from one: `python3 .claude/skills/prevent-repeats/scripts/history.py --full <words>`.

## 1. Say what must hold in every order

One sentence, true whichever way things interleave: "every job is done or given back, once, in order". Consider: nothing lost, nothing twice, a late result changes nothing, it always ends. The past bug must break the sentence. If it does not, the sentence is wrong.

## 2. Choose by where the order comes from

| The order comes from | Use | Read |
| --- | --- | --- |
| threads, channels, locks, atomics | shuttle, which runs the real source through every order its threads can take | `references/threads.md` |
| GPUI tasks and events | a walk through every order, calling the functions the tasks would call on the real `AppState` | `references/ui-thread.md` |
| a sequence of calls on one value | proptest, against a model that shares none of its state | `Model` and `play` in `crates/explorer/src/explorer/tests/props.rs` |
| processes, files, SQLite locks | nothing here models these: a test with a real database or a real child process | the tests in `crates/viewer/src/search/index.rs` |

Prefer trying every order to sampling. GPUI can shuffle its tasks by seed (`iterations = N`), but on the PR #36 bug that hit 18 seeds in 400, while a walk of 272 orders hits it every time.

If the logic can be taken off its threads and become a plain value with a step for each event, do that first. The model gets simpler, and so does the code.

## 3. Run the real source, not a copy

A model of a copy proves the copy. If only an abstract model is possible, play the same steps on the model and on the real code and compare them after each, as `props.rs` does. Otherwise nothing ties the two together.

Keep inputs small and cover each way out: stopped at each item, an error, running to the end, no input at all. Fail with the order in the message, so that a failure can be read without a debugger.

A model that never reaches the dangerous moment passes too, and so does one whose search was cut short. The replay below settles the first for the past bug; for the second, assert on what the search reached, such as the number of orders.

If the model finds a bug that is there today, confirm it on the app's own code path, then report it with its order. Fix it in a change of its own; until then check only what does hold, and say so.

## 4. Prove it on the past bug

Put the old code back and let the model find it:

```bash
git add -A                         # your work, staged; then edit the old code back in and leave that unstaged
bash .claude/skills/prevent-repeats/scripts/replay.sh "left == right" cargo nextest run -p viewer --lib <test>
```

It must end in `CAUGHT`. The fix may have been squashed into a larger commit: `gh pr view <n> --json commits` lists the ones before the squash, and `git log -S'<text>'` finds the line. With seeds, also see how soon it fails; needing most of the runs to find it means the next bug will be missed, so raise the number or shrink the input.

## 5. Put it in CI and delete what it replaces

A model written as a test runs in `just check`, and so in CI. nextest calls a test slow after 10 s and kills it after 30 s; aim for a second or two.

Then delete the tests that pinned how the code works or hoped to meet the race. Show that nothing was lost by breaking the code on purpose; no more may be missed after than before:

```bash
cargo mutants --no-config --in-place --test-tool nextest -p viewer --file <path> --re '<functions>' --timeout 10 -- --lib <module>
```

`--no-config` is needed because the globs in `.cargo/mutants.toml` add every other file back to `--file`. Each break costs about ten seconds, so name only the functions the model covers, and run the old tests only on the breaks that the model misses.

Keep tests of what the user sees, and every test that guards security or legal behavior.

Look one step out as well: a pipeline that gives everything back is no use if nothing tests what the caller does with it. Report such a gap; it is its own change.

One race is one commit and one pull request. Lower `comment_budget` if comments went with the old tests. `just check` must pass. Tell the user the sentence, the tool and why, how many orders it tries, the `CAUGHT` line, what was deleted, and what the model does not cover.
