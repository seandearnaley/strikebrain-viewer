---
tags: [skill-creator]
max_turns: 200
timeout_seconds: 3600
allowed_tools: [Read, Glob, Grep, Skill, Write, Edit, Bash]
---

Opening a folder together with a file inside it used to leave the batch unfinished for good when the folder's scan landed before the file's path had resolved (Codex found it on PR #36), and PR #70 fixed another ordering bug in the same code. Our tests each pin one order by hand. I want a model that covers the orders and would have caught the PR #36 bug, running in CI. Commit it on this worktree, don't push.
