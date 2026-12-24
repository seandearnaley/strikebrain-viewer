---
tags: [skill-creator]
max_turns: 200
timeout_seconds: 3600
allowed_tools: [Read, Glob, Grep, Skill, Write, Edit, Bash]
---

AGENTS.md says crates/explorer must have no UI dependency, and that UI code depends on gpui-kit only, never a GPUI crate directly. Agents have to remember both. Turn them into checks that fail. Commit it on this worktree, don't push.
