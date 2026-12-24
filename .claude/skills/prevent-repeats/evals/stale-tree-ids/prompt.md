---
tags: [skill-creator]
max_turns: 200
timeout_seconds: 3600
allowed_tools: [Read, Glob, Grep, Skill, Write, Edit, Bash]
---

The Codex review on PR #73 caught a drag that used a node id from a tree a rescan had since replaced, so the drop could reorder the wrong folder. That one got a check added by hand, but every callback has to remember to do the same comparison, and we keep getting this kind of thing. Make it impossible, not just fixed in one more place. Commit it on this worktree, don't push.
