# afterhours

Runs the issues of your GitHub milestones through Claude Code while you do something else, and
brings you one pull request per milestone to merge.

```
cd my-project
afterhours .
```

Press **Run** on a milestone. That is the whole setup: no config file, no account, no server.

## What happens

For every issue that is ready, afterhours makes a worktree, has a Claude session implement it, a
second one review it, and waits for CI. The finished issue goes into the milestone's own branch.
When all of them are in, a last session merges your default branch into it, runs the full tests and
writes down how to try the result. Then the milestone's pull request is ready, and you merge it with
one click. **Nothing reaches your default branch before that click.**

An issue that waits for you does not hold up the others. But as long as one is missing, the pull
request stays a draft and says how many are in it. It gets ready by itself once the rest is in, or when
you accept it as it is. An `idea` does not count.

You can run a single issue too: it gets a pull request of its own.

An issue is **ready** when you wrote it and it is more than an outline, nobody is assigned, everything
that blocks it is done, and it is not labelled `needs-design` or `idea`. The app says for each other
issue what it waits for. Issues that share an `area/…` label never run at the same time, because they
would change the same files.
[ISSUE-FORMAT.md](plugin/skills/implement/ISSUE-FORMAT.md) describes an issue body that works well.

## When it needs you

**Your turn** at the top of the window has everything that waits for you, from all projects:

| What | What to do |
|---|---|
| **Question** | Read it and answer in the box below. The session goes on with your answer |
| **Merge** | A milestone or a single issue is ready. Read what is in it, what was decided for you, which tests and checks changed and what you have to do first, try it, merge. To have something changed, write it in the box |
| **Failed** | See what the session did, then let it try again, with a hint if you have one |
| **Look** | A review finding is open, or someone else commented. Read it there, then let the session go on, or accept it as it is. On a milestone: issues are missing. Bring them in, or accept it as it is |
| **Paused** | Two failures in a row paused the project. See what failed, then press **Resume** |
| **Problem** | Something keeps a project from going on, such as a sign-in that ended or a folder that was moved. The project says what to do |
| **Left over** | A folder next to your checkout still holds work that is in no pull request, so it was kept. Save what you need, then take it off the list |

A session decides by itself what can be changed again in one place, and lists each choice with the
way to undo it. It asks when a choice cannot be undone, when the issue contradicts the code, or when
something is hazardous.

You can write to any session: while it works it reads your message at its next step, and one that
has ended answers without going on (Ctrl+Shift+Enter). **Open in Claude Code** continues the
same session in a terminal.

## Good to know

- **Several projects:** open another folder and it joins the same window. *At once* (1 to 4) is how
  many sessions run on this PC, for all projects together.
- **Closing the window** keeps the work going; the icon is next to the clock and shows how many
  things wait for you. **Quit** is in its menu. What was interrupted goes on when you open
  afterhours again. While something is switched on, afterhours also starts when you sign in to
  Windows.
- **When Claude's usage limit is reached, or Claude cannot be reached,** sessions wait and go on
  by themselves where they were. If you bought more usage or changed the account meanwhile, press
  **Try again** beside the limit.
- **Two failures in a row** pause the project, so a broken setup does not use up your limit.
- **What it may do:** sessions run without permission prompts in worktrees next to your checkout
  (`<folder>.worktrees`), with your sign-in to GitHub. Claude Code refuses them every command that
  merges, force-pushes or pushes to the default branch. That stops mistakes; it is no wall against a
  session that looks for a way around. Texts of other people on an issue or pull request are never
  followed, and never go in unseen.
- **Commands of a session** run in the foreground, and one command gets at most 45 minutes, so one
  that hangs does not cost the session all of its time.
- **Your Claude connectors** (Gmail, Google Calendar, Claude Docs and the like) stay out of these
  sessions, since nobody watches them. So a design doc that a session needs belongs in the
  repository. A session you open in a terminal has them, and MCP servers a project sets up stay.
- **In your checkout** it changes one setting: it switches on Git's `core.longpaths` when that is not
  set, so that files with long paths fit into the worktrees too.
- **Per project** you can set a command that prepares each new worktree, an implement prompt of your
  own, and a command that tests a milestone. That one runs on the milestone's branch before its pull
  request becomes ready, only its exit code 0 lets it, and the pull request says how it went. Most
  projects need none of them: Claude reads the project's `CLAUDE.md` or `AGENTS.md`.
- **A milestone's pull request lists the tests and checks that each issue changed,** taken from git
  and not from what Claude says. Of the files that say whether work is good it lists every change,
  with a changed picture before and after; without a setting these are `.github/**` and
  `.claude/**`. Of the tests you name, say `tests/**`, it lists only deleted files and removed lines.
- Its data is in `%USERPROFILE%\.afterhours`.

## Install

You need Windows 11, git with Git Bash, the GitHub CLI (`gh`) and Claude Code (`claude`). The app
tells you when one of them is missing or signed out, with a button where one can fix it.

To build it you also need Rust (stable) and Node 24:

```
cd web && npm ci && npm run build && cd ..
cargo build --release --features custom-protocol
```

Copy `target/release/afterhours.exe` to a folder on your PATH.

Development and conventions: see [CLAUDE.md](CLAUDE.md).
