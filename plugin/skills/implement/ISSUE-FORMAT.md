# Issue format

The issue body the afterhours skills expect. An issue in this format can run unattended: its
sections answer upfront what the implementer would otherwise have to ask.

## Full body

The title is one imperative line. The body:

```md
Branch `<kind>/<slug>` · size <S|M|L>

**Design:** <the doc sections, ADRs and finding IDs it follows; drop the line if there are none>

**Problem:** <what is wrong today, with where and how much>

**Content:**
- <what to build, far enough that no "how" is left open>

**Decisions:**
- <each "how" settled, with what was picked; drop the section if Content leaves none>

**Out of scope:** <the neighbouring work this leaves out>

**Hazards:** <what the implementer must know before starting; drop the line if there are none>

**Done when:** <conditions someone can check>

**Verification:** <the checks beyond the project's default ones, or "defaults">
```

- **Branch** names the branch the work goes on. The afterhours driver creates the worktree and
  names the branch from this line (else `issue/<n>-<slug>`); the skills never rename it. `<kind>`
  follows the project's own branch kinds (`feat`, `fix`, `refactor`, `docs`, …).
- **Problem** for a bug: what happens, what should happen instead, and the smallest reproduction.
  For a feature: the gap it fills, as a fact about today's code. A set of call sites is named by
  the command that lists it, never by a count, which goes stale.
- **Decisions** answer what a design checkpoint would otherwise ask: the file layout, where data
  comes from, new options, precedence rules, anything copied or generated at build time, and any
  other "how" that shapes a public API, a file format or a doc. One the owner hasn't made stays
  open: name it here as open and label the issue `needs-design`.
- **Hazards** name runs that can hang or damage the machine (they run only when this line says
  "OK to run"), a public API the change breaks (naming it here approves the break), and claims
  about a third-party library the implementer should check first.
- **Verification** names only what the project's `CLAUDE.md` / `AGENTS.md` doesn't already require
  of every change: a screenshot to look at, a manual run, a timing before and after, a forced
  failure. With nothing beyond those, write `defaults`.

## Outline body

An issue that waits on other work may be an outline until it is written out. The skills never
implement an outline.

```md
Outline · size <S|M|L>

<what it delivers, in one or two lines>

The full body is written before work on it starts.
```

## Labels

| Label | Means |
|---|---|
| `needs-design` | An open decision only the owner can make. The driver skips the issue until the owner answers, in **Decisions** or a comment, and removes the label. Every unattended stop adds it. |
| `idea` | An unplanned nice-to-have; never picked. |
| `auto-merge` | The owner approves merging the PR without them once CI is green and no review thread is open. Only the driver's own code merges, never an agent. |

Projects may add their own (kind, size, area) and name labels that never auto-merge in the
afterhours config.

## Relations

Blockers are GitHub's native "Blocked by" relations, not text in the body. The driver picks an issue
only when no open issue blocks it, or stacks it on a blocker's open PR.
