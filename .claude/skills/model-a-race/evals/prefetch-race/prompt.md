---
tags: [skill-creator]
max_turns: 200
timeout_seconds: 3600
allowed_tools: [Read, Glob, Grep, Skill, Write, Edit, Bash]
---

When the active folder changed during image indexing, the prefetch pipeline could lose a batch (Codex found it on PR #66). The test we have for it now just loops 400 times and hopes the threads meet. I want a proper model of it that would have caught that bug every time, running in CI. Commit it on this worktree, don't push.
