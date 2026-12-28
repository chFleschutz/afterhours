#!/usr/bin/env bash
# Runs when a session is about to end its turn, and holds an implement session (exit code 2) that
# has neither an open PR nor a question on GitHub, while it can still act on that itself.
#
# afterhours sets AFTERHOURS_ISSUE and AFTERHOURS_BRANCH for implement sessions only. Whatever
# goes wrong here lets the session end: the driver looks at GitHub again afterwards.

[ -n "${AFTERHOURS_ISSUE:-}" ] || exit 0

# For `gh`, which goes by the folder's repository. The session may have changed its own folder.
cd "${CLAUDE_PROJECT_DIR:-.}" 2>/dev/null || exit 0

# The state, how many assignees it has, and whether it has the label of a question.
issue=$(gh issue view "$AFTERHOURS_ISSUE" --json state,assignees,labels \
  --jq '"\(.state) \(.assignees | length) \(any(.labels[]; .name == "needs-design"))"' 2>/dev/null) || exit 0
case "$issue" in
  CLOSED\ * | "OPEN 0 true") exit 0 ;;
esac

prs=$(gh pr list --head "$AFTERHOURS_BRANCH" --state open --json number --jq length 2>/dev/null) || exit 0
[ "$prs" = "0" ] || exit 0

# Never write "No such file" or "can't open" here: Claude Code would take the script for missing.
cat >&2 <<END
Your task is not done: issue #$AFTERHOURS_ISSUE has no open PR from the branch $AFTERHOURS_BRANCH, and no question either. Nobody starts you again for what you still wait for or meant to do next, so do it now. There are two ways to end:
- Finish the work, push the branch and open the PR.
- If you cannot go on without the owner, stop with a question: unassign the issue, comment the question on it and add the label needs-design.
END
exit 2
