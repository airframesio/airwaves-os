---
description: Hand this branch to the other agent without losing in-progress work
---

Hand this branch to the other coding agent. Claude Code and Grok Build do
not share a chat. The handoff file is how the work survives the switch.
Follow `docs/AGENT-HANDOFF.md`. Do the steps below before any other work.

1. Inspect `git status`, `git diff`, and `git log -5`. Stay on the current
   branch. If the branch is `main`, `master`, or starts with `claude/`,
   create `feature/<short-topic>` from it first. Never use a `claude/`
   branch name.

2. If uncommitted changes belong to this task, commit them with a normal
   message. Add a `Claude-Session:` trailer when you know the session URL.
   Do not commit secrets, tokens, or credentials.

3. Write `.agent-handoff/CURRENT.md` in the format from
   `docs/AGENT-HANDOFF.md`. Set `Written by` to `claude`. Include the
   goal, what is already committed, what is in progress, one concrete next
   step, decisions (including rejected approaches), the files that matter,
   how to verify, and what not to redo. Include the Claude session URL
   when you have it.

4. Commit that file with the message
   `docs: hand off in-progress work for the other agent`.

5. Reply with only a short note the user can paste into Grok Build:

```text
Continue the in-progress Airframes work on this branch.
Read .agent-handoff/CURRENT.md first and pick up at Next.
When you stop, update that same file with Written by: grok and commit it, so Claude can resume.

Repo: <owner/repo>
Branch: <branch>
```
