# wt

`wt` manages the git worktrees of one repository together with why each one
exists and where it is in your workflow, and lets Claude Code work in them.

## Worktrees

**Worktree**:
A checkout of the repository in its own directory, as created by `git worktree`.
_Avoid_: Checkout, workspace, clone

**Main worktree**:
The original checkout that owns the repository's git directory; unrelated to the `main` branch.
_Avoid_: Primary worktree, the worktree with main

**Linked worktree**:
Any worktree other than the main worktree.
_Avoid_: Secondary worktree, extra worktree

**Worktree key**:
The stable identity of a worktree, which survives moving it; `(main)` for the main worktree.
_Avoid_: Admin name, administrative name, ID

**Name**:
How a worktree is shown to people: its branch, else its directory name.
_Avoid_: Label, title

**Query**:
Text that selects one worktree on the command line, matched against key, branch, directory, path and purpose.

**Stale worktree**:
A worktree git still records although its directory is gone.
_Avoid_: Dead worktree, missing worktree

**Orphaned**:
Said of metadata or a run record whose worktree no longer exists.
_Avoid_: Stale (for metadata)

**Remove**:
Delete a worktree's directory together with its metadata and run record, stopping a running run, optionally with its branch; never the main worktree.
_Avoid_: Delete (kept for branches), destroy

**Prune**:
Forget stale worktrees and drop everything orphaned.

## Metadata

**Metadata**:
What `wt` remembers about a worktree beyond git: purpose, workflow state, tags, link, notes and pin.
_Avoid_: Info, annotations

**Purpose**:
One line saying why a worktree exists.
_Avoid_: Description, title, summary

**Workflow state**:
Where a worktree is in your workflow: `active`, `review`, `blocked`, `planned`, `paused` or `done`. A bare "state" means this.
_Avoid_: Status

**Deliberate state**:
A workflow state that records a reason outside the work itself (`blocked`, `planned`, `paused`) and is never changed automatically.

**Suggested state**:
The workflow state a worktree's pull request implies, offered to you but applied only on request.

**Link**:
The issue, ticket or pull request URL attached to a worktree.

**Pinned**:
Said of a worktree that sorts to the top regardless of its workflow state.

## Git

**Git status**:
The computed condition of a worktree's files and branch: staged, modified, untracked and conflicted counts, ahead/behind. The only thing called "status".
_Avoid_: State

**Base branch**:
The one branch per repository that new branches start from and that work is compared with, merged into and rebased onto.
_Avoid_: Default branch, target branch, trunk

**Merge base**:
The common ancestor of a worktree's branch and the base branch; a worktree's changes are everything since it.

**Push**:
Send a worktree's branch to its remote, creating the remote branch if needed. Never opens a pull request.

**Publish**:
Push a worktree's branch and open (or reuse) its pull request.
_Avoid_: Push (for this)

## Claude

**Claude run**:
One headless Claude Code invocation that `wt` started in a worktree and keeps a record of; at most one per worktree.
_Avoid_: Job, task, agent

**Session**:
A Claude Code conversation; a run belongs to one, and a session can span several runs or none.
_Avoid_: Run (for this), conversation

**Continue**:
Start Claude again on an existing session, headless or interactively.
_Avoid_: Resume (for runs), retry

**Run state**:
Where a Claude run is in its life: running, succeeded, failed, stopped or interrupted.
_Avoid_: Done (for runs), status

**Finished**:
Said of a run that is no longer running, whatever the outcome.
_Avoid_: Done, completed

**Run summary**:
Claude's final answer at the end of a run.
_Avoid_: Summary (bare), result

## Review

**Review view**:
The full-screen look at one worktree's changes against the base branch, together with its purpose and Claude run; opens on any worktree with a checkout.

**Changes against the base branch**:
Uncommitted or untracked files, or commits not on the base branch.

**Review queue**:
The worktrees waiting for your verdict: those with a finished Claude run (oldest first), then those with changes against the base branch (in list order); never one where Claude is still working.
_Avoid_: Inbox, review (bare)

**Review entry**:
A worktree in the review queue.

**Accept**:
Your verdict that a review entry's work is good: publish it when there is a remote, else merge it locally; the run record is then dropped.
_Avoid_: Approve

**Follow up**:
Answer a review entry with a new prompt that continues its run's session.

**Dismiss**:
Drop a run record, leaving the worktree untouched.
_Avoid_: Discard, clear

**Discard**:
Remove a review entry's worktree from within the review queue; destructive.
_Avoid_: Dismiss, revert

**Review decision**:
The verdict reviewers gave on a pull request: approved, changes requested or review required.
_Avoid_: Review (bare)

A bare "review" is ambiguous: say review queue, the `review` workflow state (waiting on others) or review decision.

## Landing work

**Local merge**:
Merging one worktree's branch into the branch checked out in another worktree, without a remote.
_Avoid_: Merge (bare)

**Pull request**:
The GitHub pull request whose head is a worktree's branch.
_Avoid_: Merge request

**PR state**:
Where a pull request is: open, draft, merged or closed. A bare "merged" means this.

**Landed**:
Said of a worktree whose pull request is merged or that was locally merged, and whose branch has not changed since.
_Avoid_: Merged (as the umbrella), finished, shipped

**Clean up**:
Remove every landed worktree together with its branch.
_Avoid_: Prune

## Semantic diffs

**Entity**:
A named unit of a file that can be compared on its own: a function, a type, a Markdown section.
_Avoid_: Symbol, node, item

**Line diff**:
Git's line-by-line diff of a worktree since the merge base, with untracked files shown as wholly added.
_Avoid_: Patch, unified diff, raw diff

**Change summary**:
The list of entity changes and regions in a worktree since the merge base.
_Avoid_: Semantic summary, summary (bare), diff

**Entity type**:
What sort of entity it is: function, struct, heading, top-level code, ….
_Avoid_: Kind

**Entity change**:
How one entity differs from the merge base, described by its change kind.
_Avoid_: Hunk, edit

**Change kind**:
One of added, modified, deleted, moved, renamed or reordered. Any edit to an entity's code makes it modified, even when it was also renamed or moved.
_Avoid_: Kind (bare)

**Moved**:
Said of an unedited entity that now lives in another file or under another parent in the same file.
_Avoid_: Same-file move

**Reordered**:
Said of an unedited entity that kept its parent but changed position.
_Avoid_: Moved (for this)

**Cosmetic**:
Said of a modified entity whose change is only whitespace, layout or comments, with no change in behaviour.
_Avoid_: Formatting-only, trivial

**Region**:
A changed stretch of a file outside any entity, as in lockfiles or plain text.
_Avoid_: Hunk
