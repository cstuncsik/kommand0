# Changelog

All notable changes to kommand0 are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.33.3] - 2026-12-09

### Fixed

- Creating a workspace from a branch that exists on origin but was never fetched
  (the Add Workspace Branch field, a `/` name, `kmd workspace create --branch`)
  now fetches it instead of failing with "branch not found". A branch that
  doesn't resolve locally now costs a fetch (a typo shows git's "couldn't find
  remote ref"). Not asked of origin: a name kommand0 won't put in a refspec
  (one git refuses, or one with whitespace), a repo with no `origin`, and `<remote>/x` for another configured remote (fetch that remote
  yourself). The workspace name is checked before the fetch.
- In a `--single-branch` clone, a refspec is added to `remote.origin.fetch`
  only once a branch (an issue's linked branch, or one you check out) has been
  fetched, and as a `<branch>*` glob, so a branch that doesn't exist, or is
  later deleted on origin, no longer breaks every later `git fetch`. The glob
  also fetches every origin branch starting with that name, and stays in the
  config after the workspace is gone. (Exact refspecs written by earlier
  releases are left as they are.)
- kommand0's fetches, worktree creates and `gh` calls no longer let Git
  Credential Manager open its GUI prompt.
- A branch named `head` (in any letter case) can no longer be checked out from
  a remote or fetched, nor used as a new workspace name (accented forms like
  `héad` included, since the branch drops the accents): on a case-insensitive
  filesystem it aliases the remote's `HEAD`, and fetching it could move the
  local `origin/<default>` ref, while a local `head` branch made every later
  worktree add in the repo fail.

### Security

- kommand0's fetches lend gh's credential helper only to a GitHub origin over
  https (github.com, a GHE.com tenant, `$GH_HOST`, a host `gh auth login` knows,
  or, for an issue's linked branch, the host gh just answered for). gh answers
  any other host with `GH_ENTERPRISE_TOKEN`, so a cleanup or checkout fetch
  from, say, a GitLab HTTPS origin could send that token there.

### Changed

- **Bumped `serde_json` 1.0.149 to 1.0.157**, clearing RUSTSEC-2026-0649 and
  RUSTSEC-2026-0650 (flagged by `cargo audit`; kommand0 doesn't use
  `RawValue`).

## [0.33.2] - 2026-11-24

### Fixed

- **PR status and `p` (open PR in browser) missed PRs in busy repos**: the
  lookup only saw a repo's 100 newest PRs, which in a repo like n8n covers a
  few hours. A workspace branch not among them is now looked up among your own
  PRs too (`gh pr list --author @me`). PRs opened by someone else on such a
  repo are still only found while they are among the 100 newest.
- **`p` (open PR in browser) no longer does nothing when the PR isn't in the
  cached PR status**: it asks gh for the checked-out branch's PR
  (`gh pr view`), which finds it however busy the repo is, whoever opened it
  and whatever the branch is called on the remote. When there is no PR, the
  tree's bottom line says why (gh's reason, or a workspace without a branch of
  its own).

## [0.33.1] - 2026-11-24

### Fixed

- **`p` (open PR in browser) did nothing when a session had switched the
  worktree to another branch**: the PR lookup keyed on the workspace's stored
  branch, so the PR was never found. It now tries the worktree's live HEAD
  branch first, then the stored one, and the first lookup waits until every
  worktree's status has been checked once.

## [0.33.0] - 2026-11-14

### Added

- **Start any tab kind from the workspace detail pane.** A workspace with no
  live session shows `[Claude] [Shell] [Codex] [Gemini] [Opencode] [Pi]` in
  place of `[Open Claude]`. `[Claude]` opens the workspace like `Enter` (it
  reads `[Open]` when the workspace has saved tabs, since those come back
  whatever their kind); the others add a tab of their kind. The hint above
  them follows your keybindings. On a narrow pane, buttons that don't fit are
  left out (their keys and the palette still work).
- **`Ctrl+A` works from the tree.** The prefix and the `Ctrl+A` commands now
  work with the tree focused too, acting on the selected workspace. Two stay
  pane only and do nothing from the tree: `Ctrl+A` then `x` (closing a tab you
  can't see would forget its resume id) and `Ctrl+A` then `Ctrl+A`.
- **"New shell" palette entry**, next to the other new-tab entries.

### Changed

- A `keybindings` entry binding `ctrl+a` to a tree action is now warned about
  and ignored (the tree reserves it for the prefix).
- A `keybindings` entry whose every key is rejected now warns that the action
  is left unbound.
- The README key table and the help overlay say which `Ctrl+A` commands also
  work from the tree.

### Fixed

- Opening a new tab on a detached workspace (palette, `Ctrl+A`, buttons) restores
  its persisted tabs first instead of hiding them until the next reopen.
- A half-typed `Ctrl+A` no longer survives a click, a scroll, a paste or (in
  the pane) a sibling tab exiting, so it can't fire against a different
  workspace or tab.

## [0.32.2] - 2026-10-27

### Changed

- **The background git status and `kmd workspace status` no longer take git's
  optional index lock** (`git --no-optional-locks status`): a status check never
  rewrites a worktree's index, so a git command running there at the same
  moment can't trip over its `index.lock`.
- **Git status is checked per workspace, only when it can have changed**: about
  every 2 s while you work in one (a session busy or typed into), about every
  10 s for the selected one, at least every 5 minutes otherwise, and right after
  a create, close, detach, stop or cleanup. The background git load drops from
  continuous (every worktree, back to back) to occasional.
  `status_refresh_secs` now sets the interval for a workspace you work in.
- **An idle screen no longer repaints 20 times a second**: the 50 ms tick
  redraws only when it changed something on screen (a tab gone, focus, a
  spinner frame, a "needs you" dot), and a pointer move only when it changes a
  button's hover.
- **Keystroke echo in a session no longer waits on the previous frame, and a
  session's output no longer stalls key handling**: only redraws caused by
  output are paced (about 66 a second), and a deferred one waits on its own
  timer instead of pausing the event loop. Frames a session marks as
  synchronized (DEC mode 2026) are shown whole, not half painted; a frame left
  open still shows after 100 ms. The event loop runs on one thread instead of
  starting an idle worker per CPU core.

### Fixed

- **Closing a tab, detaching, the Stop button, starting a cleanup and healing a
  resume no longer freeze the UI while session processes exit**: a Node
  `claude` ignores the hangup and only dies at the kill 250 ms later, which
  used to be waited out on the event loop. The processes now die in the
  background, and quitting waits for them. Detaching, stopping or starting a
  cleanup with codex or opencode tabs still waits up to 1.5 s to capture their
  session id.
- **Opening the review diff (`v`) no longer freezes the UI on a big branch**:
  git computes it in the background while the dialog says "Loading diff…".
- **Creating a workspace whose name differs from another's only in case no
  longer deletes that workspace's worktree** on a case-insensitive volume (the
  macOS default), where both names share one directory: the create is refused.
  Deleting a workspace whose directory is another workspace's worktree (a case
  variant, a symlink) keeps that worktree. Applies to `kmd` too.
- **Creating a workspace can no longer stop on a git, ssh or LFS prompt** that
  reads keystrokes meant for the TUI: `git worktree add` runs
  non-interactively, like kommand0's fetches. Applies to `kmd` too.
- **A workspace whose post-checkout hook fails still gets its worktree**: git
  reports the hook's failure but keeps the worktree, which kommand0 used to
  leave behind for a row on the shared checkout (or, checking out a branch, an
  error). The failure is now reported: the TUI's notice quotes the hook's last
  line of output (or says it printed nothing), and `kmd` prints git's output as
  a warning. The reason for any fallback to the shared checkout is logged.
  Applies to `kmd` too.
- **Deleting a workspace or repo no longer freezes the UI while git removes
  worktrees** (#129): the detail pane shows "Deleting…" until its directory is
  gone, and anything kept or left behind is named.
- **Creating a workspace no longer freezes the UI while git makes its
  worktree** (about 10 s on a big repo): the worktree is made in the
  background behind a "Making the git worktree" note. Esc hides the note and
  the workspace still appears; quitting waits up to 15 s for it.
- **A create no longer adds a second workspace of the same name** when another
  kommand0 or `kmd` saved that name in the repo while the worktree was being
  made: the create is refused, and the TUI names the worktree it left. Two
  workspaces of one name left `kmd` refusing that name as ambiguous. Applies to
  `kmd` too.

## [0.32.1] - 2026-10-23

### Changed

- **The repo cleanup preview lists workspace rows whose branch is already gone**
  (#128), routed through the workspace cleanup like any other row (so
  `kmd repo cleanup` prints them as `clean up workspace '<name>'`); a row whose
  branch name is malformed is skipped as "malformed branch name".
- **A confirmed repo plan that skipped moved rows says so** (#128): the repo
  pane reads `N skipped: scan again` (appended to the delete line when plain
  branches were deleted too).

### Fixed

- **Workspace cleanup no longer dead-ends on a row it cannot resolve** (#119). A
  workspace whose worktree and branch are both already gone is now cleaned up
  (nothing to delete, the row is dropped; needs git 2.43 or newer) instead of
  refusing with "couldn't resolve the branch tip", and a workspace whose
  worktree moved to another branch now follows it: the merged branch is
  deleted, the dir is kept, and the row tracks the branch checked out there. A
  detached HEAD, an unborn branch, or a name kommand0 cannot track still
  refuse. The cleanup modal says so when the cached status can tell;
  `kmd workspace cleanup` and `kmd repo cleanup` print
  `Cleaned up workspace: <name> (branch <b> is gone; now tracks <x>, worktree kept)`
  and keep the row.
- **Workspace and repo deletes and `kmd` cleanups no longer overwrite a
  concurrent state write** (#128). `d`, `D` and the `[Delete]` button on a
  workspace or repo row, a cleanup that removed the row,
  `kmd workspace cleanup` and `kmd repo cleanup` now persist with a 3-way
  merge-save, so a `kmd workspace create` (or a TUI save) that landed
  meanwhile survives. A row another process added under a repo deleted
  meanwhile is dropped with it (its worktree dir is left on disk).
- **Cleanup refuses to follow a dir replaced by another repository** (#128). A
  workspace dir that is now an independent repo on a branch name the main repo
  also has (e.g. `main`) is refused as "on another repository" instead of
  being followed onto that name.
- **An unreadable worktree path now refuses instead of reading as absent**
  (#128): a permission error while probing the worktree says "couldn't check
  the worktree"; the branch and the row are kept.
- **`d` is ignored while that row's cleanup runs** (#128), as are `D` and the
  `[Delete]` button; a repo delete is likewise ignored while a cleanup of its
  rows or of its branches runs.

## [0.32.0] - 2026-10-21

### Added

- **Pi session tabs**: `Ctrl+A p` (the new `new-pi` keybinding action) and a
  "New pi" palette entry open an embedded [pi](https://github.com/earendil-works/pi)
  coding agent, marked `π` in the tab strip. Like Claude and gemini tabs, a pi tab
  pre-assigns its session id and resumes the conversation when the workspace
  reopens (via pi's `--session-id`, which needs pi 0.76 or newer). New config
  fields `pi_bin`/`pi_args` (also on the settings page), with a `KOMMAND0_PI_BIN`
  env override taking precedence.

## [0.31.0] - 2026-10-10

### Added

- **Rebindable `Ctrl+A` commands.** The embedded pane's post-prefix keys (`Ctrl+A`
  then `c`/`s`/`e`/`g`/`o`/`[`/`]`/`l`/`r`/`x`/`d`/`t`) are now `keybindings`
  actions like the tree keys (`new-claude`, `new-shell`, `new-codex`, `new-gemini`,
  `new-opencode`, `prev-tab`, `next-tab`, `last-tab`, `rename-tab`, `close-tab`,
  `detach`, `back-to-tree`; `quit`, `add-repo` and `add-workspace` are shared
  with the tree, so one rebind moves both the tree key and its `Ctrl+A` form),
  and the help overlay (`?`) shows the live keys of each pane.
  `back-to-tree` and `quit` can be rebound but never unbound: a pane left with
  no key for one of them gets the defaults back there, displacing whatever took
  them, with a warning in the tree border. The prefix key itself, `Ctrl+A` then
  a digit and `Ctrl+A Ctrl+A` stay fixed.
- **`Ctrl+A a` / `Ctrl+A w`: add a repository / workspace from the embedded
  pane.** The tree's `a` / `w` modals open over the pane (the session keeps
  running, typing goes to the modal); the new row appears in the tree, the pane
  keeps showing the session you were in, and `Ctrl+A w` targets the shown
  workspace's repo.

### Changed

- **After `Ctrl+A`, a modified key is its own chord.** `Ctrl+A Ctrl+Q` no longer
  quits and `Ctrl+A Alt+<letter>` no longer acts as the plain letter; both are
  swallowed unless bound.

### Fixed

- **The help overlay and the README key table list `Ctrl+]`**, the prefix-less
  way back to the tree.
- **`Ctrl+A q` marks running sessions stopped, like the tree's `q`**, so
  `state.json` and `kmd` no longer see phantom running sessions until the next
  launch.
- **Adding a repository or workspace under a name or newest-first sort keeps the
  cursor on its row** instead of on whatever slid into its index.

## [0.30.1] - 2026-10-09

### Fixed

- **New branch names have their accents stripped.** A workspace created from an
  issue took the branch name GitHub generated from the title, accents included
  (`359-frizbi-ajándék-hiányzik…`), and a workspace named with accented letters
  forked a branch of the same name. GitHub then flags that ref on the PR as "the
  head ref may contain hidden characters" and escapes it into an unreadable
  `\u00e1…` in every link. The issue branch is now named by kommand0 in GitHub's
  own `<number>-<title>` shape, accents stripped (`359-frizbi-ajandek-hianyzik…`,
  via `gh issue develop --name`; when the title can't be read, GitHub names it
  as before), and a forked branch is the accent-stripped workspace name; the
  workspace and its worktree dir keep the name as typed. Existing workspaces and
  already-linked branches are untouched.

## [0.30.0] - 2026-09-30

### Fixed

- **Cleanup no longer calls the GitHub API, so a rate limit can't stop it.**
  The repo scan ran one `gh pr list` per branch and aborted on the first
  failure (`API rate limit exceeded`) in repos with many branches. Both
  cleanups now decide "merged" from local git: a branch is merged when its
  changes are already on the default branch, by a merge commit, or by a squash
  (or a one-commit rebase) that replays to exactly the commit on the default
  branch and landed after the branch's newest commit. Squash detection needs
  git 2.38 or newer. A branch with no commits of its own never qualifies, nor,
  per its reflog, one just created at a merged tip. The repo scan fetches the
  default branch first and, when that fails, says so once (the detail pane,
  the preview, or a `kmd` warning); the workspace cleanup fetches only when
  the local copy says not merged, and reports a failed fetch with its refusal.
  Confirming a preview after the default branch was rewound deletes none of
  the plain branches (workspace rows re-check on their own).
- **Workspace cleanup no longer deletes changes git was told not to show.**
  Untracked files under `status.showUntrackedFiles=no`, edits to files flagged
  `--assume-unchanged` or `--skip-worktree`, and changes a stale fsmonitor or
  untracked cache missed: its clean check and git's own in `worktree remove`
  both trusted those, so the removal took them. The refusal names what it
  found. Ignored files still go with the worktree, as before.
- **The issue-branch fetch (now also the cleanups' default-branch fetch) stays
  on its one ref.** It no longer pulls tags, asks an askpass helper for
  credentials (VS Code terminals set one; gh's own fetch for an issue branch
  can't either), or updates a local branch that a configured
  `remote.origin.fetch` maps into `refs/heads/`, and a failed fetch shows
  git's own error line.
- **A stalled fetch gives up on its own, and `GIT_SSH` is honored.** kommand0
  stops waiting after 20 s and leaves a slow fetch to finish; a dead ssh
  connection now ends through keepalives, and an https transfer after 5
  minutes without progress (each half of that limit only if you didn't set
  your own). `GIT_SSH` is no longer replaced by plain ssh, and a plink, putty,
  tortoiseplink or `simple` ssh variant no longer gets OpenSSH options.
- **Long messages in the detail pane wrap** instead of being cut off at its
  edge: a cleanup outcome or refusal, its notes, a spawn error.

### Changed

- **"Merged" follows the default branch's history, not the PR's state.** A
  branch merged by a local merge commit, with no PR, is now cleaned up. A
  squash whose diff differs from the branch (a conflict resolved while
  merging) and a multi-commit rebase merge are kept; see Troubleshooting in
  the README.
- **Both cleanups need a default branch** (`origin/HEAD`, `origin/main`,
  `origin/master`, `main` or `master`) and stop with an error without one,
  pointing at `git fetch origin` and `git remote set-head origin -a`.
  `kmd repo cleanup --dry-run` fetches the default branch too, and the plan
  table drops its PR column (BRANCH / ACTION), as does the TUI preview.

## [0.29.1] - 2026-09-25

### Changed

- **Clicking a workspace that has a live session now focuses the session.** A
  tree click always left the keyboard on the tree, so typing at the session you
  had just clicked fired tree actions instead (`p` opened the PR, `x` detached
  it, `s` re-sorted the list). A running workspace now takes the keyboard on
  click, the same as pressing Enter on it, so a stray letter lands in the
  session as text. Workspaces without a session, repo rows and the empty tree
  space still focus the tree, so clicking back out of a session works as
  before; to run a tree action on a running workspace after clicking it, press
  `Ctrl+]` (or `Ctrl+A t`) first.

## [0.29.0] - 2026-09-25

### Added

- **Repo-level cleanup of merged-PR branches.** `c` on a repo row in the TUI
  scans the repo's local branches off the render loop (one `gh pr list` per
  branch), previews the plan in a `Clean Up Repo` modal and, on `y`, deletes
  every branch whose PR is merged and whose tip is exactly the merged commit.
  Branches that belong to a kommand0 workspace are routed through the existing
  workspace cleanup (one shared pane-capture grace for the set); a branch
  checked out elsewhere is skipped with its path. The outcome lands in the repo
  detail pane, and a scan that finishes while something else owns the keyboard
  is parked and reviewed on the next `c` instead of stealing the screen. The
  repo detail pane also offers a clickable `[Clean up branches]` button, and
  the palette lists a `Clean up branches: <repo>` entry per repo. The
  same flow is `kmd repo cleanup <repo> [--dry-run] [--force]` on the CLI:
  `--dry-run` prints the BRANCH / PR / ACTION table only, a non-interactive run
  needs `--force`, and the exit code is 1 when any item failed.
- **`protected_branches` config key**: exact branch names neither cleanup
  deletes. Default `develop`, `development`, `staging`; a configured list
  replaces it, so `[]` disables it, while `main`/`master`/`origin/HEAD` stay
  refused regardless. `--force` never bypasses it.

### Changed

- **Workspace cleanup honors `protected_branches`** (default
  `develop`/`development`/`staging`), re-reads `config.json` when it runs and
  aborts on an unparseable or unreadable file instead of degrading to the
  default list, and refuses a worktree whose HEAD is no longer on the
  workspace's branch, since removing it would take the other branch's checkout
  with it.

### Fixed

- **The help overlay now names the command palette.** The `:` row read "Go to
  workspace", a leftover from when the palette only jumped to workspaces; it now
  reads "Command palette: go to / actions".

- Clicking the first cell of a detail-pane button (`[Open Claude]`,
  `[Clean up]`, `[Clean up branches]`) now registers; the hit regions were
  shifted one column to the right of the rendered label.

## [0.28.0] - 2026-09-24

### Added

- **Create a workspace straight from a GitHub issue.** Type an issue reference (`123`,
  `#123`, or an issue URL) into the Add Workspace **Name** field, or pass
  `kmd workspace create --issue <ref>` (a positional name is detected the same way):
  `gh issue develop` adopts the issue's linked branch or creates one on `origin`, and the
  workspace is named after it. The lookup runs off the render loop behind a dialog you can
  Esc out of, and every failure reports gh's own reason rather than quietly forking a
  local branch. Esc stops the waiting, not the lookup, so a resubmit is held until the
  running one lands (two concurrent lookups could otherwise link two branches to the
  same issue). A linked branch that lives in another repository is refused rather than
  matched by name against `origin`. gh is pinned to `origin` whenever its URL names a
  repo, port included; where it doesn't
  and another remote could be picked instead, kommand0 refuses rather than write to a repo
  you didn't name. On a `--single-branch` clone the linked branch is outside `origin`'s
  refspec, so kommand0 adds it to `remote.origin.fetch` in your repo's git config: one
  line per issue branch, left in place afterwards.

### Changed

- **An all-digit workspace name now means an issue.** In the TUI's Add Workspace dialog, a
  Name like `2024` creates the workspace on the branch GitHub links to issue 2024 instead
  of a workspace called `2024`; fill the **Branch** field to get a plain workspace on a
  named branch. `kmd workspace create <digits> --repo x` changes the same way, with
  `--fork`, `--no-worktree` or `--branch` to keep the old behaviour.

### Fixed

- **A stray `GH_REPO` no longer retargets kommand0's `gh` calls.** It overrides the
  repository gh would infer from your remotes, so PR/CI status and the merged-PR
  cleanup could read a different repository than the one you're in.
- **`core.sshCommand` is honoured again when kommand0 fetches or calls `gh`.** Forcing
  ssh into batch mode used to replace a repo-scoped identity with the default key, so
  on an SSH origin with `core.sshCommand` set the issue fetch failed with
  `Permission denied` *after* the linked branch had already been created.

## [0.27.3] - 2026-09-20

### Fixed

- **Workspace cleanup can no longer strand a half-removed worktree.** Git deletes
  a worktree's admin entry *before* it unlinks the files, so a `git worktree
  remove` that died part-way (an ignored dir whose mode blocks deletion, such as
  mkcert's `.certs`; a dev server recreating files under it) left a half-deleted
  tree, a live branch and a still-registered workspace. Every retry then died on
  the unreadable git status, so there was no way to finish the cleanup from
  kommand0 at all. Cleanup now tells the two failure shapes apart by re-probing
  the path instead of guessing: a refusal reports git's own reason (it checks
  things kommand0's gate does not, such as a dirty submodule) rather than the
  blanket "it may have changes", and a tree git has already half-deleted, which
  is unusable and whose tracked content the gate just proved identical to the
  merged PR tip, is deleted the rest of the way so the workspace can be
  deregistered. A directory that genuinely cannot be removed is named in the
  error with the branch left intact, so a retry still works. A directory that was
  already wreckage when cleanup started is never deleted for you: kommand0 cannot
  prove what is in it, so it asks.

## [0.27.2] - 2026-09-11

### Fixed

- **Caps Lock now uppercases typing in embedded sessions** on terminals that
  speak the Kitty keyboard protocol (Ghostty, kitty, WezTerm, ...), which
  report the unshifted key plus a Caps Lock flag instead of the uppercase
  character; the pane flips the case before forwarding, as a real terminal
  would.

### Changed

- **`rustsec/audit-check` is pinned to a Node 24 commit**, clearing the last
  "Node.js 20 is deprecated" warning in CI. Upstream has not tagged a release
  since moving to Node 24, so the pin is a SHA: it is `v2.0.0` plus two doc
  commits and the Node 24 bump, with `dist/index.js` untouched, so the action
  code is identical to the tag. Revert to a tag when one ships.
- Reworded the code comments added in 0.26.0 and 0.27.0 to drop em dashes,
  matching the project's writing conventions. No behaviour change.

## [0.27.1] - 2026-08-29

### Fixed

- **The Security audit job no longer fails on a permissions error.** The repo's
  default workflow token is read-only, but `rustsec/audit-check` publishes its
  findings as a check run, so the first advisory to actually match 403'd with
  "Resource not accessible by integration" and failed the job for a permissions
  reason rather than a security one. Only post-merge `push` runs were affected:
  on `pull_request` the action skips the Checks API. The audit job now grants
  itself `checks: write`; the rest of CI keeps the read-only default.

### Changed

- **Bumped `lru` 0.18.0 to 0.18.3** (transitive, via `ratatui-core`), clearing
  RUSTSEC-2026-0253: `LruCache::pop()` was not panic-safe and could leave
  dangling pointers behind. Reaching it needs `catch_unwind` around a panicking
  key `Drop`, which this project does not do.

## [0.27.0] - 2026-08-29

### Added

- **Icon legend**: the `?` overlay gained an Icons section explaining every
  glyph in the UI (workspace dot, PR/CI glyphs, tree carets and sort tag, the
  clickable row buttons, and the session-tab markers), each rendered in the
  colour it actually appears in, because colour is half the meaning: the same
  `●` is "needs you", "producing" or "active" depending on it. The same
  content is in the README for browsing outside the app. The legend sits after
  the keybinding sections so it doesn't push them out of reach, and its PR rows
  are built by calling the real glyph helpers, so they can't drift.

## [0.26.1] - 2026-08-29

### Changed

- **CI/release run `actions/checkout@v7`** (was `@v4`), clearing the "Node.js 20
  is deprecated" annotation on every job. No workflow uses
  `pull_request_target` or `workflow_run`, so v7's fork-PR checkout block
  doesn't apply here. `rustsec/audit-check@v2` still runs on Node 20: its
  `main` is on Node 24, but upstream hasn't tagged a release with it.

## [0.26.0] - 2026-08-29

### Added

- **Reorderable repos and workspaces**: the tree no longer forces
  order-of-addition. `K`/`J` move the selected repo (or workspace, within its
  own repo) and save that order; `s` toggles a name sort and `t` a
  date-added sort, each cycling ascending → descending → off, applying to
  whichever level the cursor is on. Both sorts are a *view* over the saved
  manual order: turning one off restores it, and moving an item while a sort
  is live freezes what is on screen as the new saved order. The active sorts
  show in the tree title, the command palette can set either level's order
  directly, and all four actions are rebindable (`move-item-up`,
  `move-item-down`, `sort-by-name`, `sort-by-added`). Repos now record an
  `added_at` timestamp; repos tracked before this release have none and sort
  as the oldest.
- **`kmd repo move|sort` and `kmd workspace move|sort`**: the CLI mirrors the
  same ordering, and `repo list` / `workspace list` print the active sort's
  view. `move` with no room left reports it and exits 0 rather than failing.

## [0.25.4] - 2026-08-11

### Fixed

- **The embedded pane is scrollable when the child doesn't take the mouse**:
  panes now keep 2000 lines of history, and the wheel scrolls that view for a
  mouse-less child (e.g. a shell running a dev server). Previously wheel
  ticks were dropped and scrolled-off output was discarded, so long output
  couldn't be read back even after the process stopped. The view stays
  anchored while new output streams, typing/pasting snaps back to the live
  screen, and in the alternate screen the wheel converts to arrow keys
  (honoring application cursor mode) so pagers scroll too.
- **Dev servers no longer outlive their pane**: closing a session tab, a
  workspace, or the app now SIGKILLs the pane's process groups (the shell's
  foreground job and the child's own group) after the SIGHUP grace, so a
  `npm run dev`-style server that ignores the hangup can't keep running (and
  holding its port) from a closed worktree session.

## [0.25.3] - 2026-08-09

### Fixed

- Trackpad vertical scrolling over an embedded pane no longer switches session
  tabs: horizontal ticks arriving mid-vertical-scroll are treated as finger
  drift and ignored. Wheel tab-switching is also rate-limited (one switch per
  200ms), so a horizontal trackpad swipe flips one tab instead of spinning
  through all of them.

## [0.25.2] - 2026-08-04

## [0.25.1] - 2026-08-03

### Fixed

- Long error messages in the Add-Workspace and Add-Repository modals now wrap
  across multiple lines instead of being clipped to one row, so failures like
  "branch is already used by worktree at <path>" show the full reason.
- Confirm-modal messages (delete workspace/repo/profile, branch checkout) wrap
  instead of clipping, so the profile-delete preview counts stay visible.
- The CI-pending PR glyph is now `○` instead of `◍`, which many terminal fonts
  render oversized via font fallback, making it look bigger than the other
  tree-row icons.

## [0.25.0] - 2026-07-31

### Added

- **Profile delete** from the CLI (`kmd profile delete <name> [--force]`) and
  the TUI palette ("Delete profile: <name>" with confirmation), removing the
  profile's git worktrees (branches kept) and its directory; plus
  `kmd profile list`.

### Fixed

- **Deleting or renaming a profile now refuses while a running kommand0/kmd
  instance is using it** (flock-based instance locks; instances started by
  older versions are not detected).

## [0.24.1] - 2026-07-29

## [0.24.0] - 2026-07-29

### Added

- **Codex, gemini and opencode session tabs**: `Ctrl+A e`/`g`/`o` (and the
  "New codex/gemini/opencode" palette entries) open an embedded `codex`,
  `gemini` or `opencode` alongside the Claude and shell tabs. New config
  fields `codex_bin`/`codex_args`, `gemini_bin`/`gemini_args` and
  `opencode_bin`/`opencode_args` mirror claude's pair, with `KOMMAND0_CODEX_BIN`,
  `KOMMAND0_GEMINI_BIN` and `KOMMAND0_OPENCODE_BIN` env overrides taking
  precedence. Gemini tabs resume their conversation when the workspace
  reopens (like Claude tabs). Codex and opencode tabs capture the session id
  their CLI prints when a session closes and resume it on reopen; quitting
  kommand0 (or detaching a workspace) now gracefully terminates them first
  and captures the id opencode prints on SIGTERM, and codex session ids are
  captured from codex's own session store right after the tab starts, so a
  codex tab still open at quit, or lost to a kommand0 crash, resumes too.
  Anything uncaptured still reopens fresh.

### Fixed

- The right pane's border title and the status bar's mode badge now name the
  active tab's kind (previously always "claude", wrong for shell tabs).
- Reopening a claude or gemini tab whose persisted entry isn't a kommand0-minted
  uuid (hand-edited or corrupt `state.json`) now persists the fresh session's id
  in the entry's place, instead of keeping the junk entry forever.

## [0.23.1] - 2026-07-25

### Changed

- README: added a Troubleshooting section (missing PR status, embedded pane not
  opening, tmux Shift+Enter and clipboard, empty tree from a different
  profile/state dir, what to include in bug reports) and fixed the dead Claude
  Code CLI docs link.

## [0.23.0] - 2026-07-23

### Added

- **`Ctrl+A d` detaches a workspace's sessions from inside the pane**: kills
  the embedded processes to free memory but keeps every session entry, so
  reopening the workspace restores the full tab row (Claude tabs resume their
  conversation, shell tabs respawn fresh). The in-pane counterpart of closing
  the pane with `x` from the tree; `Ctrl+A x` still closes-and-forgets the
  active tab.

## [0.22.0] - 2026-07-22

## [0.21.0] - 2026-07-21

### Added

- **Horizontal scroll switches session tabs**: a tilt-wheel tick (or
  Shift+scroll) anywhere over the right pane switches the visible workspace's
  session tabs, wrapping, whether the pane is focused or just hovered; the
  unmodified vertical wheel keeps scrolling content.

### Changed

- **New worktrees are created at `worktrees/<repo-id>/<name>`** inside the
  profile dir (previously flat `worktrees/<name>`); existing worktrees stay
  where they are and keep working, no migration needed. Where a workspace name
  now matches rows in several repos, `kmd` workspace commands ask for the ID
  (the first column of `kmd workspace list`) instead of guessing.

### Fixed

- **Workspace names only need to be unique within their repo** (was: globally,
  so a `development` workspace in one repo blocked creating `development` in
  another).

## [0.20.0] - 2026-07-20

### Added

- **Shell tabs survive restarts**: reopening a workspace's sessions restores
  the whole tab row in its original order. Claude tabs resume their
  conversation as before; shell tabs come back as fresh shells (a shell's
  running command and scrollback are not recoverable). Shell tabs can now be
  renamed too, and the title sticks across restarts; a shell tab you close or
  `exit` stays closed.

### Fixed

- **Healed resumes keep their tab position**: a resume that auto-heals to a
  fresh session no longer drifts to the end of the stored tab order; the
  healed tab keeps its position on the next reopen.
- **Closed tabs stay closed**: closing (or exiting) the last session tab of a
  workspace whose sessions were first persisted during the same run could
  resurrect it on the next reopen; the save merge now tracks what it last
  wrote instead of the startup snapshot.

## [0.19.1] - 2026-07-19

### Fixed

- **Less scroll lag right after resuming workspaces**: the resume-failure
  screen scan now runs at most twice a second instead of every 50ms tick, so
  it no longer fights the replaying sessions for their terminal buffers on
  the UI thread during the first seconds after a resume.

## [0.19.0] - 2026-07-19

### Added

- **Hover-scroll**: the mouse wheel over the content pane scrolls the visible
  embedded session without moving focus (the tree keeps the keyboard), and the
  output that scroll provokes no longer flags the session as "needs you".

### Fixed

- **Resuming several sessions at once no longer lags or glitches the UI**:
  output from panes in non-visible workspaces no longer forces a repaint per
  chunk, and visible-pane redraws are paced at ~66fps (a burst defers the
  repaint by at most 15ms instead of dropping it).

## [0.18.2] - 2026-07-19

### Fixed

- **Scrolling no longer fakes "working"**: output a session produces in direct
  response to user input (scroll-wheel redraws, keystroke echo) no longer
  lights the activity spinner or the flashing dot, and a scrolled pager no
  longer counts as a busy shell. Real work at most starts the spinner ~0.5s
  later.

## [0.18.1] - 2026-07-19

### Changed

- **Selected workspace stays highlighted**: the selected tree row keeps its
  bold highlight color while focus is in the embedded pane, instead of
  dropping to the muted color (the pane border and TREE/CLAUDE badge already
  indicate focus).

## [0.18.0] - 2026-07-19

### Changed

- **Flashing green dot while producing**: a workspace row's status dot now
  pulses green in step with the activity spinner while any of its session
  tabs is producing output.
- **Smaller merged-PR glyph**: the tree row's merged indicator is now the
  1-column `●` instead of the oversized `⬤`.

## [0.17.2] - 2026-07-19

## [0.17.1] - 2026-07-19

### Fixed

- **Add Workspace now handles branches with `/` in the name** — typing an
  existing branch like `user/feature` into the Name field checks it out
  directly (the workspace gets the path-safe `user-feature` name) instead of
  failing validation with "must not contain a path separator". The Name field
  may also be left blank when the Branch field is filled; the workspace name
  is then derived from the branch the same way.

- **Docs: drag-to-select under tmux needs `set -s set-clipboard on`** — the
  0.17.0 README claimed tmux's default `set-clipboard` passes the OSC 52 copy
  through; the default (`external`) actually drops clipboard requests from
  applications inside panes, so the copy silently never landed.

## [0.17.0] - 2026-07-18

### Added

- **Drag-to-select in embedded panes** — dragging over a pane whose program
  hasn't enabled mouse reporting (a shell tab at rest, logs, build output)
  now selects the dragged cells tmux-style: content-aware reading-order
  selection over the live grid (never tree text or borders), a reversed
  highlight while dragging, and an OSC 52 clipboard copy on release (native
  in Ghostty/kitty/iTerm2/WezTerm; tmux's default `set-clipboard` passes it
  through). A program that has enabled mouse reporting (claude's UI,
  `lazygit`, …) keeps receiving every mouse event exactly as before —
  Shift+drag remains the raw-screen bypass for those.

## [0.16.0] - 2026-07-15

### Added

- **Focus events for embedded sessions** — a child that opts into terminal
  focus reporting (mode 1004, as Claude does) now receives synthesized
  `CSI I`/`CSI O` on real focus edges: the composite of the terminal
  window's own focus (kommand0 enables mode 1004 upstream), whether the
  embedded pane owns input, and whether the tab is the active one of the
  selected workspace. Edge-triggered per tab, so switching tabs or bouncing
  to the tree and back informs each session exactly once. The per-tab
  synthesis works under tmux even without `focus-events`; add
  `set -g focus-events on` to also propagate the window dimension.

## [0.15.0] - 2026-07-14

### Added

- **`{` / `}` repo jumps in the tree** — move straight to the previous / next
  repo header, skipping workspace rows (vim-style, clamped at the outermost
  repo; works on the filtered view too). Rebindable as `prev-repo` /
  `next-repo`.
- **`Ctrl+A l` — last-active tab** — the tmux-style prefix chord toggles back
  to the previously active session tab of the workspace (a closed tab simply
  no-ops). The resting embedded hint now also names `Ctrl+]` as the fast way
  back to the tree.
- **Armed `Ctrl+A` indicator** — while the tmux-style prefix is waiting for
  its second key, the status line shows `Ctrl+A …` plus the accepted keys
  instead of the resting hint; it disappears on the next keypress.

## [0.14.1] - 2026-07-13

### Fixed

- **Docs drift (v0.12–v0.14)** — README documents the profiles CLI
  (`kmd profile rename`, the global `--profile` flag), `--no-worktree`,
  the tab-rename and `Delete` keybindings, the actual `Enter` vs `e`/`r`/`R`
  split, and the full release output (macOS universal + Linux x86_64 +
  Homebrew tap); the help overlay gains the shell-tab row; `kmd profile
  rename --help` mentions the Claude session-store migration; the agent
  guide catches up on profiles, migration ordering, and test hermeticity.

## [0.14.0] - 2026-07-13

### Added

- **Shift+Enter under tmux** — kommand0 now requests xterm's modifyOtherKeys
  (mode 1) when running inside a tmux configured with `set -s extended-keys on`
  and `set -s extended-keys-format csi-u`, so Shift+Enter inserts a newline in
  embedded sessions instead of submitting (tmux then delivers it as
  `CSI 13;2u`; ordinary keys keep their classic encodings, and the request is
  reset on every exit path). With tmux's default options (`off`/`xterm`) the
  startup hint now names that exact two-line config; `Alt+Enter` remains the
  zero-config fallback.

## [0.13.1] - 2026-07-12

### Fixed

- **`kmd profile rename` now migrates Claude Code's session stores** — Claude
  keys its per-directory transcripts by a slug of the working directory
  (`~/.claude/projects/<slug>/<uuid>.jsonl`, honoring `CLAUDE_CONFIG_DIR`), so
  renaming a profile moved every worktree out from under its store and every
  embedded session resumed as a fresh conversation. The rename now moves each
  affected store dir along (best-effort, like the git worktree repair:
  collisions, overlong hashed store names, and failed moves become warnings
  naming the manual fix).
- **A missed `--resume` is no longer silent** — when Claude's store has no
  session for the stored id (e.g. a moved directory), the auto-heal still
  starts a fresh tab but now names the lost session id in the banner and the
  log, and notes that the old transcript keeps its uuid filename under
  `~/.claude/projects/`.
- **tmux newline hint** — under tmux the kitty keyboard protocol never passes
  through, making Shift+Enter indistinguishable from Enter in embedded
  sessions; kommand0 now shows a one-time startup hint pointing at
  `Alt+Enter` (which works everywhere), and the help overlay + README
  document it.

## [0.13.0] - 2026-07-12

### Added

- **`kmd profile rename <old> <new>`** — renames a profile directory and keeps
  it working: worktree and session-log paths stored in the profile's
  `state.json` are rewritten to the new location, and each moved worktree's
  git link is repaired (`git worktree repair`; a failed repair is reported as
  a warning to rerun by hand). Worktrees still at the pre-profiles data-dir
  root are left alone. Renaming `default` is allowed — the next plain run
  starts a fresh default profile. Caveat: don't rename a profile while a
  kommand0/kmd instance is running on it (nothing locks the directory).

## [0.12.0] - 2026-07-11

### Added

- **Profiles** — `kommand0 --profile <name>` / `kmd --profile <name> …` run fully
  isolated instances: each profile keeps its own `state.json`, `config.json`,
  `kommand0.log`, `sessions/`, and `worktrees/` under `<data dir>/profiles/<name>`.
  Omitting the flag uses the `default` profile. On first run a legacy `state.json`/
  `config.json` at the data-dir root moves into `profiles/default/` automatically
  (existing worktrees and session logs stay in place and keep working).
  Embedded sessions inherit the profile via `KOMMAND0_PROFILE`, so a `kmd` run
  inside a profiled session targets the same profile (an explicit `--profile`
  still wins). `KOMMAND0_STATE_DIR` still targets an exact directory and cannot
  be combined with `--profile`. Caveat: don't run a pre-profiles binary and
  this version concurrently across the migration — the old binary writes the
  old root location again (split-brain). Two new binaries racing the very
  first migration can transiently see fresh state until the files land; the
  worst case is the documented abort-and-retry, not data loss.

## [0.11.0] - 2026-07-08

### Changed

- **Workspace branches drop the `kommand0/` prefix** — a new workspace forks a
  branch named exactly after the workspace (`demo`, suffixed `demo-2`, `-3`, …
  on collision with any local or origin branch), so remote refs read
  `origin/demo` instead of the remote-lookalike `origin/kommand0/demo`.
  Existing prefixed branches keep working unchanged (status, PRs, cleanup).
  Cleanup's ownership gate is relaxed accordingly: it now refuses only the
  repo's default branch and malformed names — its merged-PR, clean-worktree,
  and tip-equality guards are unchanged — which deliberately means an adopted
  (non-kommand0) branch **can** now be cleaned up once its PR merges. Deletion
  remains local-only; the remote branch is never touched.

## [0.10.0] - 2026-07-05

## [0.9.0] - 2026-07-05

### Added

- **Settings page** — press `,` in the tree to open a full-screen editor for the
  simple `config.json` fields (`claude_args`, `claude_bin`, `shell`, `notify`,
  `theme`, `status_refresh_secs`, `tree_width_pct`). `j`/`k` select, `Enter`
  edits (blank = back to default), `Enter` saves the field, `Esc` cancels/closes.
  Saves rewrite only the edited key — unknown/hand-edited keys in the file are
  preserved — and theme / tree width / notify apply live; `claude_args`,
  `claude_bin`, and `shell` apply to the next spawned tab. `keybindings` and
  `theme_colors` remain file-only. Rebindable as `settings`.
- **Versioned `state.json`** — the state file now carries a `version` field, stamped
  on every save, with a migration seam on load. Files written by older versions (no
  `version` field) still load unchanged, so a future schema change can migrate an
  existing state instead of bricking it. Groundwork for a stable 1.0.

## [0.8.0] - 2026-07-05

### Added

- **Two-pane diff dialog** — the review-diff view (`v`) is now GitHub-style: a
  collapsible file tree on the left, the selected file's diff on the right
  (`git diff <default>...HEAD`, coloured by add / remove / hunk). `Tab` switches
  focus; in the file pane `j`/`k` move and `Enter`/`l`/`h` expand/collapse
  folders; in the diff pane `j`/`k`, `PgUp`/`PgDn`, `g`/`G` scroll; click or
  select a file. `Esc`/`v`/`q` close.
- **Open PR in a browser** — press `p` on a workspace to open its GitHub PR
  (from the cached PR/CI status) in your default browser. Rebindable as
  `open-pr-web`.

## [0.7.1] - 2026-07-04

### Added

- **PR/CI status column** — each own-branch workspace surfaces its GitHub PR at a
  glance: a compact `#12 ✓` in the tree row (`✓` checks passing · `✗` failing ·
  `◍` pending · `⬤` merged · `✕` closed) and a full `PR #12 · open · CI passing ·
  approved` line + URL in the detail pane. One read-only `gh pr list` per repo,
  off the render loop, refreshed periodically. Requires `gh` installed and authed.

### Removed

- **Open PR** — the `p` action, palette entry, `[Open PR]` detail button, and the
  `kmd workspace open-pr` CLI subcommand are gone. The diff review (`v`) and the
  new PR/CI status column replace it; create PRs from the embedded Claude or a
  shell tab (which write a real description rather than `--fill` from commits).

## [0.7.0] - 2026-07-04

### Added

- **Review a workspace's diff in-pane** — press `v` on a workspace to open a
  scrollable overlay of its PR-style diff (`git diff <default>...HEAD` — the
  committed changes a PR would show), coloured by add / remove / hunk. `j`/`k`,
  `PgUp`/`PgDn`, and `g`/`G` scroll; `Esc`/`v`/`q` close. Rebindable as
  `review-diff`.

## [0.6.1] - 2026-07-04

### Added

- **Click to focus a pane** — clicking the tree or the content pane now focuses
  it, mirroring the keyboard. A click in the content pane focuses the embedded
  session and passes through to Claude; a click anywhere in the tree pane —
  including the empty space below the rows — focuses the tree, so a
  one-repo/one-workspace layout is no longer keyboard-only for getting back out
  of Claude.

## [0.6.0] - 2026-07-03

### Added

- **Dimmed text in the embedded pane** — faint output (SGR 2), such as Claude
  Code's ghosted input suggestions, now renders dimmed instead of solid white,
  so a suggestion no longer reads like text you already typed.

### Changed

- **Terminal stack upgraded** — ratatui 0.29 → 0.30, vt100 0.15 → 0.16 (which is
  what unlocks the dim attribute above), and crossterm 0.28 → 0.29 to match
  ratatui's default backend. The minimum supported Rust version is now **1.88**,
  declared via `rust-version`.
- **Supply-chain guard** — CI now runs `cargo audit` against the RustSec
  advisory database on every push and PR, and `anyhow` was bumped to 1.0.103 to
  clear RUSTSEC-2026-0190.

## [0.5.1] - 2026-07-03

### Changed

- **Calmer activity indicators** — the "working" spinner now rides through a
  Claude session's bursty output (a ~2s window) instead of flickering on every
  sub-second pause, and a workspace is only flagged idle / "needs you" after it
  has been genuinely quiet for ~3s. Feel over accuracy: fewer rapid state flips,
  a clearer "is this actually idle" read.

## [0.5.0] - 2026-07-03

### Added

- **Add-workspace branch detection** — when adding a workspace by name with the
  Branch field blank, if a git branch with that exact name already exists (local
  or `origin`), a prompt offers to check it out instead of silently forking a new
  `kommand0/<name>` branch. An explicitly-filled Branch field is unchanged. The
  `kmd workspace create <name>` CLI has the same detection: on a terminal it
  prompts to check the branch out, non-interactively it forks as before and notes
  it on stderr; a new `--fork` flag forces a new branch (`--branch` still checks
  one out explicitly).

### Fixed

- **Paste into TUI text inputs** — bracketed paste now works in the add-repo and
  add-workspace modals, the command palette, and the workspace filter. Previously
  a terminal paste was only forwarded to the embedded Claude pane and silently
  dropped in every other input.
- **`?` opens help on Kitty-protocol terminals** — on Ghostty, Kitty, WezTerm,
  foot, and recent iTerm2, pressing `?` now opens the help overlay instead of
  typing `/` into the tree filter.
- **No false activity spinner for an idle foreground shell** — an interactive
  foreground program in a shell tab (nvim, `less`, a pager, `htop`) no longer
  holds the activity indicator busy indefinitely.

## [0.4.0] - 2026-07-03

### Added

- **Resizable tree pane** — adjust the left tree pane's width with `<` (shrink)
  and `>` (widen) in 5% steps, clamped to 15–60%, or drag the border between the
  tree and content panes with the mouse. The live value is per-session
  (resets next launch); set a persistent default with the new `tree_width_pct`
  config knob (default 30, clamped to the same range). Both keys are rebindable
  (`shrink-tree` / `widen-tree`).

## [0.3.0] - 2026-06-29

### Added

- **`.worktree-copy` manifest** — copy files from the repo root into each new
  workspace worktree (ports the personal `wt` shell helper). Put one glob per
  line in `<repo>/.worktree-copy` (`#` comments and blank lines ignored, paths
  relative to the repo root); every match is copied into the worktree preserving
  its relative path. With no manifest it falls back to copying `.env*` — the
  usual case of carrying local env files across worktrees. Best-effort: copy
  failures are logged, never block worktree creation.

## [0.2.3] - 2026-06-28

## [0.2.2] - 2026-06-28

### Added

- **Shell session tabs** — open a `$SHELL` tab in a workspace's worktree with
  `Ctrl+A s` (alongside Claude tabs via `Ctrl+A c`). Run anything in it — codex,
  lazygit, a REPL, or `tmux`/`zellij` for splits inside the pane. Shell tabs are
  marked `$` in the tab strip and are ephemeral (a fresh process, not resumed);
  Claude tabs still persist + resume. Set the command with the `shell` config
  (default `$SHELL`, then `/bin/sh`); `KOMMAND0_SHELL` overrides.

## [0.2.1] - 2026-06-27

### Added

- **Jump to the next waiting workspace** — press `n` (or `N` for the previous) in
  the tree to jump to and open the next workspace flagged "needs you" (the
  magenta dot / "N waiting"), wrapping. Pairs with attention notifications: hear
  the bell, press `n`, land on the session that came back. Rebindable as
  `next-waiting` / `prev-waiting`.

## [0.2.0] - 2026-06-27

First minor release — a maturity marker that promotes the stabilized 0.1.x line.
No functional changes since 0.1.12; the dated sections below have the detail.
Highlights of the 0.1.x arc:

- **Parallel Claude sessions** in embedded PTYs, each a git-worktree workspace
  with persistent, resumable session tabs.
- **Cross-platform** — macOS (universal) and Linux x86_64 binaries, built and
  published by a one-button release workflow.
- **Three ways to install** — `curl | sh`, a Homebrew tap
  (`brew install cstuncsik/tap/kommand0`), and `cargo-binstall`.
- **Command palette** (`:`) — fuzzy-jump to any workspace, or run an action on
  it (open PR, clean up, archive, new session, jump to a session tab).
- **Attention notifications** — terminal bell or desktop notification when a
  backgrounded session goes quiet with unseen output.
- **Workspace from a branch** — adopt an existing local or remote branch (CLI
  `--branch` and the add-workspace modal) to review a teammate's PR with Claude.
- **Theming and rebindable keys**, **PR open** / **merged-workspace cleanup**
  via `gh`, and live **branch/diff status** computed off the render loop.
- **Hardened** — panic-safe terminal restore, atomic crash-proof state with a
  3-way merge against concurrent `kmd` writes, resize-proof input, and a full
  audit pass.

## [0.1.12] - 2026-06-27

### Added

- **Workspace from an existing branch** — check out an existing branch into the
  workspace's worktree instead of forking a fresh `kommand0/<name>` one. In the
  CLI: `kmd workspace create --repo <r> --branch <ref>`; in the TUI: the
  add-workspace modal (`w`) has an optional **Branch** field (`Tab` to switch
  fields). `<ref>` may be a local branch or a remote `origin/…` ref (a local
  tracking branch is created). Handy for reviewing a teammate's PR branch with
  Claude. The workspace name defaults to a path-safe form of the branch, and the
  adopted branch isn't `kommand0/`-prefixed, so `cleanup` won't delete it.

## [0.1.11] - 2026-06-27

### Fixed

- **Concurrent `kmd` changes aren't clobbered by the TUI** — before each save the
  TUI re-reads `state.json` and 3-way merges its in-memory state over it
  (relative to what it loaded), so a repo/workspace/session a `kmd` command added
  while the TUI was open survives the TUI's next save (and a TUI delete still
  sticks). CLI-added rows show up in the TUI on its next launch. (A CLI *in-place
  edit* to a row the TUI also holds is still overwritten — only adds/deletes are
  protected.)
- **Quitting with several sessions no longer freezes the UI** — embedded panes
  are torn down in one shared grace period (broadcast SIGHUP → wait once →
  SIGKILL stragglers) instead of a full ~250ms wait per pane.
- **Detail-pane buttons click reliably on narrow panes** — the detail text no
  longer wraps, so a clickable `[Open PR]` / `[Clean up]` button can't drift
  below its hit region.
- **Ids are unique across processes** — `generate_id` mixes in the process id, so
  the CLI and a running TUI can't mint the same id in the same millisecond.

## [0.1.10] - 2026-06-27

### Fixed

- **Mouse clicks select the right workspace once the tree scrolls** — a tree
  click ignored the list scroll offset, so on a long tree it selected a
  workspace several rows off (and disagreed with the icon click targets, which
  already accounted for the offset).
- **Selection no longer strands on a hint row after cleanup/delete** — those
  paths now re-seat the selection and re-sync the active session like the
  keyboard delete paths, instead of a raw clamp that could land on a
  non-selectable hint row.
- **Unsafe workspace names are rejected** — a name with a path separator,
  `.`/`..`, a leading dash, or that's empty is refused at creation instead of
  escaping the worktrees directory.
- **The `Ctrl+A` prefix no longer leaks across a mouse-leave** — clicking out of
  the embedded pane clears a half-typed prefix so the next keystroke isn't
  misread as a tab command.

## [0.1.9] - 2026-06-26

### Added

- **Command palette runs actions** — the `:` palette (previously jump-only) now
  also runs an action on the matched workspace: open a PR, clean up, archive /
  activate, start a new session, or jump straight to a specific session tab.
  Type a verb to narrow (`pr`, `clean`, `archive`, `tab 2`); Enter runs it.

## [0.1.8] - 2026-06-26

## [0.1.7] - 2026-06-26

## [0.1.6] - 2026-06-25

### Added

- **Easier install** — three new ways to get the prebuilt binaries without a
  manual tarball dance: an install script
  (`curl -fsSL https://github.com/cstuncsik/kommand0/releases/latest/download/install.sh | sh`)
  that downloads the right archive, verifies its checksum, and installs
  `kommand0` + `kmd`; a Homebrew tap (`brew install cstuncsik/tap/kommand0`),
  auto-updated on each release; and `cargo-binstall` metadata
  (`cargo binstall --git https://github.com/cstuncsik/kommand0 kommand0-tui kommand0-cli`).

## [0.1.5] - 2026-06-24

### Added

- **Attention notifications** — optionally ring the terminal bell or raise a
  desktop notification when a backgrounded session goes quiet with unseen output
  (the same "needs you" edge as the magenta tree dot). Off by default; opt in
  with `"notify": "bell" | "desktop" | "both"` in `config.json`. Fires once per
  edge (the attention latch means no repeats until you view the session and it
  comes back). Desktop uses `osascript` on macOS / `notify-send` on Linux.

## [0.1.4] - 2026-06-24

### Robustness

- **Resize-proof input** — terminal input is now read on a dedicated blocking
  thread feeding the event loop, instead of crossterm's async `EventStream`.
  This removes a class of input-wedge where a rapid burst of terminal resizes
  (SIGWINCH) could leave the async stream no longer delivering keystrokes. A new
  end-to-end test drives a realistic resize "drag" and asserts the app keeps
  rendering and still responds to input afterwards.

## [0.1.3] - 2026-06-23

### Robustness

- **Panic safety net** — a panic in the render/key/tick path now restores the
  terminal (raw mode + alt-screen) before printing, instead of stranding you on
  a scrambled screen.
- **Crash-proof state** — `state.json` is written atomically (a unique temp file
  is renamed over it), so a process crash mid-write can't leave it partially
  written; and a corrupt `state.json` no longer bricks the TUI — it's backed up
  (without clobbering an earlier backup) and reset to default with a warning,
  while the `kmd` CLI still aborts so the bad file stays recoverable.
- Workspace/session id generation no longer panics on a backwards system clock.
- **`kmd session stop` now actually stops the session** — `kmd session start`
  puts the spawned `claude` in its own process group, so `stop`'s group-kill
  reaches it (and its children) instead of missing a group that never existed.
  `session start` also honors `KOMMAND0_CLAUDE_BIN` now, matching the TUI.

## [0.1.2] - 2026-06-22

### Platforms

- **Linux support** — CI builds, lints, and runs the full test suite (including
  the PTY end-to-end tests) on Linux alongside macOS, and releases now publish a
  native `linux-x86_64` binary in addition to the macOS universal one. No
  functional source changes were needed; the code was already cross-platform.

## [0.1.1] - 2026-06-21

## [0.1.0] - 2026-06-21

First tagged release. kommand0 is a keyboard-first local orchestrator for
parallel Claude Code sessions: each workspace is a git worktree, and opening one
launches a real interactive `claude` in an embedded PTY pane. Ships two binaries
— `kommand0` (the TUI) and `kmd` (the CLI).

### Embedded sessions

- Embedded interactive `claude` per workspace via PTY passthrough (full fidelity:
  its own input box, slash commands, colours), composited into the right pane.
- **Session tabs** — multiple Claude sessions per workspace, shown as `1 2 3 … +`
  across the top of the pane; switch with `Ctrl+A [`/`]` or a click, open with
  `Ctrl+A c` or `[+]` (up to 9). Each tab persists its own session.
- **Tab titles** — name a tab with `Ctrl+A r`; titles persist and survive an
  auto-heal.
- **Session persistence** — each session resumes via `claude --resume` on reopen,
  even after quitting; a gone/cleared session **auto-heals** into a fresh one in
  place.
- **Mouse support** — clicks and scroll are forwarded to Claude when it requests
  mouse input; tree items are clickable.
- **Resize** — every live pane (all tabs, all workspaces) tracks the content
  area, so a terminal resize reaches background panes too.

### Surfacing

- **Activity indicator** — a workspace's tree row animates into a spinner while
  its Claude is producing output (debounced).
- **Attention indicator** — a magenta dot (and a "N waiting" status count) flags
  a workspace whose session produced output you haven't viewed and then went
  quiet; latches until you open that session.
- **Status bar** — mode, selection, live/active/waiting session counts, key hints.

### Git lifecycle

- **Branch/diff status** — per-workspace branch, ahead/behind, and dirty state
  (`↑2↓1*` in the tree, full detail in the detail pane), computed off the render
  loop.
- **Open a PR** — `p` / `[Open PR]` pushes the branch and opens a GitHub PR via
  `gh`; idempotent.
- **Clean up merged workspaces** — `c` / `[Clean up]` removes a merged worktree
  and deletes its branch, only when provably safe (PR merged, worktree clean,
  branch tip == the PR's last merged commit), behind a confirmation.

### Tree & navigation

- **Filter** — `/` live-filters the tree by name/branch (matched repos
  auto-expand; Up/Down walk matches; `Esc` clears).
- **Go-to-workspace palette** — `:` opens a fuzzy jump list over every workspace
  (across collapsed repos); Enter jumps to the match and opens it (clearing any
  active `/` filter so the target is reachable). Rebindable (`palette`).
- **Archive/activate** — `A` toggles a workspace's active state.
- Vim-style navigation (`j`/`k`, `h`/`l`, `gg`/`G`), help overlay (`?`).
- **First-run onboarding** — an empty tree shows a centered welcome pointing at
  the in-TUI `a` (add repo) key instead of a CLI command; a freshly added repo
  auto-expands and a workspace-less repo reads `(no workspaces — press w to add)`.

### CLI (`kmd`)

- `repo add/list/delete`, `workspace create/list/show/status/open-pr/cleanup/
  archive/activate/delete`, `session start/stop/list/clear`.

### Config

- Optional `config.json` (state dir or `KOMMAND0_CONFIG`): `claude_args`
  passthrough (e.g. `--model`), `claude_bin` override, `status_refresh_secs`. A
  present-but-invalid config degrades to defaults and is flagged in the tree
  border.
- **Keybindings** — `keybindings` rebinds tree-pane actions; the configured keys
  replace an action's defaults. Unknown actions / bad specs / reserved keys warn
  (not fatal); an action left with no keys shows `(unbound)` in `?`.
- **Theming** — `theme` selects a built-in chrome palette (`default` /
  `high-contrast`) and `theme_colors` overrides individual roles (`accent`,
  `attention`, …) with named/`#rrggbb`/indexed colors. The embedded `claude`
  pane keeps its own colours. Bad theme names / roles / colors warn, not fatal.

[Unreleased]: https://github.com/cstuncsik/kommand0/compare/v0.33.3...HEAD
[0.33.3]: https://github.com/cstuncsik/kommand0/compare/v0.33.2...v0.33.3
[0.33.2]: https://github.com/cstuncsik/kommand0/compare/v0.33.1...v0.33.2
[0.33.1]: https://github.com/cstuncsik/kommand0/compare/v0.33.0...v0.33.1
[0.33.0]: https://github.com/cstuncsik/kommand0/compare/v0.32.2...v0.33.0
[0.32.2]: https://github.com/cstuncsik/kommand0/compare/v0.32.1...v0.32.2
[0.32.1]: https://github.com/cstuncsik/kommand0/compare/v0.32.0...v0.32.1
[0.32.0]: https://github.com/cstuncsik/kommand0/compare/v0.31.0...v0.32.0
[0.31.0]: https://github.com/cstuncsik/kommand0/compare/v0.30.1...v0.31.0
[0.30.1]: https://github.com/cstuncsik/kommand0/compare/v0.30.0...v0.30.1
[0.30.0]: https://github.com/cstuncsik/kommand0/compare/v0.29.1...v0.30.0
[0.29.1]: https://github.com/cstuncsik/kommand0/compare/v0.29.0...v0.29.1
[0.29.0]: https://github.com/cstuncsik/kommand0/compare/v0.28.0...v0.29.0
[0.28.0]: https://github.com/cstuncsik/kommand0/compare/v0.27.3...v0.28.0
[0.27.3]: https://github.com/cstuncsik/kommand0/compare/v0.27.2...v0.27.3
[0.27.2]: https://github.com/cstuncsik/kommand0/compare/v0.27.1...v0.27.2
[0.27.1]: https://github.com/cstuncsik/kommand0/compare/v0.27.0...v0.27.1
[0.27.0]: https://github.com/cstuncsik/kommand0/compare/v0.26.1...v0.27.0
[0.26.1]: https://github.com/cstuncsik/kommand0/compare/v0.26.0...v0.26.1
[0.26.0]: https://github.com/cstuncsik/kommand0/compare/v0.25.4...v0.26.0
[0.25.4]: https://github.com/cstuncsik/kommand0/compare/v0.25.3...v0.25.4
[0.25.3]: https://github.com/cstuncsik/kommand0/compare/v0.25.2...v0.25.3
[0.25.2]: https://github.com/cstuncsik/kommand0/compare/v0.25.1...v0.25.2
[0.25.1]: https://github.com/cstuncsik/kommand0/compare/v0.25.0...v0.25.1
[0.25.0]: https://github.com/cstuncsik/kommand0/compare/v0.24.1...v0.25.0
[0.24.1]: https://github.com/cstuncsik/kommand0/compare/v0.24.0...v0.24.1
[0.24.0]: https://github.com/cstuncsik/kommand0/compare/v0.23.1...v0.24.0
[0.23.1]: https://github.com/cstuncsik/kommand0/compare/v0.23.0...v0.23.1
[0.23.0]: https://github.com/cstuncsik/kommand0/compare/v0.22.0...v0.23.0
[0.22.0]: https://github.com/cstuncsik/kommand0/compare/v0.21.0...v0.22.0
[0.21.0]: https://github.com/cstuncsik/kommand0/compare/v0.20.0...v0.21.0
[0.20.0]: https://github.com/cstuncsik/kommand0/compare/v0.19.1...v0.20.0
[0.19.1]: https://github.com/cstuncsik/kommand0/compare/v0.19.0...v0.19.1
[0.19.0]: https://github.com/cstuncsik/kommand0/compare/v0.18.2...v0.19.0
[0.18.2]: https://github.com/cstuncsik/kommand0/compare/v0.18.1...v0.18.2
[0.18.1]: https://github.com/cstuncsik/kommand0/compare/v0.18.0...v0.18.1
[0.18.0]: https://github.com/cstuncsik/kommand0/compare/v0.17.2...v0.18.0
[0.17.2]: https://github.com/cstuncsik/kommand0/compare/v0.17.1...v0.17.2
[0.17.1]: https://github.com/cstuncsik/kommand0/compare/v0.17.0...v0.17.1
[0.17.0]: https://github.com/cstuncsik/kommand0/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/cstuncsik/kommand0/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/cstuncsik/kommand0/compare/v0.14.1...v0.15.0
[0.14.1]: https://github.com/cstuncsik/kommand0/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/cstuncsik/kommand0/compare/v0.13.1...v0.14.0
[0.13.1]: https://github.com/cstuncsik/kommand0/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/cstuncsik/kommand0/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/cstuncsik/kommand0/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/cstuncsik/kommand0/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/cstuncsik/kommand0/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/cstuncsik/kommand0/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/cstuncsik/kommand0/compare/v0.7.1...v0.8.0
[0.7.1]: https://github.com/cstuncsik/kommand0/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/cstuncsik/kommand0/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/cstuncsik/kommand0/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/cstuncsik/kommand0/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/cstuncsik/kommand0/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/cstuncsik/kommand0/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/cstuncsik/kommand0/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/cstuncsik/kommand0/compare/v0.2.3...v0.3.0
[0.2.3]: https://github.com/cstuncsik/kommand0/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/cstuncsik/kommand0/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/cstuncsik/kommand0/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/cstuncsik/kommand0/compare/v0.1.12...v0.2.0
[0.1.12]: https://github.com/cstuncsik/kommand0/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/cstuncsik/kommand0/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/cstuncsik/kommand0/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/cstuncsik/kommand0/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/cstuncsik/kommand0/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/cstuncsik/kommand0/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/cstuncsik/kommand0/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/cstuncsik/kommand0/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/cstuncsik/kommand0/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/cstuncsik/kommand0/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/cstuncsik/kommand0/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/cstuncsik/kommand0/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/cstuncsik/kommand0/releases/tag/v0.1.0
