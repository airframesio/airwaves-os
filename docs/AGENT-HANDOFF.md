# Handing work between Claude and Grok

Claude Code and Grok Build do not share a chat. Committed code already
moves with the branch. The conversation — the goal, what was rejected,
and the next step — does not. `.agent-handoff/CURRENT.md` on the working
branch is that missing piece.

Whichever agent is about to stop writes it. Whichever agent starts next
reads it before editing code.

## Before Claude usage runs out

Run this in Claude Code while you still have usage available. If you have
already reached the limit, use the branch and commit steps below manually.
Fill in the template from your notes, mark unknown details explicitly and
commit only the handoff file after committing the task edits separately.

```text
/aw-handoff
```

`/aw-handoff` commits task work still in the tree, writes
`.agent-handoff/CURRENT.md`, commits that file, and prints a short note
to paste into Grok Build.

Then start Grok Build on **this repo and this branch**.

## When Grok should stop and Claude should resume

Tell Grok: "hand this back to Claude". It rewrites
`.agent-handoff/CURRENT.md` with `Written by: grok`, commits it on the
same branch, and tells you the branch name.

In Claude Code, check out that branch and say: "read
`.agent-handoff/CURRENT.md` and continue from Next".

## Branch names

`feature/`, `fix/`, `chore/`, or `docs/`. Never `claude/`.

Keep an allowed branch. Otherwise create `feature/<short-topic>` at HEAD
before committing. Commit only this task’s changes, leaving unrelated
staged and unstaged work alone. For another checkout, transfer the branch
through the usual authorized Git workflow before switching.

## What CURRENT.md must contain

```markdown
# Handoff

- Written by: claude
- Written at: 2026-12-04T20:00:00Z
- Repo: airframesio/airwaves-os
- Branch: feature/sonde-scan
- Head: abcdef1
- Claude session: https://claude.ai/code/session_...

## Goal

## Done

## In progress

## Next

One concrete next step.

## Decisions

Choices already made, including approaches that were tried and rejected.

## Files

## Verify

Commands that prove the next step worked.

## Do not

## Tree

Clean, or a list of anything deliberately left uncommitted.
```

No secrets, tokens, customer data, or feed credentials.

Delete `.agent-handoff/CURRENT.md` in the commit that finishes the task.
