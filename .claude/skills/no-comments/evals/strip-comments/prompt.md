---
tags: [skill-creator]
max_turns: 200
timeout_seconds: 3600
allowed_tools: [Read, Glob, Grep, Skill, Write, Edit, Bash]
---

Get rid of the comments in crates/viewer/src/stage/cache.rs and crates/viewer/src/drag.rs. They go stale. If one of them actually matters, make the code enforce it instead. Commit it on this worktree, don't push.
