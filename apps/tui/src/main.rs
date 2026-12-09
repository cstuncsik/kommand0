mod buttons;
mod diff;
mod help;
mod keymap;
mod modal;
mod mouse;
mod notify;
mod palette;
// PTY-passthrough embedded `claude` pane — the app's only session view. The
// module exposes a small terminal API (resize/blit/send/…); a few accessors are
// kept for tests and future wiring, hence the module-level allow.
#[allow(dead_code)]
mod pane;
mod render;
mod settings;
mod theme;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyEvent, KeyEventKind};
use kommand0_core::{
    AppState, Cleaned, Config, DEFAULT_PROFILE, LeftWorktree, RepoCleanupItem, RepoEntry,
    SessionStatus, Workspace,
};
use ratatui::{
    DefaultTerminal,
    crossterm::event::{Event, KeyCode, KeyModifiers, MouseEvent, MouseEventKind},
};

/// Height of the session tab strip at the top of the right pane.
const TAB_BAR_HEIGHT: u16 = 1;

/// Maximum session tabs per workspace (keeps single-digit `1`–`9` shortcuts and
/// single-column tab labels).
pub(crate) const MAX_SESSION_TABS: usize = 9;

/// How often git status is checked (off the render loop) for a workspace you
/// work in: one of its sessions was busy or typed into since the last check.
/// The default for `status_refresh_secs`.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// How often the selected workspace's git status is checked.
const SELECTED_STATUS_EVERY: Duration = Duration::from_secs(10);

/// The longest any worktree goes without a git-status check.
const IDLE_STATUS_EVERY: Duration = Duration::from_secs(300);

/// Background checks per pass, so the startup and 5-minute sweeps over many
/// worktrees spread across passes instead of becoming one long one.
const STATUS_BACKGROUND_PER_PASS: usize = 4;

/// `Some(0)` urgent, `Some(1)` background, `None` not due. `age`: since the
/// last check, `None` = never (or an explicit refresh dropped the stamp).
fn status_due(
    age: Option<Duration>,
    interval: Duration,
    active: bool,
    selected: bool,
) -> Option<u8> {
    let past = |d: Duration| age.is_none_or(|a| a >= d);
    if (active && past(interval)) || (selected && past(SELECTED_STATUS_EVERY)) {
        Some(0)
    } else if past(IDLE_STATUS_EVERY) {
        Some(1)
    } else {
        None
    }
}

/// How often the periodic PR/CI-status refresh runs (off the render loop). A `gh
/// pr list` per repo is a network call, so it runs far less often than the local
/// git status.
const PR_STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// How long quitting waits for a workspace create still making its worktree
/// (about 10 s on a big repo such as n8n) before abandoning it.
const CREATE_QUIT_WAIT: Duration = Duration::from_secs(15);

/// Carries a background worker's result to the event loop, sending on drop
/// so the loop always gets a message (and clears the matching `*_inflight`
/// flag) even if the worker thread panics before finishing. Shared by the
/// status/PR refreshes, cleanup, the issue resolve, the review diff, the
/// workspace create and delete, and profile delete.
struct SendOnDrop<T> {
    tx: tokio::sync::mpsc::UnboundedSender<T>,
    payload: Option<T>,
}

impl<T> Drop for SendOnDrop<T> {
    fn drop(&mut self) {
        if let Some(p) = self.payload.take() {
            let _ = self.tx.send(p);
        }
    }
}

/// What the profile-delete worker sends back: the profile NAME (read well
/// after the palette interaction, so the notice can say which profile) and
/// core's result, stringly on the error side (it crosses a thread).
type ProfileDeleteMsg =
    (String, Result<(kommand0_core::ProfileDeleteSummary, Vec<String>), String>);

/// What a git-status pass sends back: each checked row's status, `None` when
/// git couldn't read it.
type StatusMsg = Vec<(String, Option<kommand0_core::BranchStatus>)>;

/// What the review-diff worker sends back: the request it answers (see
/// `App::diff_seq`) and the files, `None` when git couldn't compute a diff.
type DiffMsg = (u64, Option<Vec<kommand0_core::FileDiff>>);

/// What a delete targets: one workspace row, or a repo with all its rows.
#[derive(Debug, Clone, PartialEq)]
enum Deleted {
    Workspace(String),
    Repo(String),
}

/// How a delete's worktree removal ended: everything gone, gone except what
/// a removal kept or left on disk, or unknown (the worker died first).
#[derive(Debug, PartialEq)]
enum DeleteOutcome {
    Done,
    Notes(Vec<LeftWorktree>),
    Interrupted,
}

/// What the delete worker sends back.
type DeleteMsg = (Deleted, DeleteOutcome);

/// One notice line for a worktree a delete left on disk. Only a failed
/// removal asks for a hand delete: a kept dir is, or may be, another
/// workspace's.
fn left_worktree_note(left: &LeftWorktree) -> String {
    use LeftWorktree::*;
    match left {
        Alias { path, owner } => format!("kept {path}: it is {owner}'s worktree"),
        Unverified { path } => {
            format!("kept {path}: couldn't check whether another workspace uses it")
        }
        Failed { path } => format!("couldn't remove {path}; delete it by hand"),
    }
}

/// A scan, routed against the repo's workspaces: the plan, core's notes (a
/// failed refresh of the default branch, squash detection off) and the base
/// the plain deletes are checked against.
#[derive(Debug)]
struct RepoScan {
    items: Vec<RepoCleanupItem>,
    notes: Vec<String>,
    base: kommand0_core::Base,
}

/// Repo-cleanup worker -> event loop: the scan, or the delete phase's
/// per-branch results plus the count of plan rows skipped as stale at confirm
/// time (one result line per repo, so the delete phase appends rather than
/// overwrites). Both carry the repo id. `Scanned(_, Err)` also carries a
/// delete-phase failure that produced no per-branch results (the config read,
/// or the default branch rewound since the scan).
#[derive(Debug)]
enum RepoCleanupMsg {
    Scanned(String, Result<RepoScan, String>),
    Deleted(String, kommand0_core::BranchResults, usize),
}

/// `(to delete, via workspace cleanup, skipped)` for a repo cleanup plan.
fn repo_cleanup_counts(items: &[RepoCleanupItem]) -> (usize, usize, usize) {
    items.iter().fold((0, 0, 0), |(d, w, s), item| match item {
        RepoCleanupItem::Delete { .. } => (d + 1, w, s),
        RepoCleanupItem::Workspace { .. } => (d, w + 1, s),
        RepoCleanupItem::Skip { .. } => (d, w, s + 1),
    })
}

/// What the issue-resolve worker sends back: the request id (the newest one
/// wins) and the branch GitHub links to the issue.
type IssueMsg = (u64, Result<kommand0_core::IssueBranch, String>);

/// Shown while a `p` press asks gh for the PR.
const PR_LOOKUP_NOTICE: &str = "Looking up the PR…";

/// What the create worker sends back: the workspace it made, with the hook's
/// last line when its post-checkout hook failed, or why not.
type CreateMsg = Result<(Workspace, Option<String>), String>;

/// The one workspace create running; cleared only by its reply, which
/// SendOnDrop guarantees even on a panic. No expiry: a hung create blocks
/// further creates, issue resolves, and deletes in its repo until restart.
struct Creating {
    /// What was typed, restored with the error while the modal still waits.
    repo_id: String,
    repo_name: String,
    input: String,
    branch: String,
    /// Shown once the workspace lands, modal or not (the issue flow's record
    /// of a remote write).
    notice: Option<String>,
}

/// The `(message, is_error)` notice for a finished profile delete: clean,
/// with warnings (their full texts go to the log), or failed. Each names the
/// profile. Pure, so the three wordings are unit-testable.
fn profile_delete_notice(
    name: &str,
    result: &Result<(kommand0_core::ProfileDeleteSummary, Vec<String>), String>,
) -> (String, bool) {
    match result {
        Ok((s, warnings)) if warnings.is_empty() => (
            format!(
                "Deleted profile '{name}' ({} workspace(s), {} worktree(s) removed, {} session(s))",
                s.workspaces, s.worktrees_removed, s.sessions
            ),
            false,
        ),
        Ok((s, warnings)) => (
            format!(
                "Deleted profile '{name}' with {} warning(s), see kommand0.log ({} worktree(s) removed)",
                warnings.len(),
                s.worktrees_removed
            ),
            false,
        ),
        Err(e) => (format!("Couldn't delete profile '{name}': {e}"), true),
    }
}

/// Map a delete preview onto the confirm modal's target. Pure: a silently
/// swapped pair of counts here would ship wrong confirm numbers.
fn profile_delete_target(
    name: String,
    s: kommand0_core::ProfileDeleteSummary,
) -> modal::DeleteTarget {
    modal::DeleteTarget::Profile {
        name,
        workspaces: s.workspaces,
        worktrees: s.worktrees_removed,
        sessions: s.sessions,
    }
}

/// Palette candidates for deleting profiles: one per name in `profiles`,
/// EXCLUDING the TUI's own (`own`), so self-delete is structurally
/// unreachable here (core's own-profile guard is the backstop). Pure, so
/// it's testable while the ambient `list_profiles()` is empty under the
/// unit harness's `KOMMAND0_STATE_DIR`.
/// Palette entries for the two orderings, one per mode per level. Verb-tagged
/// so typing "sort" (or "order") narrows to exactly these.
fn sort_candidates() -> Vec<palette::Candidate> {
    use kommand0_core::SortMode;
    use palette::{Candidate, PaletteAction};
    const MODES: &[SortMode] = &[
        SortMode::Manual,
        SortMode::NameAsc,
        SortMode::NameDesc,
        SortMode::AddedAsc,
        SortMode::AddedDesc,
    ];
    let mut out = Vec::with_capacity(MODES.len() * 2);
    for workspaces in [false, true] {
        let level = if workspaces { "workspaces" } else { "repos" };
        for &mode in MODES {
            out.push(Candidate {
                label: format!("Sort {level} by {}", mode.label()),
                detail: "order".to_string(),
                match_text: format!("sort order {level} {}", mode.label()),
                action: PaletteAction::SetSort { workspaces, mode },
            });
        }
    }
    out
}

fn profile_delete_candidates(profiles: &[String], own: &str) -> Vec<palette::Candidate> {
    profiles
        .iter()
        .filter(|name| name.as_str() != own)
        .map(|name| palette::Candidate {
            label: format!("Delete profile: {name}"),
            detail: "profile".into(),
            match_text: format!("delete profile {name}"),
            action: palette::PaletteAction::DeleteProfile { name: name.clone() },
        })
        .collect()
}

/// Claude's message when a `--resume <id>` target no longer exists. Interactive
/// `claude` prints this and STAYS ALIVE (it does not exit), so resume failure
/// must be detected from the pane's output, not just from a fast non-zero exit.
const RESUME_MISS_MARKER: &str = "No conversation found with session ID";

/// Shown when a resume fails so the user knows reopening starts fresh.
const RESUME_FAIL_MSG: &str =
    "Couldn't resume the previous session (it may have been cleared): reopen to start fresh.";

/// A resumed tab still showing the resume-miss marker within this window of spawn
/// is a genuine miss (claude prints it at startup). After the window we stop
/// scanning so a live session's own output can't false-positive.
const RESUME_CHECK_WINDOW: Duration = Duration::from_secs(8);

/// The miss scan serializes each resumed pane's full grid under the parser
/// mutex its reader thread holds during replay, so running it every 50ms tick
/// stalled the UI thread during multi-resume storms (4 resumes = 80 full-grid
/// serializations/s). Healing a miss is not latency-sensitive; scan at most
/// this often within [`RESUME_CHECK_WINDOW`].
const RESUME_MISS_SCAN_EVERY: Duration = Duration::from_millis(500);

/// How long the reap keeps deferring an exited capture-kind (codex/opencode)
/// tab whose PTY reader thread hasn't drained yet. The exit hint lives in the
/// child's final output chunk, so the grid can only be scanned once the reader
/// hit EOF; the grace bounds a pathological never-finishing reader so a dead
/// tab can't linger forever (its capture then just misses = reopen fresh).
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// One shared grace for the teardown capture's reader drain (never per pane):
/// a teardown with capture-kind tabs SIGTERMs them and waits at most this long
/// for every reader to hit EOF before scanning the grids (see
/// [`App::capture_panes_on_teardown`]). A SIGTERM-ignoring child just
/// forfeits its scan at the deadline; a teardown with no capture-kind tabs
/// pays nothing.
const TEARDOWN_CAPTURE_GRACE: Duration = Duration::from_millis(1500);

/// The codex early-capture poller's budget: this many store polls, this far
/// apart (~15s total). Codex writes its rollout within a couple of seconds of
/// a normal start; the slack covers a slow disk or a trust prompt answered
/// promptly. A miss (e.g. the prompt answered later) degrades to fresh-open.
const CODEX_EARLY_CAPTURE_POLLS: u32 = 30;
const CODEX_EARLY_CAPTURE_POLL_EVERY: Duration = Duration::from_millis(500);

/// Decide the spawn args for a tab of `kind`, given the persisted entry to
/// reopen (`prior_id`, kind-prefixed) or `None` for a brand-new tab.
///
/// Returns `(args, minted)`: `minted` is the freshly-minted prefixed entry to
/// persist on a successful spawn (`None` when a reopen keeps its prior entry).
/// A prior entry whose bare part is a valid resume target resumes it (see
/// [`TabKind::resume_args`], which also guards the argv against a hand-edited
/// entry smuggling flags). Otherwise claude/gemini/pi fall through to a fresh
/// mint (converging junk entries), while the non-resumable kinds spawn bare
/// and keep the entry as an opaque key: a capture-kind entry off the resume
/// path never reaches an argv, so junk sentinels are harmless.
///
/// Known edge: if the very first launch is abandoned before any turn, the id is
/// still persisted but no conversation exists on disk. Reopening then runs the
/// kind's resume argv, which the tool rejects and exits non-zero, caught by
/// [`resume_failed`], which forgets the id so the next open starts fresh. So
/// the worst case self-heals in one reopen. (Pi's resume argv creates the
/// missing session instead, so a pi tab never hits this.)
fn session_args(kind: TabKind, prior_id: Option<&str>) -> (Vec<String>, Option<String>) {
    if let Some(id) = prior_id {
        let bare = id.strip_prefix(kind.id_prefix()).unwrap_or(id);
        if let Some(args) = kind.resume_args(bare) {
            return (args, None);
        }
    }
    if !kind.resumable() {
        // Fresh every open; a brand-new tab mints its persisted sentinel here
        // (the capture kinds' sentinels carry `tab-`, see TabKind::sentinel_prefix).
        return (
            Vec::new(),
            prior_id
                .is_none()
                .then(|| AppState::new_prefixed_session_id(kind.sentinel_prefix())),
        );
    }
    // Mint bare-first: the persisted entry is the prefix + this exact uuid,
    // so the argv can't disagree with it (no fallible re-strip).
    let bare = AppState::new_prefixed_session_id("");
    let id = format!("{}{bare}", kind.id_prefix());
    (vec!["--session-id".to_string(), bare], Some(id))
}

/// Resolve the binary for a tab kind: the kind's `KOMMAND0_*` env override
/// (used by tests and ad-hoc overrides; read by the caller, kept a parameter
/// here for testability) wins, then the config's override, then the default.
/// Shell falls back to `$SHELL` then `/bin/sh`; every other kind defaults to
/// its tool name.
fn pick_bin(kind: TabKind, env_bin: Option<String>, config_bin: Option<&str>) -> String {
    let picked = env_bin
        .filter(|s| !s.is_empty())
        .or_else(|| config_bin.filter(|s| !s.is_empty()).map(str::to_string));
    match kind {
        TabKind::Shell => picked
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "/bin/sh".to_string()),
        _ => picked.unwrap_or_else(|| kind.label().to_string()),
    }
}

/// Whether an exited embedded pane looks like a failed `--resume` (the session
/// was purged): it was resumed, died within the window, and exited with
/// a non-zero code (a clean `/exit` is code 0 and must not trip this).
fn resume_failed(spawned: Instant, was_resume: bool, now: Instant, exit_code: Option<i32>) -> bool {
    const RESUME_FAIL_WINDOW: Duration = Duration::from_millis(2000);
    was_resume
        && now.saturating_duration_since(spawned) < RESUME_FAIL_WINDOW
        && !matches!(exit_code, Some(0) | None)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Focus {
    Tree,
    /// An embedded interactive `claude` pane (PTY passthrough) owns the keyboard.
    Embedded,
}

/// The rect the active session's pane occupies inside the right pane: the
/// border-excluded area, minus the session tab strip at the top. The single
/// source of truth for the pane geometry (spawn size, blit, mouse translation).
fn pane_content_rect(right_pane_area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    let inner = right_pane_area.inner(ratatui::layout::Margin::new(1, 1));
    // A tiny pane can't reserve more rows for the tab strip than it has.
    let tab_h = TAB_BAR_HEIGHT.min(inner.height);
    ratatui::layout::Rect {
        x: inner.x,
        y: inner.y + tab_h,
        width: inner.width,
        height: inner.height - tab_h,
    }
}

/// Whether a workspace matches a (lowercased) tree-filter query by its name or
/// its branch.
fn ws_matches_query(w: &Workspace, q: &str) -> bool {
    w.name.to_lowercase().contains(q)
        || w
            .branch_name
            .as_deref()
            .is_some_and(|b| b.to_lowercase().contains(q))
}

/// Translate an absolute terminal mouse position into the active pane's
/// coordinate space. Returns `None` when the position is outside the pane's
/// content area (border, tab strip, or tree), so those clicks aren't forwarded.
fn translate_mouse(
    right_pane_area: ratatui::layout::Rect,
    col: u16,
    row: u16,
) -> Option<(u16, u16)> {
    let inner = pane_content_rect(right_pane_area);
    if col < inner.x || col >= inner.x + inner.width || row < inner.y || row >= inner.y + inner.height
    {
        return None;
    }
    Some((col - inner.x, row - inner.y))
}

#[derive(Clone)]
pub(crate) enum TreeNode {
    Repo {
        id: String,
        name: String,
    },
    Workspace {
        ws: Workspace,
        repo_name: String,
    },
    Hint {
        text: String,
    },
}

/// A tree row's stable identity (the repo or workspace id), used to keep the
/// cursor on the same item across a rebuild that reorders rows. `None` for a
/// hint row, which has no identity and is never selected.
fn node_key(node: &TreeNode) -> Option<&str> {
    match node {
        TreeNode::Repo { id, .. } => Some(id),
        TreeNode::Workspace { ws, .. } => Some(&ws.id),
        TreeNode::Hint { .. } => None,
    }
}

/// A visible row of the two-pane diff dialog's left file tree (flattened from the
/// per-file paths, respecting collapsed folders — see `rebuild_diff_rows`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DiffRow {
    Folder { path: String, name: String, depth: u16 },
    File { file_idx: usize, name: String, depth: u16 },
}

/// Which pane of the diff dialog has keyboard focus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DiffFocus {
    Files,
    Diff,
}

/// What a session tab runs. Every kind persists an entry across restarts:
/// claude, gemini and pi pre-assign a uuid and reopen with it (`--resume`;
/// pi's `--session-id`), so the conversation continues; codex and opencode
/// capture the session id their CLI prints when a session closes (teardown
/// SIGTERMs them at quit/detach to coax that hint out, see
/// [`App::capture_panes_on_teardown`]), and codex ids are additionally
/// captured from its session store right after a fresh spawn (see
/// [`App::request_codex_early_capture`]); captured ids resume on
/// reopen, anything uncaptured respawns fresh. A shell's process, unlike a
/// conversation, can't be resumed. All kind-specific knobs live in the
/// accessors below, one match arm each, so adding a kind is a
/// compile-guided fill-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabKind {
    Claude,
    Shell,
    Codex,
    Gemini,
    Opencode,
    Pi,
}

impl TabKind {
    /// Lowercase tool name; doubles as the default binary for non-shell kinds.
    fn label(self) -> &'static str {
        match self {
            TabKind::Claude => "claude",
            TabKind::Shell => "shell",
            TabKind::Codex => "codex",
            TabKind::Gemini => "gemini",
            TabKind::Opencode => "opencode",
            TabKind::Pi => "pi",
        }
    }

    /// Prefix of this kind's persisted entries; claude's is empty (a bare
    /// uuid: legacy entries predate the prefixes). UUIDs contain no ':', so
    /// prefixed sentinels can never collide with claude ids.
    fn id_prefix(self) -> &'static str {
        match self {
            TabKind::Claude => "",
            TabKind::Shell => "shell:",
            TabKind::Codex => "codex:",
            TabKind::Gemini => "gemini:",
            TabKind::Opencode => "opencode:",
            TabKind::Pi => "pi:",
        }
    }

    /// Prefix of a brand-new tab's minted entry. The capture kinds (codex,
    /// opencode) add `tab-` after their [`Self::id_prefix`] so a kommand0
    /// mint can never look like a tool-minted resume target (the `tab-…`
    /// bare part fails [`Self::resume_args`]); the rest mint their
    /// id_prefix unchanged.
    fn sentinel_prefix(self) -> &'static str {
        match self {
            TabKind::Claude => "",
            TabKind::Shell => "shell:",
            TabKind::Codex => "codex:tab-",
            TabKind::Gemini => "gemini:",
            TabKind::Opencode => "opencode:tab-",
            TabKind::Pi => "pi:",
        }
    }

    /// Whether the kind pre-assigns a session id at spawn: a reopen always
    /// resumes and an exited tab always keeps its entry (claude/gemini/pi).
    /// The capture kinds (codex/opencode) resume only ids captured from
    /// their exit hint; shell never resumes.
    fn resumable(self) -> bool {
        match self {
            TabKind::Claude | TabKind::Gemini | TabKind::Pi => true,
            TabKind::Shell | TabKind::Codex | TabKind::Opencode => false,
        }
    }

    /// The argv that resumes `bare` (a persisted entry with its kind prefix
    /// stripped), or `None` when it isn't a valid resume target for this
    /// kind. Validity doubles as the flag-smuggling guard: only tokens this
    /// accepts ever reach an argv (or get persisted by
    /// [`Self::capture_exit_hint`]), so a hand-edited entry can't inject
    /// flags (no leading dash or whitespace can pass). Shell never resumes.
    fn resume_args(self, bare: &str) -> Option<Vec<String>> {
        match self {
            TabKind::Claude | TabKind::Gemini => AppState::is_valid_session_uuid(bare)
                .then(|| vec!["--resume".to_string(), bare.to_string()]),
            // Positional subcommand; the config passthrough args appended
            // after it still parse (`codex resume <uuid> [OPTIONS]`).
            TabKind::Codex => AppState::is_valid_session_uuid(bare)
                .then(|| vec!["resume".to_string(), bare.to_string()]),
            // Opencode's own id shape: `ses_` + an ascii-alphanumeric tail.
            // The 64-char cap is a sanity bound against pathological grid
            // captures; observed real ids are ~30 chars.
            TabKind::Opencode => {
                let tail = bare.strip_prefix("ses_")?;
                (!tail.is_empty()
                    && bare.len() <= 64
                    && tail.chars().all(|c| c.is_ascii_alphanumeric()))
                .then(|| vec!["-s".to_string(), bare.to_string()])
            }
            // Pi's `--resume` is an interactive picker; `--session-id` opens
            // the exact project session, creating it when missing.
            TabKind::Pi => AppState::is_valid_session_uuid(bare)
                .then(|| vec!["--session-id".to_string(), bare.to_string()]),
            TabKind::Shell => None,
        }
    }

    /// The env var overriding this kind's binary (tests, ad-hoc overrides).
    fn bin_env(self) -> &'static str {
        match self {
            TabKind::Claude => "KOMMAND0_CLAUDE_BIN",
            TabKind::Shell => "KOMMAND0_SHELL",
            TabKind::Codex => "KOMMAND0_CODEX_BIN",
            TabKind::Gemini => "KOMMAND0_GEMINI_BIN",
            TabKind::Opencode => "KOMMAND0_OPENCODE_BIN",
            TabKind::Pi => "KOMMAND0_PI_BIN",
        }
    }

    /// The configured binary override for this kind.
    fn config_bin(self, cfg: &Config) -> Option<&str> {
        match self {
            TabKind::Claude => cfg.claude_bin.as_deref(),
            TabKind::Shell => cfg.shell.as_deref(),
            TabKind::Codex => cfg.codex_bin.as_deref(),
            TabKind::Gemini => cfg.gemini_bin.as_deref(),
            TabKind::Opencode => cfg.opencode_bin.as_deref(),
            TabKind::Pi => cfg.pi_bin.as_deref(),
        }
    }

    /// The configured passthrough args appended to every spawn of this kind.
    fn config_args(self, cfg: &Config) -> &[String] {
        match self {
            TabKind::Claude => &cfg.claude_args,
            TabKind::Shell => &[],
            TabKind::Codex => &cfg.codex_args,
            TabKind::Gemini => &cfg.gemini_args,
            TabKind::Opencode => &cfg.opencode_args,
            TabKind::Pi => &cfg.pi_args,
        }
    }

    /// One-char tab-strip suffix marking the kind; claude is unmarked. All
    /// width-1 under unicode-width (the strip's hit-region math depends on it).
    fn marker(self) -> &'static str {
        match self {
            TabKind::Claude => "",
            TabKind::Shell => "$",
            TabKind::Codex => ">",
            TabKind::Gemini => "✦",
            TabKind::Opencode => "○",
            TabKind::Pi => "π",
        }
    }

    /// Whether this kind's CLI prints a resumable session id when a session
    /// closes (a [`Self::capture_exit_hint`] scan can succeed). The reap
    /// defers these kinds' exited tabs until their PTY reader has drained
    /// (see [`App::reap_embedded`]): the hint lives in the final chunk.
    fn captures_exit_hint(self) -> bool {
        match self {
            TabKind::Codex | TabKind::Opencode => true,
            TabKind::Claude | TabKind::Shell | TabKind::Gemini | TabKind::Pi => false,
        }
    }

    /// Scan a dead pane's final grid for the session id the tool prints
    /// when a session closes (`codex resume <uuid>` / `opencode -s
    /// ses_<id>`); non-capture kinds never scan. Right-to-left iteration
    /// plus the [`Self::resume_args`] validity check means the LAST valid
    /// mention wins (the close-time hint), so junk lines and invalid
    /// trailing mentions are skipped. `split(char::is_whitespace)`, NOT
    /// `split_whitespace()`: the latter skips leading whitespace, so an
    /// anchor at a line end would grab the next line's first word instead
    /// of yielding the empty token. Returns the prefixed entry to persist.
    fn capture_exit_hint(self, screen: &str) -> Option<String> {
        let (anchor, in_charset): (&str, fn(char) -> bool) = match self {
            TabKind::Codex => ("codex resume ", |c| c.is_ascii_hexdigit() || c == '-'),
            TabKind::Opencode => ("opencode -s ", |c| c.is_ascii_alphanumeric() || c == '_'),
            _ => return None,
        };
        screen.rmatch_indices(anchor).find_map(|(i, _)| {
            let token = screen[i + anchor.len()..].split(char::is_whitespace).next()?;
            // Trim styling glued to the token (a backtick-wrapped hint, a
            // trailing period) before validating.
            let token = token.trim_end_matches(|c| !in_charset(c));
            self.resume_args(token)
                .is_some()
                .then(|| format!("{}{token}", self.id_prefix()))
        })
    }

    /// Classify a persisted entry by its prefix; a bare uuid (or any unknown
    /// form) is claude's: legacy tolerance, and unknown junk fails fast into
    /// the existing forget/heal nets.
    fn from_session_id(id: &str) -> Self {
        [TabKind::Shell, TabKind::Codex, TabKind::Gemini, TabKind::Opencode, TabKind::Pi]
            .into_iter()
            .find(|k| id.starts_with(k.id_prefix()))
            .unwrap_or(TabKind::Claude)
    }
}

/// One session tab within a workspace: a live PTY pane plus the metadata
/// to persist/resume it and to detect a failed resume.
pub(crate) struct SessionTab {
    /// The persisted embedded-session entry: a bare uuid for a claude tab,
    /// else a kind-prefixed sentinel (`shell:<uuid>`, `codex:tab-<uuid>`, …)
    /// or a captured tool id (`codex:<uuid>`, `opencode:ses_…`), the stable
    /// key for activity tracking either way.
    pub(crate) id: String,
    pub(crate) pane: pane::Pane,
    was_resume: bool,
    spawned: Instant,
    /// The store-scan cutoff stamped just before this pane spawned, kept on
    /// fresh codex tabs (the ones whose early-capture poller was armed) so
    /// the quit-time sweep can re-run the store match once for a tab still
    /// on its `tab-` sentinel (see [`App::sweep_codex_captures`]). `None`
    /// for every other kind and for resumed codex tabs.
    capture_since: Option<SystemTime>,
    /// When the reap first observed the child exited; bounds the capture
    /// kinds' drain-defer (see [`App::reap_embedded`] and
    /// [`EXIT_DRAIN_GRACE`]). Runtime-only, never persisted.
    exit_seen: Option<Instant>,
    pub(crate) kind: TabKind,
}

/// A workspace's open session tabs (tab order = creation order) and the active
/// tab. Kept in `App.embedded` only while non-empty.
#[derive(Default)]
pub(crate) struct WorkspaceSessions {
    pub(crate) tabs: Vec<SessionTab>,
    pub(crate) active: usize,
    /// The previously active tab's id — `Ctrl+A l` (tmux prefix-l) jumps back
    /// to it. By id, not index: indices shift on close, and a closed tab's id
    /// simply stops resolving, so the chord degrades to a no-op.
    last_active: Option<String>,
}

impl WorkspaceSessions {
    pub(crate) fn active_pane_mut(&mut self) -> Option<&mut pane::Pane> {
        self.tabs.get_mut(self.active).map(|t| &mut t.pane)
    }
    pub(crate) fn active_tab(&self) -> Option<&SessionTab> {
        self.tabs.get(self.active)
    }
    /// Every deliberate tab switch routes through here so the tab we left is
    /// remembered for `Ctrl+A l`. (The reap path assigns `active` directly:
    /// re-clamping onto the same logical tab is not a switch.)
    fn switch_to(&mut self, idx: usize) {
        if idx != self.active
            && let Some(prev) = self.tabs.get(self.active)
        {
            self.last_active = Some(prev.id.clone());
        }
        self.active = idx;
    }
    /// Switch to the previously active tab; silently a no-op when there is
    /// none (fresh pane) or it no longer exists (closed).
    fn select_last_active(&mut self) {
        if let Some(id) = self.last_active.clone()
            && let Some(idx) = self.tabs.iter().position(|t| t.id == id)
        {
            self.switch_to(idx); // records the outgoing tab: A <-> B toggles
        }
    }
    fn push(&mut self, tab: SessionTab) {
        self.tabs.push(tab);
        self.switch_to(self.tabs.len() - 1);
    }
    fn next(&mut self) {
        if !self.tabs.is_empty() {
            self.switch_to((self.active + 1) % self.tabs.len());
        }
    }
    fn prev(&mut self) {
        if !self.tabs.is_empty() {
            self.switch_to((self.active + self.tabs.len() - 1) % self.tabs.len());
        }
    }
    fn select(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.switch_to(idx);
        }
    }
    /// Remove the tab at `idx` (order-preserving), re-clamping `active`, and
    /// hand it back for the caller to kill (and to remove an emptied entry).
    fn remove_tab(&mut self, idx: usize) -> Option<SessionTab> {
        if idx >= self.tabs.len() {
            return None;
        }
        let tab = self.tabs.remove(idx);
        if idx < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        Some(tab)
    }
}

/// Kill the tabs' processes with one shared grace (see
/// [`pane::terminate_all`]), then drop them. Blocks up to ~250ms, so it runs
/// on a teardown thread (see [`App::spawn_teardown`]).
fn kill_tabs(mut tabs: Vec<SessionTab>) {
    let mut panes: Vec<&mut pane::Pane> = tabs.iter_mut().map(|t| &mut t.pane).collect();
    pane::terminate_all(&mut panes);
}

/// Tree-pane width bounds and step (percent of the terminal). The live width is
/// always clamped to `[TREE_WIDTH_MIN, TREE_WIDTH_MAX]`.
const TREE_WIDTH_MIN: u16 = 15;
const TREE_WIDTH_MAX: u16 = 60;
const TREE_WIDTH_DEFAULT: u16 = 30;
const TREE_WIDTH_STEP: u16 = 5;

/// Resolve the startup tree width from the config knob: default when unset,
/// silently clamped into range (an out-of-range width isn't a typo worth a
/// warning, unlike a bad `theme`/`notify` value).
fn seed_tree_width(cfg: Option<u16>) -> u16 {
    cfg.unwrap_or(TREE_WIDTH_DEFAULT)
        .clamp(TREE_WIDTH_MIN, TREE_WIDTH_MAX)
}

/// The ancestor folder paths of a file path, outermost first: `"a/b/c.txt"` →
/// `["a", "a/b"]`. A top-level file (`"c.txt"`) yields none.
fn folder_prefixes(path: &str) -> Vec<String> {
    let comps: Vec<&str> = path.split('/').collect();
    let mut out = Vec::new();
    let mut prefix = String::new();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(comp);
        out.push(prefix.clone());
    }
    out
}

/// Best-effort: open `url` with the OS browser opener, detached (stdio to null,
/// child dropped un-waited). Errors are ignored — a missing opener is a no-op,
/// not a crash. macOS uses `open`; everything else `xdg-open` (the app targets
/// macOS + Linux).
fn open_url(url: &str) {
    // Only hand https URLs to the OS opener — closes the scheme/flag edge (e.g. a
    // `-`-leading or `file://`/`javascript:` url) even though the caller's url is
    // gh-sourced.
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";
    if let Ok(mut child) = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        // Reap it off-thread so each `p` press doesn't leave a zombie; detached
        // and best-effort (we don't care about the opener's exit).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub(crate) struct App {
    pub(crate) repos: Vec<RepoEntry>,
    pub(crate) workspaces: Vec<Workspace>,
    pub(crate) state: AppState,
    /// The state as we loaded it (the merge baseline). `save_state` merges our
    /// in-memory state over the current on-disk file relative to this, so a `kmd`
    /// command that wrote `state.json` while we were open isn't clobbered.
    pub(crate) state_baseline: AppState,
    /// Fails every save, as an unwritable state dir would: the unit harness's
    /// state dir is shared by every test in the process.
    #[cfg(test)]
    fail_saves: bool,
    pub(crate) expanded: HashSet<String>,
    pub(crate) tree_items: Vec<TreeNode>,
    pub(crate) selected_index: usize,

    pub(crate) focus: Focus,

    /// The effective non-default profile. Not just cosmetic: shown in the
    /// tree title AND exported to pane children as `KOMMAND0_PROFILE` (via
    /// `spawn_pane_cmd`) so a nested `kmd`/`kommand0` targets the same
    /// profile. `None` for the default profile — label hidden, and the var
    /// is REMOVED from children.
    pub(crate) profile_label: Option<String>,

    // UX state
    pub(crate) show_help: bool,
    pub(crate) help_scroll: u16,
    /// Review-diff dialog: the selected workspace's PR-style diff, as a
    /// collapsible file tree (left) + the selected file's diff (right).
    pub(crate) show_diff: bool,
    pub(crate) diff_title: String,
    /// What the left pane shows when there are no file rows — distinguishes a
    /// fallback workspace (no branch), a diff still loading, a non-repo/uncomputable
    /// diff, and a genuinely-empty diff. Set in `open_diff` and `finish_diff`;
    /// empty when rows render.
    pub(crate) diff_note: String,
    /// The per-file diff sections (from `diff_files_vs_default_branch`).
    pub(crate) diff_files: Vec<kommand0_core::FileDiff>,
    /// The flattened, visible file tree — rebuilt on expand/collapse.
    pub(crate) diff_rows: Vec<DiffRow>,
    /// Expanded folder paths (default: all folders expanded when a diff opens).
    pub(crate) diff_expanded: HashSet<String>,
    /// Selected index into `diff_rows`.
    pub(crate) diff_selected: usize,
    /// Left file-list scroll (follows the selection).
    pub(crate) diff_list_scroll: u16,
    /// Right diff-pane scroll (reset when the selected FILE changes).
    pub(crate) diff_scroll: u16,
    pub(crate) diff_focus: DiffFocus,
    /// Rendered pane rects, set at render time for mouse hit-testing.
    pub(crate) diff_list_area: ratatui::layout::Rect,
    pub(crate) diff_body_area: ratatui::layout::Rect,
    /// Bumped by every `open_diff`: a worker reply for an earlier request is
    /// dropped.
    diff_seq: u64,
    /// Diff worker → event-loop channel. `None` when not wired (unit tests).
    diff_tx: Option<tokio::sync::mpsc::UnboundedSender<DiffMsg>>,
    /// True when a `g` was pressed and we're waiting for a second `g` (vim `gg`).
    pub(crate) pending_g: bool,
    /// Tree filter query (case-insensitive; empty = no filter). Matches a
    /// workspace by name or branch, or a repo by name (showing all its rows).
    pub(crate) filter_query: String,
    /// True while the `/` filter box is capturing keystrokes.
    pub(crate) filter_input: bool,
    /// Claude session ids (one per tab) whose pane produced output over the last
    /// couple of ticks — drives the activity spinner. Keyed by session id.
    /// Recomputed each tick from per-pane output deltas.
    pub(crate) waiting_response: HashSet<String>,
    pub(crate) spinner_tick: u8,
    /// Per-session last-observed `output_seq`, to detect new output between ticks.
    pane_seen: HashMap<String, u64>,
    /// Sessions that produced output on the previous tick but aren't armed yet — a
    /// one-tick debounce so a single keystroke echo or redraw doesn't flash active.
    pane_pending: HashSet<String>,
    /// Per-session instant until which the session counts as active, refreshed
    /// while its `output_seq` keeps advancing.
    pane_active_until: HashMap<String, Instant>,
    /// Per-session `output_seq` at the moment the user last *viewed* it (it was
    /// the focused workspace's active tab). Output past this point is "unseen".
    viewed_seq: HashMap<String, u64>,
    /// Per-session instant of the most recent new output (any delta, no
    /// debounce) — used to decide a session has gone quiet ("settled").
    last_output_at: HashMap<String, Instant>,
    /// Last time [`Self::reap_embedded`] ran the resume-miss screen scan
    /// (paced by `RESUME_MISS_SCAN_EVERY`; exit reaping stays per-tick).
    last_resume_scan: Instant,
    /// Sessions that produced unseen output and then went quiet — they "need
    /// you". A latched set: a session stays here until the user views it (or its
    /// pane is gone), so a mid-turn pause that resumes can't strobe it on/off.
    pub(crate) attention: HashSet<String>,
    pub(crate) pane_areas: mouse::PaneAreas,
    /// The tree list's scroll offset from the last render, so a mouse click on a
    /// visible row maps to the right `tree_items` index once the tree scrolls.
    pub(crate) tree_scroll_offset: usize,
    pub(crate) mouse_pos: Option<(u16, u16)>,
    /// True while the tree/content border is being dragged to resize the tree
    /// (ephemeral, not persisted — like `mouse_pos`).
    pub(crate) dragging_divider: bool,
    /// Drag-selection over the active embedded pane (highlight + OSC 52 copy);
    /// only ever refers to the VISIBLE pane — every route that could change
    /// which pane renders (keys, mouse Down, overlays, reap, background
    /// cleanup) clears it.
    pub(crate) pane_selection: Option<mouse::PaneSelection>,
    /// Most recent unshifted vertical wheel tick. A trackpad can't scroll
    /// perfectly vertically, so horizontal drift ticks arrive interleaved with
    /// the vertical stream — [`Self::hscroll_switch_tab`] treats a tilt inside
    /// this stamp's window as drift, not a tab-switch gesture.
    last_vscroll_at: Option<Instant>,
    /// When the wheel last switched a session tab; rate-limits the gesture so
    /// a trackpad swipe's tick *stream* flips one tab, not one per tick.
    last_tab_switch_at: Option<Instant>,
    pub(crate) hit_regions: Vec<buttons::HitRegion>,
    pub(crate) pending_button_action: Option<buttons::HitAction>,
    pub(crate) modal: modal::ModalState,
    /// Active "go to workspace" command palette overlay, if open (`:`).
    pub(crate) palette: Option<palette::Palette>,
    pub(crate) expanded_icon_rows: HashSet<String>,
    pub(crate) last_pane_width: u16,
    /// Tree (left) pane width as a percent of the terminal. Seeded from the
    /// `tree_width_pct` config knob at startup; live `<`/`>` adjust it (ephemeral).
    // invariant: always in [TREE_WIDTH_MIN, TREE_WIDTH_MAX]
    pub(crate) tree_width_pct: u16,
    tick_counter: u8,

    // Embedded interactive `claude` sessions, as tabs per workspace, composited
    // into the right pane.
    pub(crate) embedded: HashMap<String, WorkspaceSessions>,
    /// Kill threads still tearing down session panes (see
    /// [`Self::spawn_teardown`]), each with the workspace ids whose panes are
    /// dead once it ends: its own and those of the teardowns it joined.
    /// Joined at quit.
    teardowns: Vec<(Vec<String>, std::thread::JoinHandle<()>)>,
    /// Reader-thread → event-loop repaint signal (set in `main` before the loop).
    pub(crate) embedded_wake: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Last-rendered right-pane rect, so a new embedded pane spawns at its final
    /// size (a resize-after-spawn makes claude drop its first screen, e.g. the
    /// trust prompt).
    pub(crate) right_pane_area: ratatui::layout::Rect,
    /// True when the Ctrl+A prefix was pressed (from the tree or the embedded
    /// pane) and the next key is a kommand0 command for the selected
    /// workspace. A click, scroll or paste, and anything that changes the
    /// selected workspace or its tabs, drop it, so it never fires at another
    /// target.
    pub(crate) prefix_armed: bool,
    /// Whether kommand0's own terminal window has focus (crossterm
    /// `FocusGained`/`FocusLost`, mode 1004). One dimension of the composite
    /// focus synthesized for embedded children in [`App::sync_focus_states`].
    /// Defaults to true — a terminal that never reports simply keeps it there.
    pub(crate) terminal_focused: bool,
    /// Last embedded-pane spawn failure as `(workspace_id, message)`, surfaced
    /// in that workspace's detail pane only.
    pub(crate) embed_error: Option<(String, String)>,

    /// Per-workspace git status (branch, ahead/behind, dirty), refreshed off the
    /// render loop. Keyed by workspace id; absent until the first refresh lands.
    pub(crate) branch_status: HashMap<String, kommand0_core::BranchStatus>,
    /// A status-refresh worker is running; gates re-spawning (cleared when its
    /// result arrives — and it always sends, even on a partial/empty result).
    status_inflight: bool,
    /// Worker → event-loop channel carrying each checked row's status (set in `run`).
    status_tx: Option<tokio::sync::mpsc::UnboundedSender<StatusMsg>>,
    /// When each worktree row's status check was last dispatched. A row with
    /// no stamp is due; an explicit refresh drops the row's stamp.
    status_checked: HashMap<String, Instant>,
    /// Rows whose session was busy at some tick since their last check. The
    /// spinner can go before a slow pass lands; this stays until a pass takes
    /// the row.
    status_active: HashSet<String>,

    /// Per-workspace PR/CI status, refreshed off the render loop via one
    /// `gh pr list` per repo. Keyed by workspace id; absent until a PR exists on
    /// the workspace's branch (or until the first refresh lands).
    pub(crate) pr_status: HashMap<String, kommand0_core::PrStatus>,
    /// A PR-status refresh worker is running; gates re-spawning (always cleared
    /// when its result arrives, even on a partial/empty map).
    pr_status_inflight: bool,
    /// A follow re-pointed a row while a PR refresh was in flight: run another
    /// when it lands.
    pr_status_rerun: bool,
    /// Worker → event-loop channel carrying a fresh `ws_id` → PrStatus map.
    pr_status_tx: Option<tokio::sync::mpsc::UnboundedSender<HashMap<String, kommand0_core::PrStatus>>>,
    /// When the periodic PR-status refresh last fired (time-based).
    last_pr_status_refresh: Option<Instant>,

    /// Workspaces with a cleanup in flight (gates re-triggering; shows progress).
    pub(crate) cleanup_inflight: HashSet<String>,
    /// Last cleanup outcome per workspace whose row survived: `(message,
    /// is_error)`, a refusal or a followed worktree; a removal deletes the row
    /// and its entry.
    pub(crate) cleanup_result: HashMap<String, (String, bool)>,
    /// Cleanup worker → event-loop channel carrying `(workspace_id, result)`.
    cleanup_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, Result<Cleaned, String>)>>,

    /// Workspace and repo ids whose delete is running (ids are random, so one
    /// set holds both). The rows stay listed until the worker reports.
    pub(crate) delete_inflight: HashSet<String>,
    /// Delete worker → event-loop channel. `None` when not wired (unit tests).
    delete_tx: Option<tokio::sync::mpsc::UnboundedSender<DeleteMsg>>,

    /// The repo whose merged-branch scan or delete is running (at most one).
    pub(crate) repo_cleanup_inflight: Option<String>,
    /// Repo-cleanup outcome `(message, is_error)` per repo id, shown in that
    /// repo's detail pane: the outcome's line (an error when `is_error`), then
    /// a line per core note (always warnings).
    pub(crate) repo_cleanup_result: HashMap<String, (String, bool)>,
    /// A finished scan the user has not reviewed yet: parked when the result
    /// landed while something else owned the keyboard; the next `c` on that
    /// repo row opens it without rescanning.
    repo_cleanup_pending: Option<(String, RepoScan)>,
    /// Repo-cleanup worker → event-loop channel.
    repo_cleanup_tx: Option<tokio::sync::mpsc::UnboundedSender<RepoCleanupMsg>>,

    /// A profile delete is running on the background thread (gates
    /// re-triggering; at most one at a time).
    profile_delete_inflight: bool,
    /// Profile-delete worker → event-loop channel carrying `(name, result)`.
    profile_delete_tx: Option<tokio::sync::mpsc::UnboundedSender<ProfileDeleteMsg>>,
    /// The delete worker's handle, joined after the event loop ends so no
    /// exit path kills the worker mid-`remove_dir_all`. A finished worker's
    /// handle stays until the next delete overwrites it (joining a finished
    /// thread returns immediately).
    profile_delete_join: Option<std::thread::JoinHandle<()>>,
    /// One-line profile-delete outcome `(message, is_error)` shown in the
    /// tree's bottom border; cleared on the next key press.
    pub(crate) profile_notice: Option<(String, bool)>,

    /// Codex early-capture poller → event-loop channel carrying
    /// `(workspace_id, tab_id, captured entry, spawn generation)`. `None`
    /// when not wired (unit tests), which also disables the pollers
    /// entirely; see [`Self::request_codex_early_capture`].
    codex_capture_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, String, String, Instant)>>,

    /// Monotonic id for issue-resolve requests; the newest one wins.
    issue_seq: u64,
    /// The in-flight issue resolve's id (`Some` == the reply is still wanted).
    issue_req: Option<u64>,
    /// When the running resolve WORKER was started. Distinct from `issue_req`,
    /// which Esc clears: Esc stops the waiting, not the `gh issue develop`.
    /// A time rather than a bool so a worker that never replies (the issue path
    /// has unbounded local git calls around the bounded gh ones, and one on a
    /// hung mount parks forever) can't wedge the feature until restart.
    issue_worker_started: Option<Instant>,
    /// Issue-resolve worker → event-loop channel. `None` when not wired (unit tests).
    issue_tx: Option<tokio::sync::mpsc::UnboundedSender<IssueMsg>>,
    /// On-demand PR lookup (`p` with no cached PR) → event loop: the url, or
    /// why not. `None` when not wired (unit tests).
    pr_url_tx: Option<tokio::sync::mpsc::UnboundedSender<Result<String, String>>>,
    /// A `p` lookup is running; further presses wait for it.
    pr_url_inflight: bool,

    /// The workspace create making its worktree, if any (one at a time).
    create: Option<Creating>,
    /// Create worker → event-loop channel. `None` when not wired (unit tests).
    create_tx: Option<tokio::sync::mpsc::UnboundedSender<CreateMsg>>,

    /// User config (claude passthrough + tunables), loaded once at startup.
    pub(crate) config: Config,
    /// Where the settings page writes config fields back to. Resolved once at
    /// startup (`Config::effective_path()`); tests point it at a temp file.
    pub(crate) config_path: std::path::PathBuf,
    /// The settings page, when open (owns the screen like the other overlays).
    pub(crate) settings: Option<settings::SettingsState>,
    /// Set when a present `config.json` failed to parse, or a keybinding was
    /// unknown/invalid — surfaced in the tree border so it isn't silently ignored.
    pub(crate) config_warning: Option<String>,
    /// Rebindable tree-pane key map (defaults until `run` applies config).
    pub(crate) keymap: keymap::KeyMap,
    /// Color theme for the chrome (defaults until `run` applies config).
    pub(crate) theme: theme::Theme,
    /// How to alert when a backgrounded session needs you (defaults to `Off`
    /// until `run` applies config).
    pub(crate) notify_mode: notify::NotifyMode,
}

/// What a tick can change that the screen shows; `App::tick` compares it
/// before and after, so a tick that changed nothing draws nothing.
#[derive(PartialEq)]
struct TickView {
    focus: Focus,
    waiting: HashSet<String>,
    attention: HashSet<String>,
    /// Per workspace with live tabs, sorted: its tab ids and the active index.
    tabs: Vec<(String, Vec<String>, usize)>,
    embed_error: Option<(String, String)>,
    /// `pane_selection.is_some()`.
    selection: bool,
}

impl App {
    fn new(state: AppState) -> Self {
        let repos = state.repos.clone();
        let workspaces = state.workspaces.clone();
        let state_baseline = state.clone();

        let mut app = Self {
            repos,
            workspaces,
            state,
            state_baseline,
            #[cfg(test)]
            fail_saves: false,
            expanded: HashSet::new(),
            tree_items: Vec::new(),
            selected_index: 0,
            focus: Focus::Tree,
            profile_label: None,
            show_help: false,
            help_scroll: 0,
            show_diff: false,
            diff_title: String::new(),
            diff_note: String::new(),
            diff_files: Vec::new(),
            diff_rows: Vec::new(),
            diff_expanded: HashSet::new(),
            diff_selected: 0,
            diff_list_scroll: 0,
            diff_scroll: 0,
            diff_focus: DiffFocus::Files,
            diff_list_area: ratatui::layout::Rect::default(),
            diff_body_area: ratatui::layout::Rect::default(),
            diff_seq: 0,
            diff_tx: None,
            pending_g: false,
            filter_query: String::new(),
            filter_input: false,
            waiting_response: HashSet::new(),
            spinner_tick: 0,
            pane_seen: HashMap::new(),
            pane_pending: HashSet::new(),
            pane_active_until: HashMap::new(),
            viewed_seq: HashMap::new(),
            last_output_at: HashMap::new(),
            last_resume_scan: Instant::now(),
            attention: HashSet::new(),
            pane_areas: mouse::PaneAreas::default(),
            tree_scroll_offset: 0,
            mouse_pos: None,
            dragging_divider: false,
            pane_selection: None,
            last_vscroll_at: None,
            last_tab_switch_at: None,
            hit_regions: Vec::new(),
            pending_button_action: None,
            modal: modal::ModalState::default(),
            palette: None,
            expanded_icon_rows: HashSet::new(),
            last_pane_width: 0,
            tree_width_pct: TREE_WIDTH_DEFAULT,
            tick_counter: 0,
            embedded: HashMap::new(),
            teardowns: Vec::new(),
            embedded_wake: None,
            right_pane_area: ratatui::layout::Rect::default(),
            prefix_armed: false,
            terminal_focused: true,
            embed_error: None,
            branch_status: HashMap::new(),
            status_inflight: false,
            status_tx: None,
            status_checked: HashMap::new(),
            status_active: HashSet::new(),
            pr_status: HashMap::new(),
            pr_status_inflight: false,
            pr_status_rerun: false,
            pr_status_tx: None,
            last_pr_status_refresh: None,
            cleanup_inflight: HashSet::new(),
            cleanup_result: HashMap::new(),
            cleanup_tx: None,
            delete_inflight: HashSet::new(),
            delete_tx: None,
            repo_cleanup_inflight: None,
            repo_cleanup_result: HashMap::new(),
            repo_cleanup_pending: None,
            repo_cleanup_tx: None,
            profile_delete_inflight: false,
            profile_delete_tx: None,
            profile_delete_join: None,
            profile_notice: None,
            codex_capture_tx: None,
            issue_seq: 0,
            issue_req: None,
            issue_worker_started: None,
            issue_tx: None,
            pr_url_tx: None,
            pr_url_inflight: false,
            create: None,
            create_tx: None,
            config: Config::default(),
            config_path: Config::effective_path(),
            settings: None,
            config_warning: None,
            keymap: keymap::KeyMap::default(),
            theme: theme::Theme::default(),
            notify_mode: notify::NotifyMode::default(),
        };
        app.rebuild_tree();
        if !app.tree_items.is_empty() {
            app.selected_index = 0;
        }
        app
    }

    fn rebuild_tree(&mut self) {
        self.tree_items.clear();
        let q = self.filter_query.to_lowercase();
        let filtering = !q.is_empty();
        // The built-in sorts are a *view*: applied here and nowhere else, so
        // `self.repos` / `self.workspaces` keep the hand-arranged order that
        // gets persisted and that turning a sort off falls back to.
        let mut repos = self.repos.clone();
        kommand0_core::sort_repos(&mut repos, self.state.repo_sort);
        for repo in &repos {
            // When a repo's name matches, show all its workspaces; otherwise only
            // those whose name/branch matches. No filter => all of them.
            let repo_matches = filtering && repo.name.to_lowercase().contains(&q);
            let mut repo_workspaces: Vec<Workspace> = self
                .workspaces
                .iter()
                .filter(|w| w.repo_id == repo.id)
                .filter(|w| !filtering || repo_matches || ws_matches_query(w, &q))
                .cloned()
                .collect();
            kommand0_core::sort_workspaces(&mut repo_workspaces, self.state.workspace_sort);

            // A filtered-out repo (no matching workspaces, name doesn't match) is
            // omitted entirely so search narrows across collapsed repos too.
            if filtering && repo_workspaces.is_empty() {
                continue;
            }

            self.tree_items.push(TreeNode::Repo {
                id: repo.id.clone(),
                name: repo.name.clone(),
            });

            // Matched repos are force-expanded so the matches are visible.
            if !filtering && !self.expanded.contains(&repo.id) {
                continue;
            }
            if filtering {
                for ws in &repo_workspaces {
                    self.tree_items.push(TreeNode::Workspace {
                        ws: ws.clone(),
                        repo_name: repo.name.clone(),
                    });
                }
            } else if repo_workspaces.is_empty() {
                self.tree_items.push(TreeNode::Hint {
                    text: "(no workspaces — press w to add)".into(),
                });
            } else {
                let all_archived = repo_workspaces.iter().all(|w| !w.active);
                for ws in &repo_workspaces {
                    self.tree_items.push(TreeNode::Workspace {
                        ws: ws.clone(),
                        repo_name: repo.name.clone(),
                    });
                }
                if all_archived {
                    self.tree_items.push(TreeNode::Hint {
                        text: "(all archived)".into(),
                    });
                }
            }
        }
    }

    /// Move the selected repo (or workspace, within its own repo) one row up
    /// (`-1`) or down (`+1`) and persist the new order.
    ///
    /// The neighbour comes from the *rendered* tree, not from the stored
    /// vector: under a `/` filter the stored neighbour may be hidden, and
    /// swapping past a row the user can't see would look like nothing
    /// happened. Core freezes any live sort into the manual order first, so
    /// the nudge starts from what is on screen.
    pub(crate) fn move_selected(&mut self, delta: isize) {
        let Some(target) = self.visible_sibling(self.selected_index, delta) else {
            return; // no neighbour on screen, already at that end
        };
        let moved = match (&self.tree_items[self.selected_index], &self.tree_items[target]) {
            (TreeNode::Repo { id: a, .. }, TreeNode::Repo { id: b, .. }) => {
                let (a, b) = (a.clone(), b.clone());
                self.state.swap_repos(&a, &b)
            }
            (TreeNode::Workspace { ws: a, .. }, TreeNode::Workspace { ws: b, .. }) => {
                let (a, b) = (a.id.clone(), b.id.clone());
                self.state.swap_workspaces(&a, &b)
            }
            _ => false,
        };
        if !moved {
            return;
        }
        self.repos = self.state.repos.clone();
        self.workspaces = self.state.workspaces.clone();
        self.save_state();
        self.rebuild_tree_keeping_selection();
    }

    /// The nearest row in direction `delta` that `index` can trade places with:
    /// the next repo row for a repo, or the next workspace row of the *same*
    /// repo for a workspace (a repo header in between ends the run). `None`
    /// when there is none, or when `index` is a hint row.
    fn visible_sibling(&self, index: usize, delta: isize) -> Option<usize> {
        let want_repo = match self.tree_items.get(index)? {
            TreeNode::Repo { .. } => true,
            TreeNode::Workspace { .. } => false,
            TreeNode::Hint { .. } => return None,
        };
        let mut i = index;
        loop {
            i = i.checked_add_signed(delta)?;
            match self.tree_items.get(i)? {
                TreeNode::Repo { .. } if want_repo => return Some(i),
                // A repo header ends the workspace run we're moving inside.
                TreeNode::Repo { .. } => return None,
                TreeNode::Workspace { .. } if !want_repo => return Some(i),
                // Skip over other repos' workspaces and hint rows.
                TreeNode::Workspace { .. } | TreeNode::Hint { .. } => {}
            }
        }
    }

    /// Cycle a built-in sort (asc → desc → off) for the level the cursor is on:
    /// a workspace row cycles the workspace order, anything else the repo order.
    /// The two sorts are mutually exclusive: turning one on turns the other off.
    pub(crate) fn cycle_sort(&mut self, by_name: bool) {
        let on_workspace =
            matches!(self.tree_items.get(self.selected_index), Some(TreeNode::Workspace { .. }));
        let mode = if on_workspace {
            &mut self.state.workspace_sort
        } else {
            &mut self.state.repo_sort
        };
        *mode = if by_name { mode.cycle_name() } else { mode.cycle_added() };
        self.save_state();
        self.rebuild_tree_keeping_selection();
    }

    /// Set one level's sort outright (the palette's direct-jump entries).
    pub(crate) fn set_sort(&mut self, workspaces: bool, mode: kommand0_core::SortMode) {
        if workspaces {
            self.state.workspace_sort = mode;
        } else {
            self.state.repo_sort = mode;
        }
        self.save_state();
        self.rebuild_tree_keeping_selection();
    }

    /// Rebuild after an order change, keeping the cursor on the same item:
    /// its row index moved, so a plain rebuild would leave the cursor behind on
    /// whatever slid into its place.
    fn rebuild_tree_keeping_selection(&mut self) {
        let key = self.tree_items.get(self.selected_index).and_then(node_key).map(str::to_string);
        self.rebuild_tree();
        if let Some(key) = key
            && let Some(i) = self.tree_items.iter().position(|n| node_key(n) == Some(key.as_str()))
        {
            self.selected_index = i;
        }
        self.clamp_selection();
    }

    /// Apply the current filter: rebuild and land selection on the first match
    /// (the tree shrinks as the query narrows, so selection must be re-seated).
    fn apply_filter(&mut self) {
        self.rebuild_tree();
        self.selected_index = self
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Workspace { .. }))
            .or_else(|| {
                self.tree_items
                    .iter()
                    .position(|n| !matches!(n, TreeNode::Hint { .. }))
            })
            .unwrap_or(0);
        self.update_active_session();
    }

    /// Re-seat `selected_index` after a rebuild that may have shrunk the tree:
    /// clamp into range and off any hint row.
    fn clamp_selection(&mut self) {
        if self.tree_items.is_empty() {
            self.selected_index = 0;
            return;
        }
        if self.selected_index >= self.tree_items.len() {
            self.selected_index = self.tree_items.len() - 1;
        }
        if self.is_hint(self.selected_index) {
            self.move_up();
        }
        self.update_active_session();
    }

    pub(crate) fn is_hint(&self, index: usize) -> bool {
        matches!(self.tree_items.get(index), Some(TreeNode::Hint { .. }))
    }

    pub(crate) fn move_up(&mut self) {
        if self.tree_items.is_empty() {
            return;
        }
        let len = self.tree_items.len();
        let mut next = if self.selected_index == 0 {
            len - 1
        } else {
            self.selected_index - 1
        };
        let mut attempts = 0;
        while self.is_hint(next) && attempts < len {
            next = if next == 0 { len - 1 } else { next - 1 };
            attempts += 1;
        }
        self.selected_index = next;
        self.update_active_session();
    }

    pub(crate) fn move_down(&mut self) {
        if self.tree_items.is_empty() {
            return;
        }
        let len = self.tree_items.len();
        let mut next = if self.selected_index >= len - 1 {
            0
        } else {
            self.selected_index + 1
        };
        let mut attempts = 0;
        while self.is_hint(next) && attempts < len {
            next = if next >= len - 1 { 0 } else { next + 1 };
            attempts += 1;
        }
        self.selected_index = next;
        self.update_active_session();
    }

    /// The single clamp home for `tree_width_pct` — keeps the `[15,60]`
    /// invariant for every write-path (seed, keys, drag).
    pub(crate) fn set_tree_width_pct(&mut self, pct: u16) {
        self.tree_width_pct = pct.clamp(TREE_WIDTH_MIN, TREE_WIDTH_MAX);
    }

    /// Persist one settings-page field: validate, write `config.json`, mirror
    /// into the in-memory config, and re-apply the live knobs. `Err` is the
    /// user-facing message for the settings error line; on failure neither the
    /// file nor the in-memory config has changed.
    fn commit_setting(&mut self, field: settings::Field, raw: &str) -> Result<(), String> {
        let value = field.parse(raw)?;
        Config::update_file(&self.config_path, field.key(), value.clone())
            .map_err(|e| format!("{e:#}"))?;
        field.store(&mut self.config, value.as_ref());
        match field {
            settings::Field::Theme => {
                self.theme =
                    theme::Theme::build(self.config.theme.as_deref(), &self.config.theme_colors).0;
            }
            settings::Field::TreeWidthPct => {
                self.set_tree_width_pct(seed_tree_width(self.config.tree_width_pct));
            }
            settings::Field::Notify => {
                self.notify_mode = notify::NotifyMode::parse(self.config.notify.as_deref()).0;
            }
            // claude_args/claude_bin/shell apply at the next spawn;
            // status_refresh_secs is read from config every tick.
            _ => {}
        }
        self.refresh_config_warning();
        Ok(())
    }

    /// Recompute the tree-border config warning from the in-memory config, so a
    /// just-fixed issue stops showing (and remaining ones keep showing). The
    /// startup-only notices (file parse error, corrupt state) are dropped: a
    /// successful commit proves the file parses, and both are in the log.
    fn refresh_config_warning(&mut self) {
        let (_, key_warnings) = keymap::KeyMap::build(&self.config.keybindings);
        let (_, theme_warnings) =
            theme::Theme::build(self.config.theme.as_deref(), &self.config.theme_colors);
        let (_, notify_warning) = notify::NotifyMode::parse(self.config.notify.as_deref());
        let mut warnings: Vec<String> = key_warnings;
        warnings.extend(theme_warnings);
        warnings.extend(notify_warning);
        self.config_warning = match warnings.len() {
            0 => None,
            1 => Some(warnings.remove(0)),
            n => Some(format!("{n} config issues — see kommand0.log")),
        };
    }

    pub(crate) fn widen_tree(&mut self) {
        self.set_tree_width_pct(self.tree_width_pct.saturating_add(TREE_WIDTH_STEP));
    }

    pub(crate) fn shrink_tree(&mut self) {
        self.set_tree_width_pct(self.tree_width_pct.saturating_sub(TREE_WIDTH_STEP));
    }

    pub(crate) fn toggle_expand(&mut self) {
        // While filtering, repos are force-expanded; don't mutate the user's
        // saved expand state (it's restored when the filter clears).
        if !self.filter_query.is_empty() {
            return;
        }
        if let Some(TreeNode::Repo { id, .. }) = self.tree_items.get(self.selected_index) {
            let id = id.clone();
            if self.expanded.contains(&id) {
                self.expanded.remove(&id);
            } else {
                self.expanded.insert(id.clone());
            }
            let repo_id = id;
            self.rebuild_tree();
            for (i, node) in self.tree_items.iter().enumerate() {
                if let TreeNode::Repo { id, .. } = node
                    && *id == repo_id
                {
                    self.selected_index = i;
                    break;
                }
            }
            if !self.tree_items.is_empty() {
                self.selected_index = self.selected_index.min(self.tree_items.len() - 1);
            }
        }
    }

    /// Vim `h`: collapse the selected repo, or jump from a workspace to its parent repo.
    pub(crate) fn tree_collapse_or_parent(&mut self) {
        match self.tree_items.get(self.selected_index) {
            Some(TreeNode::Repo { id, .. }) => {
                if self.expanded.contains(id) {
                    self.toggle_expand();
                }
            }
            Some(TreeNode::Workspace { ws, .. }) => {
                let repo_id = ws.repo_id.clone();
                if let Some(i) = self
                    .tree_items
                    .iter()
                    .position(|n| matches!(n, TreeNode::Repo { id, .. } if *id == repo_id))
                {
                    self.selected_index = i;
                    self.update_active_session();
                }
            }
            _ => {}
        }
    }

    /// Vim `l`: expand the selected repo, or step into its first child when already expanded.
    pub(crate) fn tree_expand_or_enter(&mut self) {
        if let Some(TreeNode::Repo { id, .. }) = self.tree_items.get(self.selected_index) {
            // A filter force-expands repos, so step into the children directly.
            if !self.filter_query.is_empty() || self.expanded.contains(id) {
                self.move_down();
            } else {
                self.toggle_expand();
            }
        }
    }

    /// Vim `gg`: select the first non-hint tree item.
    pub(crate) fn tree_select_first(&mut self) {
        if let Some(i) = (0..self.tree_items.len()).find(|&i| !self.is_hint(i)) {
            self.selected_index = i;
            self.update_active_session();
        }
    }

    /// Vim `G`: select the last non-hint tree item.
    pub(crate) fn tree_select_last(&mut self) {
        if let Some(i) = (0..self.tree_items.len()).rev().find(|&i| !self.is_hint(i)) {
            self.selected_index = i;
            self.update_active_session();
        }
    }

    /// Move the selection to the nearest repo header before/after the current
    /// row, skipping workspace rows (vim `{`/`}` style: clamps at the
    /// outermost repo, no wrap). Operates on the rendered `tree_items`, so it
    /// respects an active filter.
    pub(crate) fn jump_repo(&mut self, forward: bool) {
        let target = if forward {
            (self.selected_index + 1..self.tree_items.len())
                .find(|&i| matches!(self.tree_items[i], TreeNode::Repo { .. }))
        } else {
            (0..self.selected_index)
                .rev()
                .find(|&i| matches!(self.tree_items[i], TreeNode::Repo { .. }))
        };
        if let Some(i) = target {
            self.selected_index = i;
            self.update_active_session();
        }
    }

    /// Merge this state over disk and, on success, advance the merge baseline
    /// to the in-memory state just written (git's fetch-updates-tracking-ref
    /// model). The baseline must track the last state of OURS known to be on
    /// disk: left at the startup snapshot, a key first persisted mid-run reads
    /// as a concurrent add once we delete it (mine=absent, baseline=absent,
    /// disk=present) and the closed tab resurrects on the next reopen.
    /// Deliberately NOT the merged result: a concurrent `kmd` add lives on disk
    /// but not in `self.state`, and baselining it would flip it into "our
    /// deletion" on the next save.
    fn persist_state(&mut self) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.fail_saves {
            anyhow::bail!("the state dir is read-only");
        }
        // Merge over the current on-disk state (a `kmd` command may have written
        // it while we were open) rather than blindly overwriting it.
        self.state.merge_save(&self.state_baseline)?;
        self.state_baseline = self.state.clone();
        Ok(())
    }

    /// Persist state, logging (not silently dropping) any failure: a save error
    /// is otherwise invisible while the TUI owns the terminal.
    pub(crate) fn save_state(&mut self) {
        if let Err(e) = self.persist_state() {
            tracing::warn!("failed to persist state: {e}");
        }
    }

    /// Flip any persisted `Running` session to `Stopped`. A `Running` left in
    /// `state.json` is stale — a crash/SIGKILL skipped the clean-quit
    /// normalization — and no stream session is ever resurrected, so it would
    /// otherwise show a phantom "running" tree icon. Called at startup and on
    /// a clean quit; returns the number normalized (the startup caller saves
    /// if > 0).
    pub(crate) fn normalize_stale_running(&mut self) -> usize {
        let stale: Vec<String> = self
            .state
            .sessions
            .iter()
            .filter(|s| s.status == SessionStatus::Running)
            .map(|s| s.id.clone())
            .collect();
        let n = stale.len();
        for sid in stale {
            let _ = self.state.update_session_status(&sid, SessionStatus::Stopped);
        }
        n
    }

    /// Keep keyboard focus on the tree when the selection is not a workspace row.
    pub(crate) fn update_active_session(&mut self) {
        if !matches!(
            self.tree_items.get(self.selected_index),
            Some(TreeNode::Workspace { .. })
        ) {
            self.leave_to_tree();
        }
    }

    /// Drop focus back to the tree without a key: a half-typed Ctrl+A must
    /// not fire against whatever is selected next.
    fn leave_to_tree(&mut self) {
        self.focus = Focus::Tree;
        self.prefix_armed = false;
    }

    /// Enter (spawning if needed) the embedded interactive `claude` pane for the
    /// selected workspace. Experimental PTY-passthrough toggle (Phase 2).
    /// Open the selected workspace's embedded sessions: if it has none live yet,
    /// restore every persisted entry as a tab of its kind (a valid resume
    /// target resumes, the rest respawn fresh; or start a first claude
    /// session when none are stored), then focus the first tab.
    fn toggle_embedded(&mut self) {
        let Some(ws) = self.selected_workspace() else {
            return;
        };
        if self.refuse_busy(&ws.id, "open") {
            return;
        }
        let ws_id = ws.id.clone();
        let ws_name = ws.name.clone();
        let ws_dir = ws.working_dir.clone();
        if !self.embedded.contains_key(&ws_id) {
            // Cleared up front; spawn_tab re-sets it on any failure, so a
            // partial-reopen failure's message survives (a later clear would
            // swallow it).
            self.embed_error = None;
            if self.state.embedded_session_ids(&ws_id).is_empty() {
                self.spawn_tab(TabKind::Claude, &ws_id, &ws_dir, &ws_name, None);
            } else {
                self.reopen_persisted_tabs(&ws_id, &ws_dir, &ws_name);
            }
            // If every spawn failed, embed_error is set — stay on the tree.
            let Some(sessions) = self.embedded.get_mut(&ws_id) else {
                return;
            };
            sessions.switch_to(0); // focus the first tab on open
        } else {
            self.embed_error = None;
        }
        self.focus = Focus::Embedded;
        self.prefix_armed = false;
    }

    /// Restore every persisted entry of a workspace as a tab of its kind, up
    /// to the tab cap.
    fn reopen_persisted_tabs(&mut self, ws_id: &str, ws_dir: &str, ws_name: &str) {
        let persisted: Vec<String> = self.state.embedded_session_ids(ws_id).to_vec();
        for id in persisted.iter().take(MAX_SESSION_TABS) {
            let kind = TabKind::from_session_id(id);
            self.spawn_tab(kind, ws_id, ws_dir, ws_name, Some(id));
        }
    }

    /// Spawn a pane of `kind` (no persistence, no tab append). `prior_id`
    /// reopens that persisted entry (a valid resume target resumes, the rest
    /// respawn fresh); `None` mints a fresh one. Returns the pane plus its
    /// `(session_id, was_resume)`, or the spawn error. A junk claude/gemini/pi
    /// `prior_id` (failed the uuid guard) spawns fresh, and the returned
    /// `session_id` IS that mint: the caller persists the swap. A
    /// capture-kind (codex/opencode) entry that isn't a captured tool id
    /// keeps its entry and spawns bare (off the resume path it never
    /// reaches an argv, so junk is a harmless opaque key).
    fn spawn_pane(
        &self,
        kind: TabKind,
        ws_dir: &str,
        prior_id: Option<&str>,
    ) -> anyhow::Result<(pane::Pane, String, bool)> {
        let bin = pick_bin(
            kind,
            std::env::var(kind.bin_env()).ok(),
            kind.config_bin(&self.config),
        );
        let (mut args, minted) = session_args(kind, prior_id);
        // A resume = a reopen that kept its entry AND got resume argv;
        // computed before the config passthrough args are appended so they
        // can't fake one (a failed captured resume must ride the
        // resume_failed -> heal_resume net like claude/gemini's).
        let was_resume = prior_id.is_some() && minted.is_none() && !args.is_empty();
        // Append the user's configured passthrough args (e.g. `--model sonnet`).
        args.extend(kind.config_args(&self.config).iter().cloned());
        // The tab adopts the minted id whenever one exists: a brand-new tab,
        // or a reopen whose junk prior id was replaced by a fresh mint (the
        // caller converges the persisted entry on it). A valid reopen keeps
        // its prior entry.
        let session_id = minted.or_else(|| prior_id.map(String::from)).unwrap();
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = self.spawn_pane_cmd(ws_dir, &bin, &arg_refs)?;
        Ok((pane, session_id, was_resume))
    }

    /// Spawn a pane running `bin args` in `ws_dir`, sized to the content area and
    /// wired to the repaint waker. The generic core of both Claude and shell tabs.
    fn spawn_pane_cmd(&self, ws_dir: &str, bin: &str, args: &[&str]) -> anyhow::Result<pane::Pane> {
        let wake: Option<Box<dyn Fn() + Send>> = self.embedded_wake.clone().map(|tx| {
            Box::new(move || {
                let _ = tx.send(());
            }) as Box<dyn Fn() + Send>
        });
        // Spawn at the pane's final inner size so the first render needs no resize
        // (a TUI child drops its first screen on a SIGWINCH mid-render).
        let inner = pane_content_rect(self.right_pane_area);
        let rows = if inner.height > 0 { inner.height } else { 24 };
        let cols = if inner.width > 0 { inner.width } else { 80 };
        pane::Pane::spawn_with_wake(
            bin,
            args,
            std::path::Path::new(ws_dir),
            rows,
            cols,
            wake,
            self.profile_label.as_deref(),
        )
    }

    /// Spawn one tab of `kind` for a workspace and append it. `prior_id`
    /// reopens that persisted entry (a valid resume target resumes, the rest
    /// respawn fresh); `None` mints + persists a fresh one; a junk
    /// claude/gemini/pi entry is replaced in state by the fresh mint spawned in
    /// its stead, while a capture-kind (codex/opencode) entry off the resume
    /// path is kept as-is (an opaque key that never reaches an argv).
    /// Returns whether the pane started (on failure `embed_error` is set, and
    /// a reopened entry is forgotten so the persisted Vec stays aligned).
    fn spawn_tab(
        &mut self,
        kind: TabKind,
        ws_id: &str,
        ws_dir: &str,
        ws_name: &str,
        prior_id: Option<&str>,
    ) -> bool {
        // The codex early-capture cutoff is stamped BEFORE the spawn: codex
        // writes its rollout at session start, so a cutoff taken after
        // spawn+persist could land past the rollout's creation on a
        // pathologically slow persist and reject the very session being
        // captured (the matcher's 2s skew grace notwithstanding).
        let since = SystemTime::now();
        match self.spawn_pane(kind, ws_dir, prior_id) {
            Ok((pane, session_id, was_resume)) => {
                // One spawn stamp shared by the poller request and the tab:
                // the poller echoes it back as its generation, and
                // [`Self::apply_codex_capture`] drops an event whose stamp
                // doesn't match the live tab's.
                let spawned = Instant::now();
                // A brand-new tab persists its minted entry; a reopen whose
                // junk prior id was replaced by a fresh mint (session_args'
                // uuid guard) converges on the mint in place, like heal_resume,
                // so order and any title survive. A valid reopen (session_id
                // == prior) has nothing to write.
                let persist = match prior_id {
                    None => {
                        self.state.add_embedded_session(ws_id, &session_id);
                        true
                    }
                    Some(prior) if prior != session_id => {
                        self.state.replace_embedded_session(ws_id, prior, &session_id);
                        true
                    }
                    Some(_) => false,
                };
                // Merge over disk (like save_state) so this doesn't clobber a
                // concurrent `kmd` write; keep the Result to surface a failure.
                if persist && self.persist_state().is_err() {
                    self.embed_error = Some((
                        ws_id.to_string(),
                        "Couldn't persist this tab: it may not reopen after \
                         restarting kommand0."
                            .to_string(),
                    ));
                }
                // A fresh codex spawn (a brand-new tab, or a reopened
                // non-resume entry: both start a NEW codex session) arms the
                // one-shot store poller so the session id is captured while
                // the tab is still running. Resumes are out of scope
                // (whether `codex resume` mints a new rollout is unverified;
                // their exit hint still updates the entry on a clean close).
                if kind == TabKind::Codex && !was_resume {
                    self.request_codex_early_capture(ws_id, &session_id, ws_dir, since, spawned);
                }
                self.embedded
                    .entry(ws_id.to_string())
                    .or_default()
                    .push(SessionTab {
                        id: session_id,
                        pane,
                        was_resume,
                        spawned,
                        capture_since: (kind == TabKind::Codex && !was_resume).then_some(since),
                        exit_seen: None,
                        kind,
                    });
                true
            }
            Err(e) => {
                // A reopen that couldn't even spawn: forget the entry so the
                // persisted Vec stays aligned with the runtime tabs.
                if let Some(id) = prior_id {
                    self.state.remove_embedded_session(ws_id, id);
                    self.save_state();
                }
                self.embed_error = Some((
                    ws_id.to_string(),
                    format!("Failed to start {} in {ws_name}: {e}", kind.label()),
                ));
                false
            }
        }
    }

    /// Auto-heal a resume that found no session: forget the gone id and replace
    /// its tab in place with a fresh session of the same kind (same slot, so
    /// the active tab and numbering are preserved). Returns `false` if the
    /// fresh spawn itself failed (the caller then drops the tab). `now` stamps
    /// the new tab.
    fn heal_resume(
        &mut self,
        kind: TabKind,
        ws_id: &str,
        gone_id: &str,
        ws_dir: &str,
        now: Instant,
    ) -> bool {
        // Surface the miss loudly (log here, banner below): healing silently
        // would convert a recoverable store mismatch (e.g. a worktree moved
        // out from under claude's cwd-keyed store) into a forgotten id.
        tracing::warn!(
            "resume miss: session {gone_id} not found in {}'s store for {ws_dir}; starting fresh",
            kind.label()
        );
        // Pre-spawn cutoff stamp for the early store capture (see spawn_tab).
        let since = SystemTime::now();
        match self.spawn_pane(kind, ws_dir, None) {
            Ok((pane, new_id, was_resume)) => {
                // In place (same index) so the persisted order matches the
                // in-slot runtime replace below; the helper also moves the
                // user's tab title onto the fresh id.
                self.state.replace_embedded_session(ws_id, gone_id, &new_id);
                self.save_state();
                // A heal spawn is always a fresh codex session: re-arm the
                // early store capture for the new sentinel. `now` doubles as
                // the generation stamp (it is what the slot replace below
                // stores as `spawned`).
                if kind == TabKind::Codex {
                    self.request_codex_early_capture(ws_id, &new_id, ws_dir, since, now);
                }
                if let Some(sessions) = self.embedded.get_mut(ws_id)
                    && let Some(slot) = sessions.tabs.iter().position(|t| t.id == gone_id)
                {
                    // A missed resume can still be alive (claude stays up on
                    // the miss), so the old tab dies off the loop.
                    let old = std::mem::replace(
                        &mut sessions.tabs[slot],
                        SessionTab {
                            id: new_id,
                            pane,
                            was_resume,
                            spawned: now,
                            capture_since: (kind == TabKind::Codex).then_some(since),
                            exit_seen: None,
                            kind,
                        },
                    );
                    self.spawn_teardown(vec![ws_id.to_string()], vec![old], None);
                }
                let mut msg = format!(
                    "session {} not found in {}'s store for this directory: started fresh",
                    gone_id.get(..8).unwrap_or(gone_id),
                    kind.label()
                );
                if kind == TabKind::Claude {
                    msg.push_str(
                        " (the old transcript keeps its uuid filename under ~/.claude/projects/)",
                    );
                }
                self.embed_error = Some((ws_id.to_string(), msg));
                true
            }
            Err(_) => {
                // The fresh spawn failed too: forget the gone id (the caller
                // drops the tab) so it isn't re-resumed on the next reopen.
                self.state.remove_embedded_session(ws_id, gone_id);
                self.save_state();
                false
            }
        }
    }

    /// One-shot store poller for a FRESH codex tab (M2 early capture): codex
    /// prints nothing on SIGTERM, but it writes its rollout file (with the
    /// session id) at session START, so polling the store right after the
    /// spawn captures an id that survives a kommand0 crash or quit, not just
    /// a clean close. Sends `(ws_id, tab_id, "codex:<uuid>", spawned)` back
    /// to the event loop on a match (see
    /// [`kommand0_core::latest_codex_rollout`] for the matching rules);
    /// gives up silently after [`CODEX_EARLY_CAPTURE_POLLS`] rounds,
    /// degrading to fresh-open like any other miss. `since` is stamped by
    /// the caller just BEFORE the pane spawn; `spawned` is the tab's
    /// generation stamp, echoed back so [`Self::apply_codex_capture`] can
    /// drop this poller's event once the same sentinel has been respawned
    /// by a newer process (detach then fast reopen). Tx-gated like
    /// `dispatch_branch_status`: unit tests never wire
    /// `codex_capture_tx`, so they spawn no threads and never touch a
    /// developer's real `~/.codex/sessions`. No inflight guard on purpose:
    /// one shot per spawned tab, at most one send, and a stale/duplicate
    /// event is dropped by the generation guard plus
    /// [`Self::adopt_captured_hint`]. Known ambiguity, bounded by that
    /// adopt guard: two near-simultaneous fresh codex tabs in one workspace
    /// can cross-attribute two just-created, still-empty sessions.
    fn request_codex_early_capture(
        &self,
        ws_id: &str,
        tab_id: &str,
        ws_dir: &str,
        since: SystemTime,
        spawned: Instant,
    ) {
        let Some(tx) = self.codex_capture_tx.clone() else {
            return; // not wired (unit tests: no threads, no real store reads)
        };
        let Some(store) = kommand0_core::codex_sessions_dir() else {
            return; // no home dir: nowhere to look
        };
        let ws_id = ws_id.to_string();
        let tab_id = tab_id.to_string();
        let cwd = std::path::PathBuf::from(ws_dir);
        std::thread::spawn(move || {
            for _ in 0..CODEX_EARLY_CAPTURE_POLLS {
                if let Some(uuid) = kommand0_core::latest_codex_rollout(&store, &cwd, since) {
                    // A send failure means the app quit: the capture is
                    // lost, which is exactly the pre-capture behavior.
                    let _ = tx.send((ws_id, tab_id, format!("codex:{uuid}"), spawned));
                    return;
                }
                std::thread::sleep(CODEX_EARLY_CAPTURE_POLL_EVERY);
            }
        });
    }

    /// Apply a codex early-capture event on the event loop. An event whose
    /// `generation` doesn't match the live runtime tab's spawn stamp is a
    /// stale poller's and is dropped whole: detach then reopen respawns the
    /// SAME `tab-` sentinel with a NEW process, and the old process's
    /// poller must not rename the entry off the old rollout (nor cross-fire
    /// with the new tab's poller). Otherwise adopt the captured entry (the
    /// shared guards drop the other stale shapes: tab closed, id already
    /// present, workspace gone), rename the live runtime tab to keep the
    /// SessionTab.id == persisted-entry invariant, and migrate the id-keyed
    /// activity state so the rename is invisible: a reset seen watermark
    /// reads as unseen output (a false "needs you" latch and a phantom
    /// notification), a stale `last_active` degrades Ctrl+A l to a no-op,
    /// and a dropped `waiting_response` entry blinks the spinner for a
    /// tick. A missing runtime tab is the detached-before-capture case: the
    /// persisted entry still adopts (with no generation to check; the
    /// entry-still-present adopt guard bounds it), which is the point of
    /// early capture.
    fn apply_codex_capture(
        &mut self,
        ws_id: &str,
        tab_id: &str,
        captured: &str,
        generation: Instant,
    ) {
        if let Some(tab) = self
            .embedded
            .get(ws_id)
            .and_then(|s| s.tabs.iter().find(|t| t.id == tab_id))
            && tab.spawned != generation
        {
            return;
        }
        if !self.adopt_captured_hint(ws_id, tab_id, captured, false) {
            return;
        }
        if let Some(sessions) = self.embedded.get_mut(ws_id) {
            if let Some(tab) = sessions.tabs.iter_mut().find(|t| t.id == tab_id) {
                tab.id = captured.to_string();
            }
            if sessions.last_active.as_deref() == Some(tab_id) {
                sessions.last_active = Some(captured.to_string());
            }
        }
        if let Some(v) = self.pane_seen.remove(tab_id) {
            self.pane_seen.insert(captured.to_string(), v);
        }
        if self.pane_pending.remove(tab_id) {
            self.pane_pending.insert(captured.to_string());
        }
        if let Some(v) = self.pane_active_until.remove(tab_id) {
            self.pane_active_until.insert(captured.to_string(), v);
        }
        if let Some(v) = self.viewed_seq.remove(tab_id) {
            self.viewed_seq.insert(captured.to_string(), v);
        }
        if let Some(v) = self.last_output_at.remove(tab_id) {
            self.last_output_at.insert(captured.to_string(), v);
        }
        if self.attention.remove(tab_id) {
            self.attention.insert(captured.to_string());
        }
        if self.waiting_response.remove(tab_id) {
            self.waiting_response.insert(captured.to_string());
        }
        self.save_state();
    }

    /// Quit-time complement of the early-capture poller: the event loop is
    /// about to break, so a poller's send can no longer be received, and a
    /// codex tab opened shortly before quit would keep its `tab-` sentinel
    /// forever (codex prints no hint on SIGTERM). Give every live codex tab
    /// still on its sentinel ONE final synchronous store scan (no polling,
    /// no sleeps), using the cutoff stamped at its spawn; adoption rides
    /// the normal apply path, whose per-adoption save is the
    /// persist-before-exit guarantee. A miss stays a fresh-open like any
    /// other. `store` is resolved by the caller
    /// ([`kommand0_core::codex_sessions_dir`]); tests pass a temp store.
    fn sweep_codex_captures(&mut self, store: &std::path::Path) {
        let mut captures: Vec<(String, String, String, Instant)> = Vec::new();
        for (ws_id, sessions) in &self.embedded {
            let Some(ws) = self.workspaces.iter().find(|w| &w.id == ws_id) else {
                continue; // workspace gone: nothing to adopt into
            };
            for tab in &sessions.tabs {
                // Still on its sentinel? An adopted entry's bare part is a
                // valid resume target; a sentinel's never is (the same test
                // as the reap's forget arm).
                if tab.kind != TabKind::Codex
                    || tab
                        .kind
                        .resume_args(tab.id.strip_prefix(tab.kind.id_prefix()).unwrap_or(&tab.id))
                        .is_some()
                {
                    continue;
                }
                let Some(since) = tab.capture_since else {
                    continue; // resumed tab: no poller was armed (non-goal)
                };
                if let Some(uuid) = kommand0_core::latest_codex_rollout(
                    store,
                    std::path::Path::new(&ws.working_dir),
                    since,
                ) {
                    captures.push((
                        ws_id.clone(),
                        tab.id.clone(),
                        format!("codex:{uuid}"),
                        tab.spawned,
                    ));
                }
            }
        }
        for (ws_id, tab_id, captured, generation) in captures {
            self.apply_codex_capture(&ws_id, &tab_id, &captured, generation);
        }
    }

    /// The active session's pane for the selected workspace, if any.
    fn active_pane_mut(&mut self) -> Option<&mut pane::Pane> {
        let ws_id = self.selected_workspace()?.id.clone();
        self.embedded.get_mut(&ws_id)?.active_pane_mut()
    }

    /// The visible pane's `output_seq`: the selected workspace's active tab
    /// (immutable mirror of `active_pane_mut`'s lookup). The event loop's wake
    /// arm compares it against the last drawn value to tell visible output
    /// from background-only output, which needs no repaint.
    fn visible_pane_seq(&self) -> Option<u64> {
        let ws_id = &self.selected_workspace()?.id;
        Some(self.embedded.get(ws_id)?.active_tab()?.pane.output_seq())
    }

    /// Whether the visible pane is inside a synchronized-output frame.
    fn visible_pane_mid_frame(&self) -> bool {
        self.selected_workspace()
            .and_then(|w| self.embedded.get(&w.id)?.active_tab())
            .is_some_and(|t| t.pane.mid_frame())
    }

    /// Focus the embedded pane from a mouse gesture. Clearing the Ctrl+A
    /// prefix is part of the invariant — a half-typed prefix carried across a
    /// click would mis-fire on the next keystroke. Both mouse routes
    /// (click-to-focus and drag-selection) go through here.
    pub(crate) fn focus_embedded_by_click(&mut self) {
        self.focus = Focus::Embedded;
        self.prefix_armed = false;
    }

    /// Synthesize terminal focus for embedded children. A child is "focused"
    /// iff kommand0's own terminal has focus AND the embedded pane owns input
    /// AND it is the active tab of the selected workspace. Recompute-and-diff
    /// over every live tab, edge-triggered per pane (`Pane::sync_focus`), so
    /// calling this once per frame covers every transition — terminal
    /// focus, Tree<->Embedded switches, tab switches, workspace moves — with
    /// no per-site wiring. Overlays (help/palette/modal/diff) deliberately do
    /// NOT count as unfocus; wiring overlay state in here is the upgrade path
    /// if that ever matters.
    fn sync_focus_states(&mut self) {
        let focused_ws = (self.terminal_focused && self.focus == Focus::Embedded)
            .then(|| self.selected_workspace().map(|w| w.id.clone()))
            .flatten();
        for (ws_id, sessions) in self.embedded.iter_mut() {
            let active = sessions.active;
            for (idx, tab) in sessions.tabs.iter_mut().enumerate() {
                let focused = focused_ws.as_deref() == Some(ws_id.as_str()) && idx == active;
                tab.pane.sync_focus(focused);
            }
        }
    }

    /// How many of a workspace's session tabs are currently active (a Claude tab
    /// producing output, or a shell tab running a foreground command). Zero means
    /// idle; the row shows the count alongside the spinner when two or more.
    pub(crate) fn ws_active_tab_count(&self, ws_id: &str) -> usize {
        self.embedded
            .get(ws_id)
            .map(|s| {
                s.tabs
                    .iter()
                    .filter(|t| self.waiting_response.contains(&t.id))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Move the tree selection to a workspace row (if present).
    fn select_workspace_row(&mut self, ws_id: &str) {
        if let Some(i) = self
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Workspace { ws, .. } if ws.id == ws_id))
        {
            self.selected_index = i;
        }
    }

    /// Make a repo row visible + selected: clear any active filter (a filtered-
    /// out repo has no row), rebuild the tree, and select it. False for an
    /// unknown id.
    fn select_repo_row(&mut self, repo_id: &str) -> bool {
        if !self.repos.iter().any(|r| r.id == repo_id) {
            return false;
        }
        self.filter_query.clear();
        self.filter_input = false;
        self.rebuild_tree();
        if let Some(i) = self
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Repo { id, .. } if id == repo_id))
        {
            self.selected_index = i;
        }
        true
    }

    /// Select a workspace by id (if present in the tree) and open its sessions.
    fn embed_workspace_by_id(&mut self, ws_id: &str) {
        self.select_workspace_row(ws_id);
        self.toggle_embedded();
    }

    /// Build the palette entries: a jump-and-open for every workspace, then the
    /// actions you can run on each (open PR / clean up / archive·activate / new
    /// session), a merged-branch cleanup per repo, then a jump for each open
    /// session tab. Each entry's match text folds in a verb + the workspace
    /// name + branch + repo so any of them narrows (e.g. "pr foo", "clean",
    /// "tab 2").
    fn palette_candidates(&self) -> Vec<palette::Candidate> {
        use palette::{Candidate, PaletteAction};
        let repo_name = |repo_id: &str| {
            self.repos.iter().find(|r| r.id == repo_id).map(|r| r.name.clone()).unwrap_or_default()
        };
        let mut out: Vec<Candidate> = Vec::new();

        // 1) Jump-and-open per workspace — the primary entry, kept first so an
        //    empty query still reads like the original "go to workspace" list.
        for w in &self.workspaces {
            let repo = repo_name(&w.repo_id);
            let match_text = match &w.branch_name {
                Some(b) => format!("{} {} {}", w.name, b, repo),
                None => format!("{} {}", w.name, repo),
            };
            out.push(Candidate {
                label: w.name.clone(),
                detail: repo,
                match_text,
                action: PaletteAction::OpenWorkspace { ws_id: w.id.clone() },
            });
        }

        // 2) Actions, each tagged with a verb so typing it narrows to them.
        for w in &self.workspaces {
            let repo = repo_name(&w.repo_id);
            let mk = |verb: &str, label: String, action: PaletteAction| Candidate {
                label,
                detail: repo.clone(),
                match_text: format!("{verb} {} {}", w.name, repo),
                action,
            };
            out.push(mk(
                "clean up cleanup",
                format!("Clean up — {}", w.name),
                PaletteAction::Cleanup { ws_id: w.id.clone() },
            ));
            let (verb, label) = if w.active {
                ("archive", format!("Archive — {}", w.name))
            } else {
                ("activate archive", format!("Activate — {}", w.name))
            };
            out.push(mk(verb, label, PaletteAction::ArchiveToggle { ws_id: w.id.clone() }));
            out.push(mk(
                "new session",
                format!("New session — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Claude },
            ));
            out.push(mk(
                "new shell",
                format!("New shell — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Shell },
            ));
            out.push(mk(
                "new codex",
                format!("New codex — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Codex },
            ));
            out.push(mk(
                "new gemini",
                format!("New gemini — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Gemini },
            ));
            out.push(mk(
                "new opencode",
                format!("New opencode — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Opencode },
            ));
            out.push(mk(
                "new pi",
                format!("New pi — {}", w.name),
                PaletteAction::NewSession { ws_id: w.id.clone(), kind: TabKind::Pi },
            ));
        }

        // Repo-level cleanup; "branches" keeps it apart from the workspace clean-ups.
        for r in &self.repos {
            out.push(Candidate {
                label: format!("Clean up branches: {}", r.name),
                detail: "repo".to_string(),
                match_text: format!("clean up cleanup branches repo {}", r.name),
                action: PaletteAction::CleanupRepo { repo_id: r.id.clone() },
            });
        }

        // 3) Jump to a specific session tab of each currently-open workspace.
        for w in &self.workspaces {
            let Some(sessions) = self.embedded.get(&w.id) else {
                continue;
            };
            let repo = repo_name(&w.repo_id);
            for i in 0..sessions.tabs.len() {
                let n = i + 1;
                out.push(Candidate {
                    label: format!("Session {n} — {}", w.name),
                    detail: repo.clone(),
                    match_text: format!("session tab {n} {} {}", w.name, repo),
                    action: PaletteAction::JumpTab { ws_id: w.id.clone(), index: i },
                });
            }
        }

        // 4) Delete a profile (every enumerated profile except the TUI's
        //    own; empty under KOMMAND0_STATE_DIR, where no profiles tree
        //    exists).
        let profiles = AppState::list_profiles().unwrap_or_else(|e| {
            // Degrade to no entries, but leave a trace: a silently absent
            // action is indistinguishable from "no other profiles".
            tracing::warn!("couldn't enumerate profiles for the palette: {e}");
            Vec::new()
        });
        let own = self.profile_label.as_deref().unwrap_or(DEFAULT_PROFILE);
        out.extend(profile_delete_candidates(&profiles, own));

        // 5) Set either level's order outright. The keys cycle asc/desc/off;
        //    these jump straight to one mode, including back to manual.
        out.extend(sort_candidates());

        out
    }

    /// Run a chosen palette entry. Workspace-targeting actions first reveal +
    /// select the workspace so their feedback (PR progress, the cleanup
    /// confirmation, the new tab) lands on the right row even if it was hidden.
    fn dispatch_palette_action(&mut self, action: palette::PaletteAction) {
        use palette::PaletteAction::*;
        match action {
            OpenWorkspace { ws_id } => self.jump_to_workspace(&ws_id),
            Cleanup { ws_id } => {
                if self.reveal_workspace(&ws_id) {
                    self.cleanup_workspace_prompt(&ws_id);
                }
            }
            CleanupRepo { repo_id } => {
                if self.select_repo_row(&repo_id) {
                    self.repo_cleanup_requested(&repo_id);
                }
            }
            ArchiveToggle { ws_id } => self.archive_toggle(&ws_id),
            NewSession { ws_id, kind } => {
                if self.reveal_workspace(&ws_id) {
                    self.new_tab(kind, &ws_id);
                }
            }
            JumpTab { ws_id, index } => {
                if self.reveal_workspace(&ws_id) {
                    self.select_session_tab(&ws_id, index);
                }
            }
            SetSort { workspaces, mode } => self.set_sort(workspaces, mode),
            DeleteProfile { name } => {
                if self.profile_delete_inflight {
                    return;
                }
                // A one-shot small file read at user-action time (same class
                // as the synchronous state ops in key handling). A corrupt
                // target lands on the Err arm: the TUI is bail-only, the CLI
                // owns the --force recovery path.
                match AppState::profile_delete_preview(&name) {
                    Ok(s) => {
                        self.modal = modal::ModalState::ConfirmDelete {
                            target: profile_delete_target(name, s),
                        };
                    }
                    Err(e) => {
                        self.profile_notice =
                            Some((format!("Can't delete profile '{name}': {e}"), true));
                    }
                }
            }
        }
    }

    /// Jump to a workspace from the palette: make it visible (expanding its repo
    /// and clearing any active filter so its row is in the rebuilt tree), then
    /// open its embedded session. Works for any workspace, even one currently
    /// hidden under a collapsed repo.
    /// Make a workspace visible + selected: expand its repo, clear any active
    /// filter, rebuild the tree, and select its row. Returns false for an
    /// unknown id. Shared by the jump and by palette actions that target a
    /// workspace which may be hidden under a collapsed repo or a filter.
    fn reveal_workspace(&mut self, ws_id: &str) -> bool {
        let Some(repo_id) =
            self.workspaces.iter().find(|w| w.id == ws_id).map(|w| w.repo_id.clone())
        else {
            return false; // unknown workspace
        };
        self.expanded.insert(repo_id);
        self.filter_query.clear();
        self.filter_input = false;
        self.rebuild_tree();
        self.select_workspace_row(ws_id);
        true
    }

    fn jump_to_workspace(&mut self, ws_id: &str) {
        if self.reveal_workspace(ws_id) {
            self.toggle_embedded();
        }
    }

    /// Reveal + open the next (`forward`) or previous workspace flagged "needs
    /// you", scanning from the current selection and wrapping. No-op when nothing
    /// is waiting. Opening the session clears its attention, so repeated presses
    /// cycle through every waiting workspace.
    fn jump_to_waiting(&mut self, forward: bool) {
        let n = self.workspaces.len();
        if n == 0 {
            return;
        }
        let cur = self
            .selected_workspace()
            .and_then(|sel| self.workspaces.iter().position(|w| w.id == sel.id));
        let target = (1..=n).find_map(|step| {
            let idx = match cur {
                Some(c) if forward => (c + step) % n,
                Some(c) => (c + n - step) % n, // backward, wrapping
                None => step - 1,              // no selection: scan from the top
            };
            let w = &self.workspaces[idx];
            self.ws_needs_attention(&w.id).then(|| w.id.clone())
        });
        if let Some(id) = target {
            self.jump_to_workspace(&id);
        }
    }

    /// Archive an active workspace, or re-activate an archived one (the `A`
    /// action and the palette share this). Keeps the row selected across the
    /// rebuild.
    fn archive_toggle(&mut self, ws_id: &str) {
        if self.refuse_busy(ws_id, "archive") {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id).cloned() else {
            return;
        };
        let res = if ws.active {
            self.state.archive_workspace(&ws.id)
        } else {
            self.state.activate_workspace(&ws.id)
        };
        if res.is_ok() {
            self.workspaces = self.state.workspaces.clone();
            self.rebuild_tree();
            self.select_workspace_row(&ws.id);
            self.clamp_selection();
        }
    }

    /// Select session tab `index` of a workspace and focus the embedded pane.
    fn select_session_tab(&mut self, ws_id: &str, index: usize) {
        self.select_workspace_row(ws_id);
        if let Some(sessions) = self.embedded.get_mut(ws_id) {
            sessions.select(index);
            self.focus = Focus::Embedded;
            self.prefix_armed = false;
        }
    }

    /// The selected workspace's session set, if it has live tabs.
    fn selected_sessions_mut(&mut self) -> Option<&mut WorkspaceSessions> {
        let ws_id = self.selected_workspace()?.id.clone();
        self.embedded.get_mut(&ws_id)
    }

    /// A horizontal-wheel tick (or Shift+vertical, for terminals that don't
    /// translate it) anywhere in the right pane switches the visible
    /// workspace's session tab. Whole right-pane rect on purpose (tab strip +
    /// border included; wheel-over-tab-strip is where the gesture is most
    /// expected). Returns whether the event was consumed.
    fn hscroll_switch_tab(&mut self, mouse: MouseEvent) -> bool {
        use ratatui::crossterm::event::MouseEventKind;
        // Trackpad windows: a tilt within TILT_SUPPRESS of a vertical tick is
        // diagonal drift (fingers never move purely vertically), and a swipe
        // emits a tick stream, so at most one switch per SWITCH_COOLDOWN. Both
        // are far below a deliberate gesture-to-gesture gap; discrete tilt-wheel
        // clicks are unaffected.
        const TILT_SUPPRESS: Duration = Duration::from_millis(200);
        const SWITCH_COOLDOWN: Duration = Duration::from_millis(200);
        let within = |at: Option<Instant>, window| at.is_some_and(|t| t.elapsed() < window);
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        let prev = match mouse.kind {
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                if within(self.last_vscroll_at, TILT_SUPPRESS) =>
            {
                // Consume the drift tick: switching is wrong mid-vscroll, and
                // forwarding it would jitter a mouse-mode child sideways.
                return mouse::contains(self.right_pane_area, mouse.column, mouse.row);
            }
            MouseEventKind::ScrollLeft => true,
            MouseEventKind::ScrollRight => false,
            MouseEventKind::ScrollUp if shift => true,
            MouseEventKind::ScrollDown if shift => false,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.last_vscroll_at = Some(Instant::now());
                return false;
            }
            _ => return false,
        };
        if !mouse::contains(self.right_pane_area, mouse.column, mouse.row) {
            return false;
        }
        if within(self.last_tab_switch_at, SWITCH_COOLDOWN) {
            return true;
        }
        // Consumed from here even with no sessions: reachable only via hover
        // (Embedded focus implies live tabs), where today's behavior is
        // forward-into-nothing, so consume-and-noop is observationally
        // identical and keeps the gesture single-sited.
        if let Some(s) = self.selected_sessions_mut() {
            if prev { s.prev() } else { s.next() }
            self.last_tab_switch_at = Some(Instant::now());
        }
        // A tab switch invalidates a lingering selection highlight and a
        // half-typed Ctrl+A prefix, matching the sibling switch routes: the
        // key route clears the selection in handle_key, the click route
        // clears the prefix in select_session_tab; the wheel route gets
        // neither, so both happen here.
        self.pane_selection = None;
        self.prefix_armed = false;
        true
    }

    /// Close the active session tab of the selected workspace: kill its pane
    /// off the loop, forget its persisted id, and re-focus the previous tab (or
    /// the tree when the last tab is gone).
    fn close_active_session(&mut self) {
        let Some(ws_id) = self.selected_workspace().map(|w| w.id.clone()) else {
            return;
        };
        let Some(sessions) = self.embedded.get_mut(&ws_id) else {
            return;
        };
        let Some(tab) = sessions.remove_tab(sessions.active) else {
            return;
        };
        let now_empty = sessions.tabs.is_empty();
        // Closing a tab forgets its persisted entry, whatever its kind: a Claude
        // id won't resume next time, a shell sentinel won't respawn.
        self.state.remove_embedded_session(&ws_id, &tab.id);
        self.save_state();
        if now_empty {
            self.embedded.remove(&ws_id);
            self.leave_to_tree();
        }
        self.spawn_teardown(vec![ws_id.clone()], vec![tab], None);
        // The session likely committed; refresh this workspace's branch status.
        self.status_checked.remove(&ws_id);
    }

    /// Detach the selected workspace's embedded panes (tmux prefix-d, and the
    /// tree's `x`): kill the processes to free their memory but keep the
    /// persisted session entries, so reopening restores every tab (Claude tabs
    /// resume their conversation, shell tabs respawn fresh; a mid-turn Claude is
    /// interrupted, only what it flushed resumes). Codex/opencode tabs are
    /// SIGTERMed first so a printed session id can be captured (see
    /// [`Self::capture_panes_on_teardown`]). The keep-the-ids counterpart
    /// of [`Self::close_active_session`].
    fn detach_selected_workspace(&mut self) {
        let Some(ws_id) = self.selected_workspace().map(|w| w.id.clone()) else {
            return;
        };
        self.capture_panes_on_teardown(Some(&ws_id));
        self.drop_panes(&ws_id);
        // Also flip a legacy `Running` stream session to Stopped: those are
        // never resurrected, so one left `Running` keeps a phantom "running"
        // tree icon until the next startup normalization.
        let legacy = self
            .state
            .find_session_by_workspace(&ws_id)
            .filter(|s| s.status == SessionStatus::Running)
            .map(|s| s.id.clone());
        if let Some(session_id) = legacy {
            let _ = self.state.update_session_status(&session_id, SessionStatus::Stopped);
        }
        self.leave_to_tree();
        // The sessions likely committed; refresh this workspace's branch status.
        self.status_checked.remove(&ws_id);
    }

    /// Open the Rename Session modal for the selected workspace's active tab,
    /// prefilled with its current title. Focus stays on the embedded pane (the
    /// modal renders over it and intercepts keys via the `!modal.is_active()`
    /// guards), so submitting/cancelling drops the user straight back in.
    fn open_rename_active_session(&mut self) {
        let Some(ws_id) = self.selected_workspace().map(|w| w.id.clone()) else {
            return;
        };
        let Some(session_id) = self
            .embedded
            .get(&ws_id)
            .and_then(|s| s.active_tab())
            .map(|t| t.id.clone())
        else {
            return;
        };
        let current = self
            .state
            .embedded_session_title(&ws_id, &session_id)
            .unwrap_or("")
            .to_string();
        let cursor = current.len();
        self.prefix_armed = false;
        self.modal = modal::ModalState::RenameSession {
            ws_id,
            session_id,
            input: current,
            cursor,
        };
    }

    /// Open a new tab of `kind` in the selected workspace; nothing without one.
    fn new_tab_for_selected(&mut self, kind: TabKind) {
        if let Some(ws_id) = self.selected_workspace().map(|w| w.id.clone()) {
            self.new_tab(kind, &ws_id);
        }
    }

    /// Open an additional tab of `kind` for a workspace (up to the shared cap,
    /// which counts a detached workspace's saved tabs) and focus it. A
    /// detached workspace gets its persisted tabs back first, so the new tab
    /// doesn't hide them.
    fn new_tab(&mut self, kind: TabKind, ws_id: &str) {
        if self.refuse_busy(ws_id, "new tab") {
            return;
        }
        self.select_workspace_row(ws_id);
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id).cloned() else {
            return;
        };
        // The cap counts the tabs a detached workspace would reopen, checked
        // before reopening them: a refused tab must not start them all in the
        // background. ponytail: counts saved entries, so one that would fail
        // to reopen still takes a slot; Enter reopens (dropping it) and frees
        // the room.
        let live = self.embedded.get(ws_id).map(|s| s.tabs.len());
        let count = live.unwrap_or_else(|| self.state.embedded_session_ids(ws_id).len());
        if count >= MAX_SESSION_TABS {
            let msg = if live.is_some() {
                format!("Maximum {MAX_SESSION_TABS} session tabs reached.")
            } else {
                format!("Maximum {MAX_SESSION_TABS} session tabs saved: open the workspace and close one first.")
            };
            self.embed_error = Some((ws_id.to_string(), msg));
            return;
        }
        // Cleared BEFORE the spawns so opening a tab drops a stale error without
        // swallowing a reopen or persist-failure warning a spawn may set.
        self.embed_error = None;
        if live.is_none() {
            self.reopen_persisted_tabs(ws_id, &ws.working_dir, &ws.name);
        }
        if self.spawn_tab(kind, ws_id, &ws.working_dir, &ws.name, None) {
            self.focus = Focus::Embedded;
        }
    }

    /// Forward a key to the active session of the selected workspace.
    /// Returns false when there is no pane to forward to.
    fn forward_to_embedded(&mut self, key: KeyEvent) -> bool {
        match self.active_pane_mut() {
            Some(pane) => {
                let _ = pane.send_key(key);
                true
            }
            None => false,
        }
    }

    /// Forward a mouse event to the visible embedded pane (the selected
    /// workspace's active tab), translated into the pane's inner coordinate
    /// space. Reached while the pane is focused AND from tree-focused
    /// hover-scroll, so it must not assume `Focus::Embedded`. The pane only
    /// acts on it if claude enabled mouse reporting. Events outside the pane's
    /// inner area are ignored (so a click on the border/tree can't strand the
    /// pane).
    ///
    /// Known limitation: a drag/release that leaves the pane is dropped rather
    /// than clamped to the edge, so a selection started inside and released
    /// outside isn't delivered to claude. Recoverable by clicking inside again.
    fn forward_mouse_to_embedded(&mut self, mouse: MouseEvent) {
        let Some((col, row)) = translate_mouse(self.right_pane_area, mouse.column, mouse.row)
        else {
            return;
        };
        if let Some(pane) = self.active_pane_mut() {
            pane.send_mouse(mouse.kind, mouse.modifiers, col, row);
        }
    }

    /// Handle a mouse event while an embedded pane is focused: a left-click on a
    /// session tab / `[+]` drives kommand0; everything else is forwarded to the
    /// active session (translated to its coords).
    fn handle_embedded_mouse(&mut self, mouse: MouseEvent) {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        // ponytail: deliberately hijacks ScrollLeft/Right (and Shift+wheel)
        // from a focused mouse-mode child (encode_mouse SGR buttons 66/67):
        // claude has no horizontal-scroll UI. Gate the helper on wants_mouse()
        // if a horizontal-scrolling child ever matters.
        if self.hscroll_switch_tab(mouse) {
            return;
        }
        match mouse.kind {
            MouseEventKind::Moved => {
                // Keep mouse_pos current so tab hover styling works in Embedded mode.
                self.mouse_pos = Some((mouse.column, mouse.row));
                self.forward_mouse_to_embedded(mouse);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // A click in the tree pane (including the empty space below the
                // rows) focuses it — the mirror of clicking the content pane to
                // focus claude — except on a running workspace's row, which
                // hands focus straight to that session. Delegate to the tree
                // handler for focus + select.
                if buttons::is_hovered(Some((mouse.column, mouse.row)), self.pane_areas.tree) {
                    mouse::handle_mouse(self, mouse);
                    return;
                }
                let pos = Some((mouse.column, mouse.row));
                let tab_action = self.hit_regions.iter().find_map(|r| {
                    if buttons::is_hovered(pos, r.area)
                        && matches!(
                            r.action,
                            buttons::HitAction::SelectSessionTab { .. }
                                | buttons::HitAction::NewSessionTab { .. }
                        )
                    {
                        Some(r.action.clone())
                    } else {
                        None
                    }
                });
                match tab_action {
                    Some(action) => self.pending_button_action = Some(action),
                    None => self.forward_mouse_to_embedded(mouse),
                }
            }
            _ => self.forward_mouse_to_embedded(mouse),
        }
    }

    /// Shared guards for adopting a captured session id in place of a tab's
    /// persisted entry, used by the reap's exit-hint capture, the teardown
    /// capture, and the codex early-capture events. Rejects: a self-replace
    /// (a reopened captured id re-printing itself needs no write, and a
    /// replace would trip `replace_embedded_session`'s old == new
    /// debug_assert); a workspace that no longer exists (the replace's
    /// absent-old append fallback would orphan an entry); a captured id
    /// already persisted in the workspace (a duplicate breaks the id-keyed
    /// restore/remove invariants); and a tab entry no longer present (the
    /// tab was closed/forgotten, so a late async capture must not resurrect
    /// it via that same append fallback). `from_grid` marks a hint scanned
    /// off a pane's grid (the reap and the teardown capture); those
    /// additionally refuse to replace a codex entry that is already
    /// resume-eligible: the existing id is store-verified (early capture /
    /// quit sweep) and codex never re-keys a live session, so conversation
    /// text that happens to render `codex resume <uuid>` must not override
    /// it. Store-sourced codex captures (`from_grid == false`) and opencode
    /// grid hints stay adoptable over an eligible entry: opencode's exit
    /// hint is its only authoritative source and legitimately changes when
    /// the user switches sessions in-tab. On pass the entry is replaced in
    /// its slot (order and the user's tab title survive); the CALLER saves
    /// state.
    fn adopt_captured_hint(
        &mut self,
        ws_id: &str,
        tab_id: &str,
        captured: &str,
        from_grid: bool,
    ) -> bool {
        if captured == tab_id || !self.workspaces.iter().any(|w| w.id == ws_id) {
            return false;
        }
        if from_grid && TabKind::from_session_id(tab_id) == TabKind::Codex {
            let bare = tab_id.strip_prefix(TabKind::Codex.id_prefix()).unwrap_or(tab_id);
            if TabKind::Codex.resume_args(bare).is_some() {
                return false; // never downgrade a store-verified codex id
            }
        }
        let ids = self.state.embedded_session_ids(ws_id);
        if ids.iter().any(|id| id == captured) || !ids.iter().any(|id| id == tab_id) {
            return false;
        }
        self.state.replace_embedded_session(ws_id, tab_id, captured);
        true
    }

    /// The event loop's 50 ms tick. Returns whether the screen changed, so an
    /// idle tick draws nothing.
    fn tick(&mut self, now: Instant) -> bool {
        let before = self.tick_view();
        // Reap embedded panes whose claude exited (leaves Embedded focus).
        self.reap_embedded(now);
        // Refresh per-pane activity so the tree spinner reflects which
        // sessions are currently producing output.
        self.update_pane_activity(now);
        for (ws_id, s) in &self.embedded {
            if s.tabs.iter().any(|t| self.waiting_response.contains(&t.id)) {
                self.status_active.insert(ws_id.clone());
            }
        }
        // Advance spinner animation (every 5th tick = ~250ms at 50ms interval)
        self.tick_counter = self.tick_counter.wrapping_add(1);
        let spun = self.tick_counter.is_multiple_of(5);
        if spun {
            self.spinner_tick = (self.spinner_tick + 1) % 10;
        }
        // Frames no longer come every tick, so focus is synced here too.
        self.sync_focus_states();
        // Git status (off-loop) for the workspaces that are due.
        self.reap_teardowns();
        self.dispatch_branch_status(now);
        // Periodic PR/CI-status refresh (off-loop, slow interval: it's a
        // network call per repo). It looks PRs up by each worktree's live HEAD
        // branch, so it waits out an in-flight status pass, and the first one
        // waits until every worktree row has had its status checked.
        let first_ready = self.last_pr_status_refresh.is_some()
            || self
                .workspaces
                .iter()
                .filter(|w| w.worktree_path.is_some() && !self.delete_inflight.contains(&w.id))
                .all(|w| self.status_checked.contains_key(&w.id));
        if !self.status_inflight
            && first_ready
            && self
                .last_pr_status_refresh
                .is_none_or(|t| now.duration_since(t) >= PR_STATUS_REFRESH_INTERVAL)
        {
            self.last_pr_status_refresh = Some(now);
            self.request_pr_status_refresh();
        }
        before != self.tick_view() || (spun && self.spinner_visible())
    }

    fn tick_view(&self) -> TickView {
        let mut tabs: Vec<(String, Vec<String>, usize)> = self
            .embedded
            .iter()
            .map(|(ws_id, s)| {
                (ws_id.clone(), s.tabs.iter().map(|t| t.id.clone()).collect(), s.active)
            })
            .collect();
        tabs.sort();
        TickView {
            focus: self.focus,
            waiting: self.waiting_response.clone(),
            attention: self.attention.clone(),
            tabs,
            embed_error: self.embed_error.clone(),
            selection: self.pane_selection.is_some(),
        }
    }

    /// Whether a spinner may be on screen, so its advance needs a redraw. A new
    /// spinner must be added here, or it freezes while nothing else changes.
    fn spinner_visible(&self) -> bool {
        !self.waiting_response.is_empty()
            || !self.cleanup_inflight.is_empty()
            || self.repo_cleanup_inflight.is_some()
            || !self.delete_inflight.is_empty()
    }

    /// The hit region under the pointer, by the last render: a pointer move
    /// only changes the screen when this changes (hover styling).
    fn hovered_region(&self) -> Option<usize> {
        self.hit_regions.iter().position(|r| buttons::is_hovered(self.mouse_pos, r.area))
    }

    /// Drop session tabs whose child has exited, and whole workspaces that were
    /// deleted. Applies the per-tab resume-failure net, keeps the active tab
    /// stable by identity, and leaves Embedded focus if the selected workspace
    /// emptied. The dropped tabs are killed off the loop.
    fn reap_embedded(&mut self, now: Instant) {
        // One pass: collect exited tabs (with the signal-vs-exit distinction in
        // `code`) and live resumed tabs that are showing claude's resume-miss
        // error — claude prints it and STAYS ALIVE, so the exit-code net alone
        // would never see it and the dead id would never be cleared (every reopen
        // would re-resume the same gone session).
        // (ws_id, tab_id, was_resume, spawned, exit code, kind, exit hint)
        type Exited = (String, String, bool, Instant, Option<i32>, TabKind, Option<String>);
        let mut exited: Vec<Exited> = Vec::new();
        let mut resume_missed: Vec<(String, String)> = Vec::new();
        // The miss scan is paced (see RESUME_MISS_SCAN_EVERY); exit reaping
        // below stays per-tick.
        let scan_misses =
            now.saturating_duration_since(self.last_resume_scan) >= RESUME_MISS_SCAN_EVERY;
        if scan_misses {
            self.last_resume_scan = now;
        }
        for (ws_id, sessions) in self.embedded.iter_mut() {
            for tab in sessions.tabs.iter_mut() {
                if let Some(code) = tab.pane.try_wait() {
                    // The exit hint lives in the child's FINAL output chunk,
                    // and try_wait can report the exit before the reader
                    // thread has parsed that chunk into the grid. Reader EOF
                    // arrives only once the child exited AND the PTY was
                    // fully read (see Pane::reader_finished), so defer a
                    // capture kind's reap until the reader finishes, bounded
                    // by a grace from the first observed exit so a
                    // pathological never-finishing reader can't pin a dead
                    // tab forever. The other kinds keep their per-tick reap
                    // latency; a deferred tab is reaped on a later tick.
                    if tab.kind.captures_exit_hint() && !tab.pane.reader_finished() {
                        let seen = *tab.exit_seen.get_or_insert(now);
                        if now.saturating_duration_since(seen) < EXIT_DRAIN_GRACE {
                            continue;
                        }
                    }
                    // The session id the tool printed at close, if any (None
                    // for non-capture kinds). Scanned only off a DRAINED
                    // grid: when the grace above expires with the reader
                    // still running, the partial grid can hold a truncated
                    // yet shape-valid token, and a partial hint must never
                    // be adopted (the teardown capture applies the same
                    // policy); the tab is then reaped hint-less, forget/keep
                    // per the kind rules below. One full-grid serialization
                    // per tab EXIT, not per tick, so the miss-scan pacing
                    // concern doesn't apply here.
                    let hint = tab
                        .pane
                        .reader_finished()
                        .then(|| tab.kind.capture_exit_hint(&tab.pane.live_contents()))
                        .flatten();
                    exited.push((
                        ws_id.clone(),
                        tab.id.clone(),
                        tab.was_resume,
                        tab.spawned,
                        code,
                        tab.kind,
                        hint,
                    ));
                } else if scan_misses
                    && tab.kind == TabKind::Claude
                    && tab.was_resume
                    && now.saturating_duration_since(tab.spawned) < RESUME_CHECK_WINDOW
                {
                    // The marker is claude's text, so the scan is claude-only
                    // (which also skips full-grid serialization of the other
                    // kinds' panes); a failed resume of any other resumable
                    // kind rides the fast-exit net above. Require BOTH the
                    // marker and this tab's (random uuid) session id, so a
                    // resumed conversation that merely mentions the phrase
                    // can't be mistaken for a real miss. live_contents: the
                    // scan reads the real screen, not a scrolled-back view.
                    let screen = tab.pane.live_contents();
                    if screen.contains(RESUME_MISS_MARKER) && screen.contains(&tab.id) {
                        resume_missed.push((ws_id.clone(), tab.id.clone()));
                    }
                }
            }
        }

        // Resume failures: a resumed tab that exited fast non-zero, OR one still
        // alive showing the resume-miss marker. Auto-heal each by replacing the
        // gone session with a fresh one of the SAME kind in the SAME tab slot
        // (the replacement gets a new id, so the retain pass below leaves it
        // alone). If the fresh spawn also fails, fall back to dropping the tab
        // with the reopen message.
        let mut failed_resume: Vec<(String, String, TabKind)> = exited
            .iter()
            .filter(|(_, _, was_resume, spawned, code, _, _)| resume_failed(*spawned, *was_resume, now, *code))
            .map(|(ws, tab, .., kind, _)| (ws.clone(), tab.clone(), *kind))
            .collect();
        failed_resume.extend(
            resume_missed
                .iter()
                .cloned()
                .map(|(ws, tab)| (ws, tab, TabKind::Claude)),
        );
        for (ws_id, tab_id, kind) in &failed_resume {
            let ws_dir = self
                .workspaces
                .iter()
                .find(|w| &w.id == ws_id)
                .map(|w| w.working_dir.clone());
            match ws_dir {
                Some(dir) if self.heal_resume(*kind, ws_id, tab_id, &dir, now) => {}
                _ => {
                    // Couldn't start a fresh session — forget the id and drop the
                    // stuck/dead tab; the message tells the user to reopen.
                    self.state.remove_embedded_session(ws_id, tab_id);
                    self.save_state();
                    self.embed_error = Some((ws_id.clone(), RESUME_FAIL_MSG.to_string()));
                }
            }
        }

        // Capture-or-forget for exited tabs, skipping any healed by the
        // resume-failure net above: their entry was already replaced (or
        // removed), so a write here would ghost-append next to the fresh
        // slot. A capture kind that printed its session id at close adopts
        // it in place of its entry (slot order and the user's tab title
        // survive; reopen resumes it). Without a usable hint, a tab whose
        // entry can't resume anything (a shell the user `exit`ed, a capture
        // kind still on its tab- sentinel) is gone for good: forget its
        // persisted entry so reopen doesn't respawn a tab the user ended.
        // Resume-eligible entries keep their id (an exited conversation
        // resumes later). Owned set (not &String): the save_state below
        // needs &mut self.
        let live_ws: HashSet<String> = self.workspaces.iter().map(|w| w.id.clone()).collect();
        let mut changed = false;
        for (ws_id, tab_id, was_resume, spawned, code, kind, hint) in &exited {
            if resume_failed(*spawned, *was_resume, now, *code) {
                continue; // healed above
            }
            match hint.as_deref() {
                // A reopened captured id whose close re-prints the same id:
                // keep the entry with no write (a replace would trip its
                // old == new debug_assert). Everything else routes through
                // the shared adopt guards; a rejected hint (duplicate slot,
                // entry/workspace gone, a codex grid hint over a
                // store-verified id) falls through like a no-hint exit.
                Some(captured) if captured == tab_id => {}
                Some(captured) if self.adopt_captured_hint(ws_id, tab_id, captured, true) => {
                    changed = true;
                }
                // Forget only what can't resume: a non-resumable tab whose
                // entry is no resume target either (a shell the user exited,
                // a capture kind still on its tab- sentinel) is gone for
                // good. A capture-kind entry already carrying a captured id
                // (early store capture) survives a hint-less exit exactly
                // like an exited claude tab: the session resumes on reopen.
                _ if !kind.resumable()
                    && kind
                        .resume_args(tab_id.strip_prefix(kind.id_prefix()).unwrap_or(tab_id))
                        .is_none() =>
                {
                    self.state.remove_embedded_session(ws_id, tab_id);
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            self.save_state();
        }

        let dead: HashSet<(String, String)> = exited
            .into_iter()
            .map(|(ws, tab, ..)| (ws, tab))
            .chain(resume_missed)
            .collect();
        let mut remove_ws: Vec<String> = Vec::new();
        // Killed off the loop: a resume-miss tab (a failed heal's too) is alive.
        let mut doomed: Vec<(String, Vec<SessionTab>)> = Vec::new();
        for (ws_id, sessions) in self.embedded.iter_mut() {
            if !live_ws.contains(ws_id) {
                remove_ws.push(ws_id.clone()); // workspace was deleted
                doomed.push((ws_id.clone(), std::mem::take(&mut sessions.tabs)));
                continue;
            }
            // Drop dead tabs, then rebase `active` to the same tab by identity (a
            // saturating clamp would silently focus a different session).
            let active_id = sessions.tabs.get(sessions.active).map(|t| t.id.clone());
            let (dead_tabs, live): (Vec<SessionTab>, Vec<SessionTab>) =
                std::mem::take(&mut sessions.tabs)
                    .into_iter()
                    .partition(|t| dead.contains(&(ws_id.clone(), t.id.clone())));
            sessions.tabs = live;
            if !dead_tabs.is_empty() {
                doomed.push((ws_id.clone(), dead_tabs));
            }
            if sessions.tabs.is_empty() {
                remove_ws.push(ws_id.clone());
            } else {
                sessions.active = active_id
                    .and_then(|id| sessions.tabs.iter().position(|t| t.id == id))
                    .unwrap_or_else(|| sessions.active.min(sessions.tabs.len() - 1));
            }
        }
        for ws_id in &remove_ws {
            self.embedded.remove(ws_id);
        }
        for (ws_id, tabs) in doomed {
            self.spawn_teardown(vec![ws_id], tabs, None);
        }
        // Dropped tabs/workspaces shift what renders where — a stale highlight
        // must not land on the neighbor tab.
        if !dead.is_empty() || !remove_ws.is_empty() {
            self.pane_selection = None;
        }
        // Nor an armed prefix on a sibling tab: in the pane, `x` would close
        // whichever tab took the dead one's place. Only the selected
        // workspace's tabs matter (every prefix action targets it), and only
        // in the pane: from the tree `x` does nothing and the tab keys that do
        // act (`r`, the switches) show their target and are undone easily,
        // while dropping the prefix there would run the next key as a tree
        // command (`x` detaching the workspace, `d` deleting it).
        let sel = self.selected_workspace().map(|w| w.id.clone());
        if self.focus == Focus::Embedded && sel.is_some_and(|s| dead.iter().any(|(w, _)| *w == s)) {
            self.prefix_armed = false;
        }
        if self.focus == Focus::Embedded {
            let gone = self
                .selected_workspace()
                .map(|w| !self.embedded.contains_key(&w.id))
                .unwrap_or(true);
            if gone {
                self.leave_to_tree();
            }
        }
    }

    /// Refresh `waiting_response` (the activity-spinner set): output deltas
    /// across all tabs via [`Self::apply_pane_activity`], then
    /// [`Self::apply_shell_busy`] overrides shell tabs by their PTY foreground
    /// process group. Called every tick.
    fn update_pane_activity(&mut self, now: Instant) {
        let seqs: Vec<(String, u64, Option<Instant>)> = self
            .embedded
            .values()
            .flat_map(|s| {
                s.tabs
                    .iter()
                    .map(|t| (t.id.clone(), t.pane.output_seq(), t.pane.last_input_at()))
            })
            .collect();
        self.apply_pane_activity(now, &seqs);
        // Shell tabs report activity by their PTY foreground process group (a
        // command is running) gated on recent output, so a streaming build spins
        // but a quiet foreground process (an open editor/pager) decays to idle.
        // Claude tabs keep the output-based signal above (claude streams as it works).
        let shell_busy: Vec<(String, Option<bool>)> = self
            .embedded
            .values()
            .flat_map(|s| {
                s.tabs
                    .iter()
                    .filter(|t| t.kind == TabKind::Shell)
                    .map(|t| (t.id.clone(), t.pane.foreground_busy()))
            })
            .collect();
        self.apply_shell_busy(now, &shell_busy);
        // Keep the on-screen session marked seen, then latch any others that went
        // quiet with unseen output. Order matters: clear before latching so the
        // session you're watching is never flagged.
        self.mark_active_viewed();
        let seq_pairs: Vec<(String, u64)> = seqs
            .iter()
            .map(|(id, seq, _)| (id.clone(), *seq))
            .collect();
        let newly_waiting = self.recompute_attention(now, &seq_pairs);
        if !newly_waiting.is_empty() {
            self.notify_newly_waiting(&newly_waiting);
        }
    }

    /// Fire bell/desktop notifications for sessions that just entered "needs
    /// you" (the rising edge from [`Self::recompute_attention`]), per the
    /// configured `notify_mode`. A no-op when notifications are off, so tests and
    /// the default install stay silent.
    fn notify_newly_waiting(&self, session_ids: &[String]) {
        // The bell needs no name — ring it as soon as any session newly needs
        // you (robust even if the workspace-name lookup below comes up empty).
        if self.notify_mode.wants_bell() {
            notify::ring_bell(&mut std::io::stdout());
        }
        if !self.notify_mode.wants_desktop() {
            return;
        }
        // Desktop notifications name the workspace(s) that went quiet, deduped
        // (a workspace with two tabs going quiet at once still alerts once).
        let mut names: Vec<String> = Vec::new();
        for (ws_id, sessions) in &self.embedded {
            if !sessions.tabs.iter().any(|t| session_ids.contains(&t.id)) {
                continue;
            }
            let Some(ws) = self.workspaces.iter().find(|w| &w.id == ws_id) else {
                continue;
            };
            if !names.contains(&ws.name) {
                names.push(ws.name.clone());
            }
        }
        for name in &names {
            let body = format!("{name} is waiting");
            if let Some((prog, args)) = notify::desktop_command("kommand0", &body) {
                // Fire-and-forget on a detached thread that waits on (reaps) the
                // short-lived notifier so it can't block the loop or zombie; a
                // missing notifier (e.g. no `notify-send`) is silently ignored.
                std::thread::spawn(move || {
                    let _ = std::process::Command::new(prog)
                        .args(args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                });
            }
        }
    }

    /// Mark the currently-viewed session (the focused workspace's active tab) as
    /// seen up to its latest output, and clear any pending attention on it. Runs
    /// every frame (before draw) and every tick, so a session you're looking at
    /// never raises the "needs you" flag.
    pub(crate) fn mark_active_viewed(&mut self) {
        if self.focus != Focus::Embedded {
            return;
        }
        let Some(ws_id) = self.selected_workspace().map(|w| w.id.clone()) else {
            return;
        };
        let Some((id, seq)) = self
            .embedded
            .get(&ws_id)
            .and_then(|s| s.active_tab())
            .map(|t| (t.id.clone(), t.pane.output_seq()))
        else {
            return;
        };
        self.viewed_seq.insert(id.clone(), seq);
        self.attention.remove(&id);
    }

    /// Latch sessions that produced unseen output and have since gone quiet. A
    /// latched session stays flagged until viewed (or its pane disappears), so a
    /// mid-turn tool pause that later resumes can't strobe the indicator.
    /// Returns the session ids that *newly* entered the "needs you" set on this
    /// pass (the rising edge) — used to fire one-shot attention notifications.
    fn recompute_attention(&mut self, now: Instant, seqs: &[(String, u64)]) -> Vec<String> {
        // Only flag "needs you" once a session has been genuinely idle a while,
        // not on a brief mid-turn pause. Kept above ACTIVE_WINDOW so the spinner
        // has faded first (no overlap between "working" and "needs you").
        const ATTENTION_SETTLE: Duration = Duration::from_millis(3000);
        let mut newly = Vec::new();
        for (id, seq) in seqs {
            let seen = self.viewed_seq.get(id).copied().unwrap_or(0);
            let unseen = *seq > seen;
            let settled = self
                .last_output_at
                .get(id)
                .is_some_and(|t| now.duration_since(*t) >= ATTENTION_SETTLE);
            // `insert` returns true only on the rising edge; the latch keeps a
            // session flagged after that, so a notification fires at most once.
            if unseen && settled && self.attention.insert(id.clone()) {
                newly.push(id.clone());
            }
        }
        // Forget sessions whose pane is gone (closed/healed-to-a-new-id).
        let live: HashSet<&str> = seqs.iter().map(|(id, _)| id.as_str()).collect();
        self.viewed_seq.retain(|id, _| live.contains(id.as_str()));
        self.attention.retain(|id| live.contains(id.as_str()));
        newly
    }

    /// Keep every live embedded pane sized to the visible content area — not just
    /// the one on screen — so switching tabs or workspaces is instant and a
    /// terminal resize reaches the background panes too. `Pane::resize` is a
    /// no-op (no PTY resize, no SIGWINCH) when the size is unchanged, so calling
    /// this every frame only does work on an actual resize.
    pub(crate) fn resize_embedded_panes(&mut self, content: ratatui::layout::Rect) {
        for sessions in self.embedded.values_mut() {
            for tab in sessions.tabs.iter_mut() {
                let _ = tab.pane.resize(content.height, content.width);
            }
        }
    }

    /// Capture session ids from capture-kind (codex/opencode) panes before a
    /// teardown that kills live panes while keeping their entries (quit,
    /// detach, the Stop button, workspace cleanup): SIGTERM them (opencode
    /// prints its resumable session id on SIGTERM; codex prints nothing but
    /// the signal is a bounded courtesy), wait ONE shared grace for their
    /// readers to drain, scan the drained grids with the same exit-hint
    /// capture the reap uses, and persist any adoption immediately (at quit
    /// nothing else saves state after the event loop breaks). `only_ws`
    /// scopes it to one workspace; `None` covers all (quit). Already-exited
    /// capture-kind panes are scanned too (the user exited opencode and quit
    /// before the reap's drain-defer fired). With no capture-kind tabs in
    /// scope this returns immediately, so claude/shell-only teardowns stay
    /// instant; the worst case adds [`TEARDOWN_CAPTURE_GRACE`] once.
    fn capture_panes_on_teardown(&mut self, only_ws: Option<&str>) {
        self.capture_panes_on_teardown_for(|ws_id| only_ws.is_none_or(|w| w == ws_id));
    }

    /// [`Self::capture_panes_on_teardown`] over an arbitrary workspace set (the
    /// routed repo cleanup pays the grace once for all of them).
    // ponytail: runs on the loop, up to TEARDOWN_CAPTURE_GRACE (1.5s), only when
    // codex or opencode tabs are in scope. Upgrade: SIGTERM and drain in the
    // teardown job, then send each hint back to adopt_captured_hint.
    fn capture_panes_on_teardown_for(&mut self, in_scope: impl Fn(&str) -> bool) {
        let mut targets = 0usize;
        for (ws_id, sessions) in self.embedded.iter_mut() {
            if !in_scope(ws_id) {
                continue;
            }
            for tab in sessions.tabs.iter_mut() {
                if !tab.kind.captures_exit_hint() {
                    continue;
                }
                targets += 1;
                tab.pane.signal_term(); // no-op on an already-exited child
            }
        }
        if targets == 0 {
            return;
        }
        // Reader EOF means the exit hint's final chunk is on the grid (see
        // Pane::reader_finished). A SIGTERM-ignoring child never EOFs; the
        // deadline bounds the wait and its (possibly truncated) grid is
        // simply not scanned: a partial hint must never be adopted.
        let deadline = Instant::now() + TEARDOWN_CAPTURE_GRACE;
        loop {
            let all_drained = self
                .embedded
                .iter()
                .filter(|(ws_id, _)| in_scope(ws_id))
                .flat_map(|(_, s)| s.tabs.iter())
                .filter(|t| t.kind.captures_exit_hint())
                .all(|t| t.pane.reader_finished());
            if all_drained || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let captures: Vec<(String, String, String)> = self
            .embedded
            .iter()
            .filter(|(ws_id, _)| in_scope(ws_id))
            .flat_map(|(ws_id, s)| {
                s.tabs
                    .iter()
                    .filter(|t| t.kind.captures_exit_hint() && t.pane.reader_finished())
                    .filter_map(|t| {
                        t.kind
                            .capture_exit_hint(&t.pane.live_contents())
                            .map(|hint| (ws_id.clone(), t.id.clone(), hint))
                    })
            })
            .collect();
        let mut changed = false;
        for (ws_id, tab_id, hint) in &captures {
            if self.adopt_captured_hint(ws_id, tab_id, hint, true) {
                changed = true;
            }
        }
        if changed {
            self.save_state();
        }
    }

    /// Tear down every embedded pane at quit, in ONE shared grace (see
    /// [`pane::terminate_all`]). Capture-kind panes get the SIGTERM exit-hint
    /// capture first (see [`Self::capture_panes_on_teardown`]), which also
    /// persists state: nothing else saves after the event loop breaks. The
    /// tabs stay in `embedded` for the quit-time codex sweep.
    fn shutdown_panes(&mut self) {
        self.capture_panes_on_teardown(None);
        let mut panes: Vec<&mut pane::Pane> = self
            .embedded
            .values_mut()
            .flat_map(|s| s.tabs.iter_mut().map(|t| &mut t.pane))
            .collect();
        pane::terminate_all(&mut panes);
    }

    /// Kill `tabs` on a background thread, then run `then` (a worktree
    /// removal) on a thread of its own. A teardown first waits for earlier ones
    /// sharing a workspace id, so a detach's panes are dead before a cleanup
    /// removes their cwd. Kill threads are joined at quit, `then` is not. A
    /// [`SendOnDrop`] guard moved into `then` still reports if the kill panics.
    fn spawn_teardown(
        &mut self,
        ws_ids: Vec<String>,
        tabs: Vec<SessionTab>,
        then: Option<Box<dyn FnOnce() + Send>>,
    ) {
        if tabs.is_empty() && then.is_none() {
            return;
        }
        self.reap_teardowns();
        let (earlier, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.teardowns)
            .into_iter()
            .partition(|(ids, _)| ids.iter().any(|id| ws_ids.contains(id)));
        self.teardowns = rest;
        if tabs.is_empty() && earlier.is_empty() {
            if let Some(then) = then {
                std::thread::spawn(then);
            }
            return;
        }
        // The joined handles leave `teardowns`, so this one stands in for
        // their workspaces too.
        let mut ids = ws_ids;
        ids.extend(earlier.iter().flat_map(|(e, _)| e.iter().cloned()));
        ids.sort();
        ids.dedup();
        let handle = std::thread::spawn(move || {
            for (_, h) in earlier {
                let _ = h.join();
            }
            kill_tabs(tabs);
            if let Some(then) = then {
                std::thread::spawn(then);
            }
        });
        self.teardowns.push((ids, handle));
    }

    /// Take a workspace's tabs out of `embedded` and kill them off the loop.
    fn drop_panes(&mut self, ws_id: &str) {
        if let Some(sessions) = self.embedded.remove(ws_id) {
            self.spawn_teardown(vec![ws_id.to_string()], sessions.tabs, None);
        }
    }

    /// Wait for every kill thread [`Self::spawn_teardown`] started.
    fn join_teardowns(&mut self) {
        for (_, handle) in self.teardowns.drain(..) {
            let _ = handle.join();
        }
    }

    /// Drop the finished kill threads. Their workspaces' git status is due
    /// again: a dying session's last writes can land after the status check
    /// its close or detach asked for.
    fn reap_teardowns(&mut self) {
        self.teardowns.retain(|(ids, h)| {
            let done = h.is_finished();
            if done {
                for id in ids {
                    self.status_checked.remove(id);
                }
            }
            !done
        });
    }

    /// Kick off an off-loop git-status pass over the worktree rows that are due
    /// (see [`status_due`]): every urgent row plus the
    /// [`STATUS_BACKGROUND_PER_PASS`] longest-unchecked background ones. A no-op
    /// while a pass runs or when the channel isn't wired. Rows are stamped here,
    /// at dispatch, so an explicit refresh during a pass still gets its check.
    fn dispatch_branch_status(&mut self, now: Instant) {
        if self.status_inflight {
            return;
        }
        let Some(tx) = self.status_tx.clone() else {
            return; // not wired (e.g. unit tests drive the cache directly)
        };
        let interval = self
            .config
            .status_refresh_secs
            // Floor at 1s so a mis-set 0 can't thrash a git subprocess every tick.
            .map(|s| Duration::from_secs(s.max(1)))
            .unwrap_or(STATUS_REFRESH_INTERVAL);
        let selected = self.selected_workspace().map(|w| w.id.as_str());
        let mut due: Vec<(u8, Option<Instant>, String, String)> = Vec::new();
        // Only workspaces with their own worktree/branch: a fallback workspace's
        // working_dir is the shared repo root, whose status the UI never shows.
        // A row being deleted is skipped: its worktree is on its way out.
        for w in self
            .workspaces
            .iter()
            .filter(|w| w.worktree_path.is_some() && !self.delete_inflight.contains(&w.id))
        {
            let checked = self.status_checked.get(&w.id).copied();
            let active = self.status_active.contains(&w.id)
                || self.embedded.get(&w.id).is_some_and(|s| {
                    s.tabs.iter().any(|t| {
                        t.pane.last_input_at().is_some_and(|i| checked.is_none_or(|c| i > c))
                    })
                });
            let age = checked.map(|c| now.saturating_duration_since(c));
            if let Some(prio) = status_due(age, interval, active, selected == Some(w.id.as_str())) {
                due.push((prio, checked, w.id.clone(), w.working_dir.clone()));
            }
        }
        // Urgent first, then the longest unchecked (never-checked first).
        due.sort_by_key(|&(prio, checked, ..)| (prio, checked));
        let urgent = due.iter().filter(|d| d.0 == 0).count();
        due.truncate(urgent + STATUS_BACKGROUND_PER_PASS);
        if due.is_empty() {
            return;
        }
        for (_, _, id, _) in &due {
            self.status_checked.insert(id.clone(), now);
            self.status_active.remove(id);
        }
        self.status_inflight = true;
        std::thread::spawn(move || {
            // The guard sends `payload` on drop (including on panic) so the
            // event loop always clears `status_inflight`.
            let mut guard = SendOnDrop {
                tx,
                payload: Some(Vec::new()),
            };
            let results = guard.payload.as_mut().expect("payload present until drop");
            for (_, _, id, dir) in due {
                results.push((id, kommand0_core::branch_status(&dir)));
            }
        });
    }

    /// Merge a finished pass into the cache (`Some` inserts, `None` removes),
    /// then prune the cache and the stamps to the live worktree rows, so a row
    /// deleted mid-pass doesn't come back. Returns whether the cache changed.
    fn apply_branch_status(&mut self, results: StatusMsg) -> bool {
        let before = self.branch_status.clone();
        for (id, status) in results {
            if let Some(s) = status {
                self.branch_status.insert(id, s);
            } else {
                self.branch_status.remove(&id);
            }
        }
        let live: HashSet<&str> = self
            .workspaces
            .iter()
            .filter(|w| w.worktree_path.is_some())
            .map(|w| w.id.as_str())
            .collect();
        self.branch_status.retain(|id, _| live.contains(id.as_str()));
        self.status_checked.retain(|id, _| live.contains(id.as_str()));
        self.status_active.retain(|id| live.contains(id.as_str()));
        self.branch_status != before
    }

    /// Kick off an off-loop PR/CI-status refresh (no-op if one is running or the
    /// channel isn't wired). Runs one [`kommand0_core::pr_statuses`] per repo, then
    /// matches each worktree-backed workspace's `branch_name` against that repo's
    /// `headRefName` → PrStatus map. Sends the whole `ws_id` → PrStatus map back;
    /// the event loop replaces the cache wholesale (deleted workspaces / closed
    /// PRs drop out on the next refresh).
    fn request_pr_status_refresh(&mut self) {
        if self.pr_status_inflight {
            return;
        }
        let Some(tx) = self.pr_status_tx.clone() else {
            return; // not wired (e.g. unit tests drive the cache directly)
        };
        // Group workspaces by their repo's path (one `gh pr list` per repo).
        // Only own-branch workspaces have a PR to look up.
        // Look the PR up by the worktree's live HEAD branch first (a session may
        // have switched branches inside the worktree), then the stored one.
        let mut by_repo: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
        for w in &self.workspaces {
            if w.worktree_path.is_none() {
                continue;
            }
            let live = self.branch_status.get(&w.id).and_then(|s| s.branch.clone());
            let mut branches: Vec<String> = live.into_iter().chain(w.branch_name.clone()).collect();
            branches.dedup();
            if branches.is_empty() {
                continue;
            }
            let Some(repo) = self.repos.iter().find(|r| r.id == w.repo_id) else {
                continue;
            };
            by_repo
                .entry(repo.path.clone())
                .or_default()
                .push((w.id.clone(), branches));
        }
        if by_repo.is_empty() {
            // No own-branch workspaces to query — drop any stale entries (e.g.
            // after the last workspace was deleted) instead of caching forever.
            self.pr_status.clear();
            return;
        }
        self.pr_status_inflight = true;
        std::thread::spawn(move || {
            // The guard sends `payload` on drop (including on panic) so the
            // event loop always clears `pr_status_inflight`.
            let mut guard = SendOnDrop {
                tx,
                payload: Some(HashMap::new()),
            };
            let map = guard.payload.as_mut().expect("payload present until drop");
            for (repo_path, workspaces) in by_repo {
                let wanted: Vec<String> = workspaces.iter().flat_map(|(_, b)| b.iter().cloned()).collect();
                let prs = kommand0_core::pr_statuses(&repo_path, &wanted);
                for (ws_id, branches) in workspaces {
                    if let Some(status) = branches.iter().find_map(|b| prs.get(b)) {
                        map.insert(ws_id, status.clone());
                    }
                }
            }
        });
    }

    /// Reopen the Add Workspace modal with what was typed and why no
    /// workspace was made. `branch` is the typed Branch field (the
    /// explicit-branch path keeps it; the others pass it blank).
    fn reopen_add_workspace(
        &mut self,
        repo_id: String,
        repo_name: String,
        input: String,
        branch: String,
        error: String,
    ) {
        self.modal = modal::ModalState::AddWorkspace {
            repo_id,
            repo_name,
            input,
            cursor: 0,
            branch,
            branch_cursor: 0,
            field: modal::AddWorkspaceField::Name,
            error: Some(error),
        };
    }

    /// Why a create, or a branch fetch or issue lookup (each ends in one),
    /// into `repo_id` must wait: one create at a time, none while a fetch or
    /// lookup runs, none into a repo being deleted.
    fn create_refusal(&self, repo_id: &str) -> Option<&'static str> {
        // How long an issue-resolve worker counts as running. It expires so a
        // worker that never replies can't wedge the feature for the session:
        // every bounded call on the path has landed well inside this.
        const ISSUE_WORKER_MAX: Duration = Duration::from_secs(180);
        if self.create.is_some() {
            Some("a workspace is still being created; wait for it to finish")
        } else if self.issue_worker_started.is_some_and(|t| t.elapsed() < ISSUE_WORKER_MAX) {
            Some("a branch fetch or issue lookup is still running; wait for it to finish")
        } else if self.delete_inflight.contains(repo_id) {
            Some("this repo is being deleted")
        } else {
            None
        }
    }

    /// Create a workspace from the Add Workspace flow: resolve and validate
    /// here, make the git worktree on a worker behind the Creating note, adopt
    /// it in [`Self::finish_create`]. `input` and `branch` are what was typed,
    /// restored with the reason when the create is refused or fails while
    /// the note is up. Inline when the channel isn't wired (unit tests).
    fn start_create(
        &mut self,
        repo_id: String,
        input: String,
        branch: String,
        name: Option<String>,
        from_branch: Option<String>,
        notice: Option<String>,
    ) {
        let repo_name =
            self.repos.iter().find(|r| r.id == repo_id).map(|r| r.name.clone()).unwrap_or_default();
        if let Some(reason) = self.create_refusal(&repo_id) {
            self.reopen_add_workspace(repo_id, repo_name, input, branch, reason.to_string());
            return;
        }
        let resolved =
            self.state.resolve_new_workspace(name.as_deref(), &repo_id, from_branch.as_deref());
        let (repo, ws_name, taken) = match resolved {
            Ok(r) => r,
            Err(e) => {
                self.reopen_add_workspace(repo_id, repo_name, input, branch, e.to_string());
                return;
            }
        };
        self.modal = modal::ModalState::CreatingWorkspace { repo_name: repo_name.clone() };
        self.create = Some(Creating { repo_id, repo_name, input, branch, notice });
        let base = AppState::state_dir();
        let make = move || {
            AppState::make_workspace(&repo, &ws_name, &base, from_branch.as_deref(), true, &taken)
                .map_err(|e| e.to_string())
        };
        let Some(tx) = self.create_tx.clone() else {
            self.finish_create(make());
            return;
        };
        std::thread::spawn(move || {
            let mut guard = SendOnDrop {
                tx,
                payload: Some(Err("the workspace create was interrupted".to_string())),
            };
            guard.payload = Some(make());
        });
    }

    /// The create's worker reported. A made workspace is adopted and saved
    /// whether or not the Creating note still waits, and its notice shown,
    /// naming a post-checkout hook that failed. A failure reopens Add
    /// Workspace while the note waits; after Esc it is an error notice, and
    /// whatever modal is up now stays.
    fn finish_create(&mut self, result: CreateMsg) {
        let Some(c) = self.create.take() else {
            tracing::warn!("a workspace create reported, but none was running; ignored");
            return;
        };
        let waiting = matches!(self.modal, modal::ModalState::CreatingWorkspace { .. });
        if waiting {
            self.modal = modal::ModalState::None;
        }
        let adopted = result.and_then(|(ws, hook_error)| {
            let made_at = ws.worktree_path.clone();
            let made = made_at.clone().unwrap_or_else(|| ws.name.clone());
            let hook_note = hook_error.map(|line| {
                format!("created {}, but its post-checkout hook failed: {line}", ws.name)
            });
            let base = AppState::state_dir();
            self.state.insert_workspace(ws, &base).map(|()| (made, hook_note)).map_err(|e| match made_at {
                Some(p) => format!(
                    "the worktree was made at {p}, but the workspace couldn't be added: {e}; \
                     the worktree was left there"
                ),
                None => format!("the workspace couldn't be added: {e}"),
            })
        });
        match adopted {
            Ok((made, hook_note)) => {
                let saved = self.persist_state();
                self.workspaces = self.state.workspaces.clone();
                self.expanded.insert(c.repo_id);
                // Keep the cursor on its row: under a name or newest-first sort
                // the new workspace can land above it, and from the embedded
                // pane the cursor is the shown session. The new row was never
                // checked, so its branch status is due at once.
                self.rebuild_tree_keeping_selection();
                if let Err(e) = saved {
                    tracing::warn!("failed to persist state: {e:#}");
                    let msg = format!("created {made} but couldn't save it: {e:#}");
                    self.profile_notice = Some((msg, true));
                } else {
                    let notes: Vec<String> = c.notice.into_iter().chain(hook_note).collect();
                    if !notes.is_empty() {
                        self.profile_notice = Some((notes.join("; "), false));
                    }
                }
            }
            Err(e) if waiting => {
                self.reopen_add_workspace(c.repo_id, c.repo_name, c.input, c.branch, e);
            }
            Err(e) => {
                tracing::warn!("creating a workspace in {}: {e}", c.repo_name);
                let msg = format!("Couldn't create the workspace in {}: {e}", c.repo_name);
                self.profile_notice = Some((msg, true));
            }
        }
    }

    /// Open the Add Repository modal (tree `a`, pane `Ctrl+A a`, the `+` button).
    fn open_add_repo_modal(&mut self) {
        self.modal = modal::ModalState::AddRepo {
            input: String::new(),
            cursor: 0,
            error: None,
            completions: Vec::new(),
            completion_index: None,
        };
    }

    /// Open the Add Workspace modal for a repo (tree `w`, pane `Ctrl+A w`, the
    /// repo row's `+` button).
    fn open_add_workspace_modal(&mut self, repo_id: String, repo_name: String) {
        self.modal = modal::ModalState::AddWorkspace {
            repo_id,
            repo_name,
            input: String::new(),
            cursor: 0,
            branch: String::new(),
            branch_cursor: 0,
            field: modal::AddWorkspaceField::Name,
            error: None,
        };
    }

    /// Open the Add Workspace modal for the selected row's repo (a repo header
    /// or any of its workspaces); a hint row is a no-op. From the embedded
    /// pane the selected row is the shown workspace, so it targets that repo.
    fn open_add_workspace_modal_for_selection(&mut self) {
        let repo_info = match self.tree_items.get(self.selected_index) {
            Some(TreeNode::Repo { id, name, .. }) => Some((id.clone(), name.clone())),
            Some(TreeNode::Workspace { ws, repo_name }) => {
                Some((ws.repo_id.clone(), repo_name.clone()))
            }
            _ => None,
        };
        if let Some((repo_id, repo_name)) = repo_info {
            self.open_add_workspace_modal(repo_id, repo_name);
        }
    }

    /// Open the review-diff dialog for a workspace: the PR-style
    /// `git diff <default>...HEAD` of its worktree (committed changes only), as a
    /// collapsible file tree + per-file diff. git runs on a worker; the dialog
    /// says "Loading diff…" until [`Self::finish_diff`] fills it.
    fn open_diff(&mut self, ws_id: &str) {
        if self.refuse_busy(ws_id, "review diff") {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) else {
            return;
        };
        // First, so a reply for an earlier open can't land in this one.
        self.diff_seq += 1;
        self.show_diff = true;
        self.diff_focus = DiffFocus::Files;
        self.diff_files.clear();
        // Rows index into `diff_files`: stale ones would render against the
        // cleared files.
        self.diff_rows.clear();
        self.diff_expanded.clear();
        self.diff_selected = 0;
        self.diff_list_scroll = 0;
        self.diff_scroll = 0;
        self.diff_note.clear();
        // The overlay and the tree share `pending_g`; a half-typed `gg` in the
        // tree must not complete as the overlay's jump-to-first (and vice-versa).
        self.pending_g = false;
        // Own-branch workspaces only: a fallback workspace's `working_dir` is the
        // shared repo root, not a branch to review (mirrors branch_status, which
        // gates on `worktree_path`).
        let Some(worktree) = ws.worktree_path.clone() else {
            self.diff_title = ws.name.clone();
            self.diff_note = "This workspace has no branch to review.".to_string();
            return;
        };
        self.diff_title = match &ws.branch_name {
            Some(b) => format!("{} ({b})", ws.name),
            None => ws.name.clone(),
        };
        self.diff_note = "Loading diff…".to_string();
        let Some(tx) = self.diff_tx.clone() else {
            return; // not wired (unit tests)
        };
        let seq = self.diff_seq;
        std::thread::spawn(move || {
            let mut guard = SendOnDrop { tx, payload: Some((seq, None)) };
            guard.payload = Some((seq, kommand0_core::diff_files_vs_default_branch(&worktree)));
        });
    }

    /// A diff worker replied: fill the dialog if it is still open on that
    /// request, else drop the reply.
    fn finish_diff(&mut self, req: u64, files: Option<Vec<kommand0_core::FileDiff>>) {
        if !self.show_diff || req != self.diff_seq {
            return;
        }
        // Distinguish "couldn't compute" (not a repo / base unresolved → None)
        // from a genuinely-empty diff (Some(empty)); both leave no rows, but the
        // note the left pane shows differs.
        let Some(files) = files else {
            self.diff_note = "Couldn't compute a diff: not a git repo.".to_string();
            return;
        };
        self.diff_files = files;
        self.diff_note = if self.diff_files.is_empty() {
            "No committed changes on this branch vs the default branch.".to_string()
        } else {
            String::new()
        };
        // Default to every folder expanded, then flatten to the visible rows and
        // land the selection on the first File row (so the right pane shows a diff).
        for path in self.diff_files.iter().map(|f| f.path.clone()).collect::<Vec<_>>() {
            for parent in folder_prefixes(&path) {
                self.diff_expanded.insert(parent);
            }
        }
        self.rebuild_diff_rows();
        self.diff_selected = self
            .diff_rows
            .iter()
            .position(|r| matches!(r, DiffRow::File { .. }))
            .unwrap_or(0);
    }

    /// Flatten `diff_files` paths into the visible `diff_rows`: nested folders (in
    /// sorted order, one row each, hidden under a collapsed ancestor) and their
    /// files. Mirrors `rebuild_tree`. Clamps `diff_selected` into the new range.
    pub(crate) fn rebuild_diff_rows(&mut self) {
        self.diff_rows.clear();
        // Sort file indices by path so folders/files come out in a stable order.
        let mut order: Vec<usize> = (0..self.diff_files.len()).collect();
        order.sort_by(|&a, &b| self.diff_files[a].path.cmp(&self.diff_files[b].path));

        // Track which folder paths we've already emitted a row for.
        let mut seen_folders: HashSet<String> = HashSet::new();
        for idx in order {
            let path = &self.diff_files[idx].path;
            let comps: Vec<&str> = path.split('/').collect();
            // Emit any not-yet-seen ancestor folders, deepest last, skipping the
            // subtree of a collapsed folder.
            let mut prefix = String::new();
            let mut hidden = false;
            for comp in &comps[..comps.len().saturating_sub(1)] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(comp);
                let depth = prefix.matches('/').count() as u16;
                if !seen_folders.contains(&prefix) {
                    seen_folders.insert(prefix.clone());
                    if !hidden {
                        self.diff_rows.push(DiffRow::Folder {
                            path: prefix.clone(),
                            name: (*comp).to_string(),
                            depth,
                        });
                    }
                }
                // A collapsed folder hides everything below it (still records the
                // ancestors as "seen" so the loop doesn't re-emit them elsewhere).
                if !self.diff_expanded.contains(&prefix) {
                    hidden = true;
                }
            }
            if !hidden {
                let depth = (comps.len() - 1) as u16;
                self.diff_rows.push(DiffRow::File {
                    file_idx: idx,
                    name: (*comps.last().unwrap()).to_string(),
                    depth,
                });
            }
        }
        if self.diff_selected >= self.diff_rows.len() {
            self.diff_selected = self.diff_rows.len().saturating_sub(1);
        }
    }

    /// Reset the right-pane scroll to the top when the selected row is a File (it
    /// now shows that file from the start). A no-op on a Folder selection.
    fn diff_reset_body_scroll_if_file(&mut self) {
        if matches!(self.diff_rows.get(self.diff_selected), Some(DiffRow::File { .. })) {
            self.diff_scroll = 0;
        }
    }

    fn diff_toggle_focus(&mut self) {
        // Switching panes abandons any half-typed `gg` (shared with the tree).
        self.pending_g = false;
        self.diff_focus = match self.diff_focus {
            DiffFocus::Files => DiffFocus::Diff,
            DiffFocus::Diff => DiffFocus::Files,
        };
    }

    /// Move the file-tree selection by `delta` (clamped, no wrap). Landing on a
    /// File resets the diff scroll so the right pane shows it from the top.
    fn diff_select_move(&mut self, delta: i32) {
        if self.diff_rows.is_empty() {
            return;
        }
        let last = self.diff_rows.len() as i32 - 1;
        let next = (self.diff_selected as i32 + delta).clamp(0, last);
        self.diff_selected = next as usize;
        self.diff_reset_body_scroll_if_file();
    }

    fn diff_select_first(&mut self) {
        self.diff_selected = 0;
        self.diff_reset_body_scroll_if_file();
    }

    fn diff_select_last(&mut self) {
        self.diff_selected = self.diff_rows.len().saturating_sub(1);
        self.diff_reset_body_scroll_if_file();
    }

    /// `l`/`Right`/`Enter`: on a Folder, expand it; on a File, move focus to the
    /// diff pane.
    fn diff_expand_or_enter(&mut self) {
        match self.diff_rows.get(self.diff_selected) {
            Some(DiffRow::Folder { path, .. }) => {
                let path = path.clone();
                if self.diff_expanded.insert(path) {
                    self.rebuild_diff_rows();
                }
            }
            Some(DiffRow::File { .. }) => self.diff_focus = DiffFocus::Diff,
            None => {}
        }
    }

    /// `h`/`Left`: collapse an expanded Folder; otherwise select the parent folder
    /// row (the nearest shallower Folder above the selection).
    fn diff_collapse_or_parent(&mut self) {
        match self.diff_rows.get(self.diff_selected) {
            Some(DiffRow::Folder { path, .. }) if self.diff_expanded.contains(path) => {
                let path = path.clone();
                self.diff_expanded.remove(&path);
                self.rebuild_diff_rows();
            }
            Some(row) => {
                let depth = match row {
                    DiffRow::Folder { depth, .. } | DiffRow::File { depth, .. } => *depth,
                };
                if depth > 0 {
                    // Walk up to the nearest folder with a smaller depth.
                    for i in (0..self.diff_selected).rev() {
                        if let DiffRow::Folder { depth: d, .. } = self.diff_rows[i]
                            && d < depth
                        {
                            self.diff_selected = i;
                            self.diff_reset_body_scroll_if_file();
                            break;
                        }
                    }
                }
            }
            None => {}
        }
    }

    /// Handle a click at `(col, row)` inside the diff dialog. A click in the file
    /// list selects/toggles a row; a click in the diff body focuses that pane.
    /// Returns whether the click landed on the dialog.
    fn diff_handle_click(&mut self, col: u16, row: u16) -> bool {
        if mouse::contains(self.diff_list_area, col, row) {
            let clicked =
                row.saturating_sub(self.diff_list_area.y) as usize + self.diff_list_scroll as usize;
            if clicked < self.diff_rows.len() {
                self.diff_selected = clicked;
                self.diff_focus = DiffFocus::Files;
                match &self.diff_rows[clicked] {
                    DiffRow::Folder { path, .. } => {
                        let path = path.clone();
                        if !self.diff_expanded.remove(&path) {
                            self.diff_expanded.insert(path);
                        }
                        self.rebuild_diff_rows();
                    }
                    DiffRow::File { .. } => self.diff_scroll = 0,
                }
            }
            return true;
        }
        if mouse::contains(self.diff_body_area, col, row) {
            self.diff_focus = DiffFocus::Diff;
            return true;
        }
        false
    }

    /// Handle a scroll-wheel event inside the diff dialog: over the body it scrolls
    /// the diff, over the list it moves the selection. Returns whether it landed.
    fn diff_handle_scroll(&mut self, col: u16, row: u16, up: bool) -> bool {
        if mouse::contains(self.diff_body_area, col, row) {
            self.diff_scroll = if up {
                self.diff_scroll.saturating_sub(1)
            } else {
                self.diff_scroll.saturating_add(1)
            };
            return true;
        }
        if mouse::contains(self.diff_list_area, col, row) {
            self.diff_select_move(if up { -1 } else { 1 });
            return true;
        }
        false
    }

    /// Open the cleanup confirmation modal for a workspace (own-branch only),
    /// pre-filling the branch and any cached uncommitted/unpushed warnings.
    fn cleanup_workspace_prompt(&mut self, ws_id: &str) {
        if self.refuse_busy(ws_id, "cleanup") {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) else {
            return;
        };
        let (Some(_), Some(branch)) = (ws.worktree_path.as_ref(), ws.branch_name.clone()) else {
            return; // fallback workspace: nothing to clean up
        };
        let ws_name = ws.name.clone();
        let st = self.branch_status.get(ws_id);
        let dirty = st.map(|s| s.dirty).unwrap_or(false);
        let unpushed = st.map(|s| s.ahead > 0).unwrap_or(false);
        // The live HEAD the status saw (None when detached, so no hint then).
        let worktree_on = st.and_then(|s| s.branch.clone()).filter(|on| *on != branch);
        self.modal = modal::ModalState::ConfirmCleanup {
            ws_id: ws_id.to_string(),
            ws_name,
            branch,
            dirty,
            unpushed,
            worktree_on,
        };
    }

    /// Run the merged-workspace cleanup off the render loop (worktree removal +
    /// branch deletion happen in core, which enforces the safety guards). Tears
    /// down any live embedded pane first so its cwd isn't yanked out from under it.
    fn start_cleanup(&mut self, ws_id: &str) {
        self.start_cleanups(&[ws_id]);
    }

    /// [`Self::start_cleanup`] for a set: the workspaces that can start one
    /// (own-branch, repo known, not busy) get ONE shared pane-capture grace,
    /// then each is torn down and handed to its own worker.
    fn start_cleanups(&mut self, ids: &[&str]) {
        let Some(tx) = self.cleanup_tx.clone() else {
            return; // not wired (unit tests)
        };
        let targets: Vec<(String, String, String, String)> = ids
            .iter()
            .filter(|id| !self.row_busy(id))
            .filter_map(|id| {
                let ws = self.workspaces.iter().find(|w| w.id == *id)?;
                let repo = self.repos.iter().find(|r| r.id == ws.repo_id)?;
                Some((
                    ws.id.clone(),
                    ws.worktree_path.clone()?,
                    ws.branch_name.clone()?,
                    repo.path.clone(),
                ))
            })
            .collect();
        for id in ids {
            if targets.iter().all(|(t, ..)| t != *id) {
                tracing::warn!("cleanup: workspace {id} skipped (not cleanable now)");
            }
        }
        if targets.is_empty() {
            return; // never SIGTERM panes for a cleanup that will not start
        }
        // The panes die before the cleanup runs (see spawn_teardown), so a
        // worktree dir isn't removed while a claude is running inside it.
        // Capture first: on a cleanup FAILURE the workspace and its entries
        // survive, and a live codex/opencode session would otherwise be lost
        // while its entry persisted.
        self.capture_panes_on_teardown_for(|ws| targets.iter().any(|(id, ..)| id == ws));
        for (id, worktree, branch, repo) in targets {
            let tabs = self.embedded.remove(&id).map(|s| s.tabs).unwrap_or_default();
            self.cleanup_inflight.insert(id.clone());
            self.cleanup_result.remove(&id);
            let guard = SendOnDrop {
                tx: tx.clone(),
                payload: Some((id.clone(), Err("the cleanup was interrupted".to_string()))),
            };
            let config_path = self.config_path.clone();
            let ws_id = id.clone();
            let cleanup = move || {
                let mut guard = guard;
                // The file, not the startup snapshot: an edit applies to the next
                // cleanup, and an unparseable file blocks it rather than degrading.
                let result = Config::protected_branches_at(&config_path).and_then(|protected| {
                    kommand0_core::cleanup_merged_workspace(&repo, &worktree, &branch, &protected)
                });
                guard.payload = Some((ws_id, result));
            };
            self.spawn_teardown(vec![id], tabs, Some(Box::new(cleanup)));
        }
    }

    /// Whether an overlay (modal, palette, settings, help, diff) owns the screen.
    fn overlay_active(&self) -> bool {
        self.modal.is_active()
            || self.palette.is_some()
            || self.settings.is_some()
            || self.show_help
            || self.show_diff
    }

    /// Whether the tree owns the keyboard right now. The scan's result may open
    /// its modal only then: otherwise a keystroke meant for a pane, an overlay
    /// or the filter box would land in the new modal instead.
    fn can_open_repo_cleanup_modal(&self) -> bool {
        self.focus == Focus::Tree && !self.filter_input && !self.overlay_active()
    }

    /// `c` on a repo row: review this repo's parked plan, else start a scan.
    /// One scan/delete at a time; a parked plan for another repo is dropped.
    /// Nothing while the repo is being deleted.
    fn repo_cleanup_requested(&mut self, repo_id: &str) {
        if self.repo_cleanup_inflight.is_some() || self.delete_inflight.contains(repo_id) {
            return;
        }
        match self.repo_cleanup_pending.take() {
            Some((id, scan)) if id == repo_id => self.open_repo_cleanup_modal(id, scan),
            other => {
                // A dropped plan takes its "Press c to review" line with it.
                if let Some((other_id, _)) = other {
                    self.repo_cleanup_result.remove(&other_id);
                }
                self.start_repo_cleanup_scan(repo_id);
            }
        }
    }

    /// Scan the repo's local branches for merged ones off the render loop (local
    /// git after one fetch of the default branch) and route the verdicts against
    /// a snapshot of its workspaces.
    fn start_repo_cleanup_scan(&mut self, repo_id: &str) {
        let Some(path) = self.repos.iter().find(|r| r.id == repo_id).map(|r| r.path.clone())
        else {
            return;
        };
        let Some(tx) = self.repo_cleanup_tx.clone() else {
            return; // not wired (unit tests)
        };
        let workspaces: Vec<Workspace> =
            self.workspaces.iter().filter(|w| w.repo_id == repo_id).cloned().collect();
        let config_path = self.config_path.clone();
        self.repo_cleanup_inflight = Some(repo_id.to_string());
        self.repo_cleanup_result.remove(repo_id);
        let id = repo_id.to_string();
        std::thread::spawn(move || {
            let mut guard = SendOnDrop {
                tx,
                payload: Some(RepoCleanupMsg::Scanned(
                    id.clone(),
                    Err("the scan was interrupted".to_string()),
                )),
            };
            let result = Config::protected_branches_at(&config_path)
                .and_then(|protected| kommand0_core::scan_merged_branches(&path, &protected))
                .map(|scan| RepoScan {
                    items: kommand0_core::plan_repo_cleanup(scan.verdicts, &id, &workspaces),
                    notes: scan.notes,
                    base: scan.base,
                });
            guard.payload = Some(RepoCleanupMsg::Scanned(id, result));
        });
    }

    /// A scan landed. Nothing actionable: say so in the repo detail line. Else
    /// open the preview while the tree is idle, or park the plan and point at `c`.
    /// Core's notes ride along: a detail line each, or rows in the preview.
    fn on_repo_cleanup_scanned(
        &mut self,
        repo_id: String,
        result: Result<RepoScan, String>,
    ) {
        let scan = match result {
            Ok(scan) => scan,
            Err(e) => {
                // The pane may cut off its bottom; the log keeps it whole.
                tracing::warn!("repo cleanup failed: {e}");
                self.repo_cleanup_result.insert(repo_id, (format!("Cleanup failed: {e}"), true));
                return;
            }
        };
        // The pane may cut off the bottom; the log keeps every note whole.
        for note in &scan.notes {
            tracing::warn!("repo cleanup: {note}");
        }
        let with_notes = |line: String| ([vec![line], scan.notes.clone()].concat().join("\n"), false);
        let (deletes, routed, skipped) = repo_cleanup_counts(&scan.items);
        if deletes + routed == 0 {
            let line = with_notes(format!("Nothing to clean up ({skipped} skipped)"));
            self.repo_cleanup_result.insert(repo_id, line);
        } else if self.can_open_repo_cleanup_modal() {
            self.open_repo_cleanup_modal(repo_id, scan);
        } else {
            // The instruction first, in case the pane cuts off the bottom.
            let line = with_notes(format!(
                "Press c to review: {deletes} to delete, {routed} workspace(s)"
            ));
            self.repo_cleanup_result.insert(repo_id.clone(), line);
            self.repo_cleanup_pending = Some((repo_id, scan));
        }
    }

    /// Open the preview for a scanned plan. Rows are built now, not at scan
    /// time, so a parked plan shows the current dirty/unpushed/live markers.
    fn open_repo_cleanup_modal(&mut self, repo_id: String, scan: RepoScan) {
        let RepoScan { items, notes, base } = scan;
        self.repo_cleanup_result.remove(&repo_id);
        let repo_name = self
            .repos
            .iter()
            .find(|r| r.id == repo_id)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        let (deletes, routed, skipped) = repo_cleanup_counts(&items);
        let rows = items.iter().map(|item| self.repo_cleanup_row(item)).collect();
        let summary =
            format!("{deletes} to delete, {routed} via workspace cleanup, {skipped} skipped");
        self.modal = modal::ModalState::ConfirmRepoCleanup {
            repo_id,
            repo_name,
            summary,
            notes,
            rows,
            plan: items,
            base,
        };
    }

    fn repo_cleanup_row(&self, item: &RepoCleanupItem) -> modal::RepoCleanupRow {
        let action = match item {
            RepoCleanupItem::Delete { .. } => "delete".to_string(),
            RepoCleanupItem::Workspace { ws_id, .. } => {
                let name = self
                    .workspaces
                    .iter()
                    .find(|w| w.id == *ws_id)
                    .map(|w| w.name.as_str())
                    .unwrap_or("(unknown)");
                let mut action = format!("workspace {name}");
                if let Some(st) = self.branch_status.get(ws_id) {
                    if st.dirty {
                        action.push_str(" [dirty]");
                    }
                    if st.ahead > 0 {
                        action.push_str(" [unpushed]");
                    }
                }
                if self.embedded.contains_key(ws_id) {
                    action.push_str(" [live]");
                }
                action
            }
            RepoCleanupItem::Skip { reason, .. } => format!("skip: {reason}"),
        };
        modal::RepoCleanupRow { branch: item.branch().to_string(), action }
    }

    /// `y` in the preview: the workspace rows go through the workspace cleanup
    /// (one shared pane-capture grace for the set), the plain branches are
    /// deleted off the render loop (fast, but the loop never waits on git).
    fn confirm_repo_cleanup(
        &mut self,
        repo_id: String,
        plan: Vec<RepoCleanupItem>,
        base: kommand0_core::Base,
    ) {
        let mut skipped = 0usize;
        let routed: Vec<&str> = plan
            .iter()
            .filter_map(|item| match item {
                RepoCleanupItem::Workspace { ws_id, branch } => {
                    // The plan names the branch the row had at scan time; a
                    // cleanup that followed the worktree since re-pointed it,
                    // and the workspace cleanup reads the current one.
                    let current = self
                        .workspaces
                        .iter()
                        .find(|w| w.id == *ws_id)
                        .and_then(|w| w.branch_name.as_deref());
                    if current == Some(branch.as_str()) {
                        Some(ws_id.as_str())
                    } else {
                        tracing::warn!(
                            "repo cleanup: workspace {ws_id} no longer tracks {branch}; skipped, scan again"
                        );
                        skipped += 1;
                        None
                    }
                }
                _ => None,
            })
            .collect();
        self.start_cleanups(&routed);
        if skipped > 0 {
            // Shown now, next to the spinner; the delete phase appends it to its line.
            self.repo_cleanup_result
                .insert(repo_id.clone(), (format!("{skipped} skipped: scan again"), true));
        }
        let deletes = RepoCleanupItem::deletes(&plan);
        if deletes.is_empty() {
            return;
        }
        let Some(path) = self.repos.iter().find(|r| r.id == repo_id).map(|r| r.path.clone())
        else {
            return;
        };
        let Some(tx) = self.repo_cleanup_tx.clone() else {
            return; // not wired (unit tests)
        };
        self.repo_cleanup_inflight = Some(repo_id.clone());
        let config_path = self.config_path.clone();
        std::thread::spawn(move || {
            let mut guard = SendOnDrop {
                tx,
                payload: Some(RepoCleanupMsg::Scanned(
                    repo_id.clone(),
                    Err("the delete was interrupted".to_string()),
                )),
            };
            let deleted = Config::protected_branches_at(&config_path).and_then(|protected| {
                kommand0_core::delete_branches(&path, &deletes, &protected, &base)
            });
            guard.payload = Some(match deleted {
                Ok(results) => RepoCleanupMsg::Deleted(repo_id, results, skipped),
                Err(e) => RepoCleanupMsg::Scanned(repo_id, Err(e)),
            });
        });
    }

    /// The delete phase landed: one result line for the repo (the pane may
    /// cut off its bottom), with the confirm-time skip count appended; every
    /// failure also goes to the log in full.
    fn on_repo_cleanup_deleted(
        &mut self,
        repo_id: String,
        results: kommand0_core::BranchResults,
        skipped: usize,
    ) {
        let mut failed = Vec::new();
        for (branch, result) in &results {
            if let Err(e) = result {
                tracing::warn!("repo cleanup: {branch}: {e}");
                failed.push(format!("{branch} ({e})"));
            }
        }
        let total = results.len();
        let mut line = if !failed.is_empty() {
            format!(
                "Deleted {} of {total} branches; failed: {}",
                total - failed.len(),
                failed.join(", ")
            )
        } else if total == 1 {
            "Deleted 1 branch".to_string()
        } else {
            format!("Deleted {total} branches")
        };
        if skipped > 0 {
            line.push_str(&format!("; {skipped} skipped: scan again"));
        }
        self.repo_cleanup_result.insert(repo_id, (line, !failed.is_empty() || skipped > 0));
    }

    /// Whether a cleanup or a delete owns workspace `ws_id`'s row: its
    /// worktree may be on its way out, so nothing opens, cleans up or deletes
    /// it until that worker reports.
    fn row_busy(&self, ws_id: &str) -> bool {
        self.cleanup_inflight.contains(ws_id) || self.delete_inflight.contains(ws_id)
    }

    /// [`Self::row_busy`], logging the refused `action` (the pane already
    /// shows the spinner, so the refusal is silent on screen).
    fn refuse_busy(&self, ws_id: &str, action: &str) -> bool {
        let busy = self.row_busy(ws_id);
        if busy {
            tracing::info!("{action}: workspace {ws_id} is being cleaned up or deleted; ignored");
        }
        busy
    }

    /// Whether `d`/`D`/`[Delete]` on `ws_id` is refused (silently, with a log
    /// line): its row is busy ([`Self::row_busy`]), or a create is making a
    /// worktree in its repo, which the delete could take for its own (a case
    /// variant not adopted yet).
    fn workspace_delete_blocked(&self, ws_id: &str) -> bool {
        if self.refuse_busy(ws_id, "delete") {
            return true;
        }
        let creating = self.workspaces.iter().any(|w| {
            w.id == ws_id && self.create.as_ref().is_some_and(|c| c.repo_id == w.repo_id)
        });
        if creating {
            tracing::info!("delete: a workspace is being created in {ws_id}'s repo; ignored");
        }
        creating
    }

    /// Delete workspace `ws_id`: its panes die and its worktree is removed off
    /// the loop ([`Self::spawn_delete`]); the row stays, marked in
    /// `delete_inflight`, until the worker reports, so its name stays taken
    /// meanwhile. The one path behind `d`+`y`, `D` and the `[Delete]` button.
    /// Refused per [`Self::workspace_delete_blocked`]. A row already gone
    /// only has its panes killed.
    fn delete_workspace(&mut self, ws_id: &str) {
        if self.workspace_delete_blocked(ws_id) {
            return;
        }
        let tabs = self.embedded.remove(ws_id).map(|s| s.tabs).unwrap_or_default();
        let Some(ws) = self.state.workspaces.iter().find(|w| w.id == ws_id).cloned() else {
            self.spawn_teardown(vec![ws_id.to_string()], tabs, None);
            return;
        };
        self.delete_inflight.insert(ws_id.to_string());
        self.spawn_delete(Deleted::Workspace(ws_id.to_string()), vec![ws], tabs);
    }

    /// The repo-level twin of [`Self::workspace_delete_blocked`]: refused
    /// while the repo's own merged-branch scan or delete runs
    /// (`repo_cleanup_inflight`), while the repo is being deleted, while any
    /// of its rows is busy, or while a create targets it. Logs the refusal.
    fn repo_delete_blocked(&self, repo_id: &str) -> bool {
        let blocked = self.repo_cleanup_inflight.as_deref() == Some(repo_id)
            || self.delete_inflight.contains(repo_id)
            || self.workspaces.iter().any(|w| w.repo_id == repo_id && self.row_busy(&w.id))
            || self.create.as_ref().is_some_and(|c| c.repo_id == repo_id);
        if blocked {
            tracing::info!(
                "delete: repo {repo_id} has a cleanup, a delete or a create in flight; ignored"
            );
        }
        blocked
    }

    /// Delete repo `repo_id` with every row under it, as
    /// [`Self::delete_workspace`] does one row: the repo and its rows stay,
    /// marked, until every worktree removal reports. The one path behind
    /// `d`+`y`, `D` and `[Delete]` on a repo row. Refused per
    /// [`Self::repo_delete_blocked`]; a repo already gone only has its rows'
    /// panes killed.
    fn delete_repo(&mut self, repo_id: &str) {
        if self.repo_delete_blocked(repo_id) {
            return;
        }
        let rows: Vec<Workspace> =
            self.state.workspaces.iter().filter(|w| w.repo_id == repo_id).cloned().collect();
        let ids: Vec<String> = rows.iter().map(|w| w.id.clone()).collect();
        let tabs: Vec<SessionTab> =
            ids.iter().filter_map(|id| self.embedded.remove(id)).flat_map(|s| s.tabs).collect();
        if !self.state.repos.iter().any(|r| r.id == repo_id) {
            self.spawn_teardown(ids, tabs, None);
            return;
        }
        self.delete_inflight.insert(repo_id.to_string());
        self.delete_inflight.extend(ids);
        self.spawn_delete(Deleted::Repo(repo_id.to_string()), rows, tabs);
    }

    /// Kill `tabs`, then remove each row's worktree, guarded against every
    /// other row ([`AppState::remove_worktree_of`]), and report `target`'s
    /// outcome to [`Self::on_delete_done`]: over `delete_tx` (an interrupted
    /// worker still reports), or inline when it isn't wired (unit tests).
    fn spawn_delete(&mut self, target: Deleted, rows: Vec<Workspace>, tabs: Vec<SessionTab>) {
        let ids: Vec<String> = rows.iter().map(|w| w.id.clone()).collect();
        // A row another running delete is removing can't claim a dir either,
        // and may share it: the removal waits for that delete's kill too.
        let skip: Vec<String> = ids.iter().chain(&self.delete_inflight).cloned().collect();
        let waits_for = skip.clone();
        let held = self.state.worktree_rows_except(&skip);
        let base = AppState::state_dir();
        // The worker can't read state, so each row goes with its repo's path.
        // A row whose repo is gone has no worktree git could remove (as core).
        let jobs: Vec<(String, Workspace)> = rows
            .into_iter()
            .filter_map(|w| {
                let repo = self.state.repos.iter().find(|r| r.id == w.repo_id)?;
                Some((repo.path.clone(), w))
            })
            .collect();
        let remove = move || {
            let left: Vec<LeftWorktree> = jobs
                .iter()
                .filter_map(|(repo, w)| {
                    if let Some(wt) = &w.worktree_path {
                        tracing::info!("delete: removing worktree {wt}");
                    }
                    AppState::remove_worktree_of(repo, w, &base, &held, &skip).err()
                })
                .collect();
            if left.is_empty() { DeleteOutcome::Done } else { DeleteOutcome::Notes(left) }
        };
        let Some(tx) = self.delete_tx.clone() else {
            kill_tabs(tabs);
            let outcome = remove();
            self.on_delete_done(target, outcome);
            return;
        };
        let payload = Some((target.clone(), DeleteOutcome::Interrupted));
        let guard = SendOnDrop { tx, payload };
        let then = move || {
            let mut guard = guard;
            guard.payload = Some((target, remove()));
        };
        self.spawn_teardown(waits_for, tabs, Some(Box::new(then)));
    }

    /// A delete's worker reported. Interrupted: the rows stay listed (deleting
    /// them again finishes the job). Otherwise they are forgotten, and what a
    /// removal kept or left on disk is named in the notice, unless a kept dir
    /// is gone by now or its owner is being deleted too.
    fn on_delete_done(&mut self, target: Deleted, outcome: DeleteOutcome) {
        // Read while the rows are still here; a row already gone shows its id.
        let name = match &target {
            Deleted::Workspace(id) => {
                self.state.workspaces.iter().find(|w| w.id == *id).map_or(id, |w| &w.name)
            }
            Deleted::Repo(id) => {
                self.state.repos.iter().find(|r| r.id == *id).map_or(id, |r| &r.name)
            }
        }
        .clone();
        let mut left = match outcome {
            DeleteOutcome::Done => Vec::new(),
            DeleteOutcome::Notes(left) => left,
            DeleteOutcome::Interrupted => {
                match &target {
                    Deleted::Workspace(id) => {
                        self.delete_inflight.remove(id);
                    }
                    Deleted::Repo(id) => self.unmark_repo(id),
                }
                let msg = format!(
                    "Couldn't finish deleting {name}; it is still listed, delete it again"
                );
                self.profile_notice = Some((msg, true));
                return;
            }
        };
        // Drop a kept-dir note only on evidence it is stale: the dir is gone
        // (its owner's delete removed it), or the owner is a sibling row being
        // deleted now. An owner this state doesn't hold may well be live.
        let deleted = match &target {
            Deleted::Workspace(id) => self.state.workspaces.iter().find(|w| w.id == *id),
            Deleted::Repo(_) => None,
        };
        left.retain(|l| match l {
            LeftWorktree::Alias { path, owner } => {
                let owner_deleting = deleted.is_some_and(|d| {
                    self.state.workspaces.iter().any(|w| {
                        w.repo_id == d.repo_id
                            && w.name == *owner
                            && w.id != d.id
                            && self.delete_inflight.contains(&w.id)
                    })
                });
                std::path::Path::new(path).exists() && !owner_deleting
            }
            _ => true,
        });
        match &target {
            Deleted::Workspace(id) => self.forget_workspace(id),
            Deleted::Repo(id) => self.forget_repo(id),
        }
        if !left.is_empty() {
            // Only a failed removal is an error: a kept dir is kept on purpose.
            let failed = left.iter().any(|l| matches!(l, LeftWorktree::Failed { .. }));
            let notes: Vec<String> = left.iter().map(left_worktree_note).collect();
            let msg = format!("Deleted {name}, but {}", notes.join("; "));
            // A note never hides an unread error, such as another delete's failure.
            if failed || !self.profile_notice.as_ref().is_some_and(|(_, is_error)| *is_error) {
                self.profile_notice = Some((msg, failed));
            }
        }
    }

    /// Drop the row `ws_id` whose worktree is gone (a finished delete or a
    /// Removed cleanup), flip its legacy Running session and persist with ONE
    /// merge-aware save. The cursor stays on its item: a report can land long
    /// after the user moved on. No-op (beyond the mark) when the row is gone.
    fn forget_workspace(&mut self, ws_id: &str) {
        self.delete_inflight.remove(ws_id);
        let was_selected = self.selected_workspace().is_some_and(|w| w.id == ws_id);
        if self.state.take_workspace(ws_id).is_none() {
            return;
        }
        if let Some(sid) = self
            .state
            .find_session_by_workspace(ws_id)
            .filter(|s| s.status == SessionStatus::Running)
            .map(|s| s.id.clone())
        {
            self.state.set_session_status(&sid, SessionStatus::Stopped);
        }
        self.save_state();
        self.workspaces = self.state.workspaces.clone();
        self.expanded_icon_rows.remove(ws_id);
        self.cleanup_result.remove(ws_id);
        self.rebuild_tree_keeping_selection();
        // Only a highlight (or an armed prefix) on the forgotten row's pane
        // goes with it.
        if was_selected {
            self.pane_selection = None;
            self.prefix_armed = false;
        }
    }

    /// Drop repo `repo_id` and its rows once their worktrees are gone, with
    /// their UI leftovers, persisting with ONE merge-aware save. The cursor
    /// stays on its item; only a highlight on one of the repo's rows goes.
    fn forget_repo(&mut self, repo_id: &str) {
        let was_in_repo = self.selected_workspace().is_some_and(|w| w.repo_id == repo_id);
        self.unmark_repo(repo_id);
        let Some((_, rows)) = self.state.take_repo(repo_id) else {
            return;
        };
        for w in &rows {
            self.expanded_icon_rows.remove(&w.id);
            self.cleanup_result.remove(&w.id);
        }
        self.repo_cleanup_result.remove(repo_id);
        if self.repo_cleanup_pending.as_ref().is_some_and(|(id, _)| id == repo_id) {
            self.repo_cleanup_pending = None;
        }
        self.save_state();
        self.expanded.remove(repo_id);
        self.repos = self.state.repos.clone();
        self.workspaces = self.state.workspaces.clone();
        self.rebuild_tree_keeping_selection();
        if was_in_repo {
            self.pane_selection = None;
            self.prefix_armed = false;
        }
    }

    /// Clear a repo delete's marks: the repo's and its rows'.
    fn unmark_repo(&mut self, repo_id: &str) {
        self.delete_inflight.remove(repo_id);
        for w in self.state.workspaces.iter().filter(|w| w.repo_id == repo_id) {
            self.delete_inflight.remove(&w.id);
        }
    }

    /// A workspace cleanup landed: a removal drops the row, a followed worktree
    /// re-points it, a refusal shows in its pane.
    fn on_cleanup_done(&mut self, ws_id: String, result: Result<Cleaned, String>) {
        self.cleanup_inflight.remove(&ws_id);
        self.status_checked.remove(&ws_id);
        match result {
            Ok(Cleaned::Removed) => {
                // The worktree + branch are gone; drop the workspace too. No
                // git here: a late reply must not touch a dir another create
                // reused meanwhile. Only an empty parent goes:
                // `worktrees/<repo-id>/`, or `worktrees/` for a legacy flat row.
                let ws = self.state.workspaces.iter().find(|w| w.id == ws_id);
                if let Some(wt) = ws.and_then(|w| w.worktree_path.as_deref()) {
                    kommand0_core::remove_empty_parent(wt);
                }
                self.forget_workspace(&ws_id);
            }
            Ok(Cleaned::Followed { branch }) => {
                // The dir is `branch`'s checkout and stays; the row tracks it
                // from now on.
                let was_selected = self.selected_workspace().is_some_and(|w| w.id == ws_id);
                if let Some(ws) = self.state.workspaces.iter_mut().find(|w| w.id == ws_id) {
                    let was = ws.branch_name.replace(branch.clone()).unwrap_or_default();
                    self.workspaces = self.state.workspaces.clone();
                    // The cursor stays on its item, unless a branch filter now
                    // hides the row.
                    self.rebuild_tree_keeping_selection();
                    // That row's pane may no longer be the one shown: a
                    // highlight (or live drag) on it must not carry over.
                    if was_selected {
                        self.pane_selection = None;
                        self.prefix_armed = false;
                    }
                    self.save_state();
                    // The old branch's PR must not linger on the row; a refresh
                    // already in flight may still land it, so run one more.
                    self.pr_status.remove(&ws_id);
                    self.pr_status_rerun = self.pr_status_inflight;
                    self.request_pr_status_refresh();
                    let line = format!(
                        "branch {was} is gone; the worktree is on {branch}, which this workspace now tracks"
                    );
                    self.cleanup_result.insert(ws_id, (line, false));
                }
            }
            Err(msg) => {
                // The pane may cut off a long refusal's bottom
                // (its notes included); the log keeps it whole.
                tracing::warn!("cleanup: {msg}");
                self.cleanup_result.insert(ws_id, (msg, true));
            }
        }
    }

    /// Resolve an issue reference to its linked branch off the render loop (up
    /// to two gh network calls plus a fetch), or with `branch` `Some`, fetch the
    /// submitted branch from origin (see `ModalState::ResolvingIssue`). The
    /// latch and the modal are set before the `tx` check, so unit tests (no
    /// `tx`) still see the routing.
    fn start_issue_resolve(&mut self, repo: &RepoEntry, input: String, branch: Option<String>) {
        // Esc stops us WAITING, it does not stop the worker, so without this a
        // resubmit runs a second `gh issue develop` against the same issue. If
        // the second `--list` beats the first create, BOTH create: the issue
        // ends up with two linked branches and every later lookup dead-ends on
        // "has 2 linked branches", with no way back from inside kommand0.
        // `start_cleanup` and `start_profile_delete` guard the same way.
        // The latch is global, not per-repo, so the message must not claim
        // otherwise. The lookup ends in a create, so it waits as one would.
        if let Some(reason) = self.create_refusal(&repo.id) {
            let (repo_id, repo_name) = (repo.id.clone(), repo.name.clone());
            self.reopen_add_workspace(
                repo_id,
                repo_name,
                input,
                branch.unwrap_or_default(),
                reason.to_string(),
            );
            return;
        }
        self.issue_seq += 1;
        let req = self.issue_seq;
        self.issue_req = Some(req);
        self.modal = modal::ModalState::ResolvingIssue {
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            input: input.clone(),
            branch: branch.clone(),
        };
        let Some(tx) = self.issue_tx.clone() else {
            return; // not wired (unit tests)
        };
        // Only once a worker really exists, so the unwired unit-test path never
        // latches something nothing would clear.
        self.issue_worker_started = Some(Instant::now());
        let repo_path = repo.path.clone();
        std::thread::spawn(move || {
            let interrupted = match branch {
                None => "the issue lookup was interrupted",
                Some(_) => "the branch fetch was interrupted",
            };
            let mut guard = SendOnDrop { tx, payload: Some((req, Err(interrupted.to_string()))) };
            let result = match branch {
                None => kommand0_core::issue_branch(&repo_path, &input),
                Some(b) => {
                    let r = modal::fetch_ref(&input, &b).to_string();
                    kommand0_core::ensure_branch_fetched(&repo_path, &r)
                        .map(|()| kommand0_core::IssueBranch { branch: r, reused: true })
                }
            };
            guard.payload = Some((req, result));
        });
    }

    /// `p`: open the selected workspace's PR. A cached PR opens at once;
    /// otherwise gh is asked for the checked-out branch's PR off the loop
    /// ([`kommand0_core::pr_url`]), so it works whatever the cached list missed,
    /// and the reason shows in the notice when there is none.
    fn open_selected_pr(&mut self) {
        let Some(ws) = self.selected_workspace() else {
            return;
        };
        if let Some(url) = self.pr_status.get(&ws.id).map(|p| p.url.clone()).filter(|u| !u.is_empty()) {
            open_url(&url);
            return;
        }
        if ws.worktree_path.is_none() {
            self.profile_notice =
                Some(("No PR to open: this workspace has no branch of its own".to_string(), true));
            return;
        }
        if self.pr_url_inflight {
            return;
        }
        let Some(tx) = self.pr_url_tx.clone() else {
            return; // not wired (unit tests)
        };
        let dir = ws.working_dir.clone();
        self.pr_url_inflight = true;
        self.profile_notice = Some((PR_LOOKUP_NOTICE.to_string(), false));
        std::thread::spawn(move || {
            let mut guard = SendOnDrop {
                tx,
                payload: Some(Err("the PR lookup was interrupted".to_string())),
            };
            guard.payload = Some(kommand0_core::pr_url(&dir));
        });
    }

    /// A `p` lookup finished: open the PR, or say why there is none.
    fn finish_pr_url(&mut self, result: Result<String, String>) {
        self.pr_url_inflight = false;
        match result {
            Ok(url) => {
                if self.profile_notice.as_ref().is_some_and(|(m, _)| m == PR_LOOKUP_NOTICE) {
                    self.profile_notice = None;
                }
                open_url(&url);
            }
            Err(e) => self.profile_notice = Some((format!("No PR to open: {e}"), true)),
        }
    }

    /// Adopt the branch an issue resolved to, or create on a fetched branch (or
    /// surface the failure).
    fn finish_issue_resolve(&mut self, req: u64, result: Result<kommand0_core::IssueBranch, String>) {
        // FIRST, before any early return: the worker that produced this reply is
        // done, so a dropped stale reply still releases the re-entry guard.
        self.issue_worker_started = None;
        // Stale reply (Esc stopped the wait, or a newer request superseded it):
        // drop it BEFORE clearing the latch, showing an error, or creating
        // anything. Log the outcome either way: a cancelled request may already
        // have created a branch on origin (or failed naming one), and this is
        // the only record of it.
        if self.issue_req != Some(req) {
            match &result {
                Ok(b) => tracing::info!(
                    "dropping a stale lookup reply (req {req}): branch {}",
                    b.branch
                ),
                Err(e) => tracing::info!("dropping a stale lookup reply (req {req}): {e}"),
            }
            return;
        }
        self.issue_req = None;
        // Take the create context off the in-flight modal. The latch check above
        // already proved this reply is the current one, so no id is needed here.
        let (repo_id, repo_name, input, branch) = match std::mem::take(&mut self.modal) {
            modal::ModalState::ResolvingIssue { repo_id, repo_name, input, branch } => {
                (repo_id, repo_name, input, branch)
            }
            other => {
                // Defensive: some other modal replaced ours without clearing the
                // latch. Log the outcome for the same reason as above.
                match &result {
                    Ok(b) => tracing::info!(
                        "discarding a lookup's branch (req {req}): {}",
                        b.branch
                    ),
                    Err(e) => tracing::info!("discarding a failed lookup (req {req}): {e}"),
                }
                self.modal = other;
                return;
            }
        };
        // A branch fetch landed: create on the submitted branch, or reopen with
        // both fields. Must stay above the linked-branch notice below: nothing
        // was linked.
        if let Some(b) = branch {
            match result {
                Ok(_) => self.create_from_submitted_branch(repo_id, input, b),
                Err(e) => self.reopen_add_workspace(repo_id, repo_name, input, b, e),
            }
            return;
        }
        // The workspace name comes from the branch. A failure reopens Add
        // Workspace with the typed ref and the error, so gh's own message is
        // what the user sees.
        match result {
            Ok(b) => {
                // The resolving modal is gone by now, and its "may create a new
                // linked branch" warning with it. Once the workspace lands this
                // notice is the user's only record that kommand0 just wrote to
                // their remote (the CLI prints the same thing on stderr).
                let notice = Some(if b.reused {
                    format!("Using existing linked branch {}", b.branch)
                } else {
                    format!("Created linked branch {} on origin", b.branch)
                });
                let from = Some(b.branch);
                self.start_create(repo_id, input, String::new(), None, from, notice);
            }
            Err(e) => self.reopen_add_workspace(repo_id, repo_name, input, String::new(), e),
        }
    }

    /// Create on the branch submitted in Add Workspace. Errors reopen with both
    /// fields.
    fn create_from_submitted_branch(&mut self, repo_id: String, name: String, branch: String) {
        let (ws_name, target) = modal::submitted_branch(&name, &branch);
        self.start_create(repo_id, name, branch, ws_name, Some(target), None);
    }

    /// Fetch the submitted branch, which only origin has, then create on it.
    /// The workspace name is checked first, so a taken or invalid one doesn't
    /// wait out a fetch to be refused.
    fn start_branch_fetch(&mut self, repo: &RepoEntry, name: String, branch: String) {
        let (ws_name, target) = modal::submitted_branch(&name, &branch);
        if let Err(e) = self.state.resolve_new_workspace(ws_name.as_deref(), &repo.id, Some(&target)) {
            self.reopen_add_workspace(repo.id.clone(), repo.name.clone(), name, branch, e.to_string());
            return;
        }
        self.start_issue_resolve(repo, name, Some(branch));
    }

    /// Quit from either pane (tree `q`, pane `Ctrl+A q`). Refused while a
    /// profile delete runs; that check comes first so a blocked quit leaves the
    /// sessions untouched. Otherwise every running session is marked stopped
    /// before the loop exits.
    fn request_quit(&mut self) -> KeyOutcome {
        if self.quit_blocked_by_profile_delete() {
            return KeyOutcome::Continue;
        }
        self.normalize_stale_running();
        KeyOutcome::Quit
    }

    /// While a profile delete runs, quitting would kill the worker mid
    /// `remove_dir_all` (the flock dies with the process, but half a
    /// profile would remain): the quit paths block and notice instead.
    /// Returns true when quit must be blocked.
    fn quit_blocked_by_profile_delete(&mut self) -> bool {
        if self.profile_delete_inflight {
            self.profile_notice = Some(("Profile delete in progress".to_string(), true));
            return true;
        }
        false
    }

    /// Run a profile delete off the render loop. Core enforces every guard
    /// (own-profile check, exclusive instance lock, target-dir-only loads);
    /// the TUI always passes `force = false`, so a corrupt target bails and
    /// the notice points at the CLI's recovery path. No state reload after:
    /// the deleted profile is never the TUI's own.
    fn start_profile_delete(&mut self, name: &str) {
        if self.profile_delete_inflight {
            return;
        }
        let Some(tx) = self.profile_delete_tx.clone() else {
            return; // not wired (unit tests)
        };
        self.profile_delete_inflight = true;
        self.profile_notice = None;
        // Owned String: a borrowed &str can't cross the 'static spawn boundary.
        let name = name.to_string();
        self.profile_delete_join = Some(std::thread::spawn(move || {
            let mut guard = SendOnDrop {
                tx,
                payload: Some((
                    name.clone(),
                    Err("the profile delete was interrupted".to_string()),
                )),
            };
            let result = kommand0_core::AppState::delete_profile(&name, false)
                .map_err(|e| e.to_string());
            guard.payload = Some((name, result));
        }));
    }

    /// Whether any of a workspace's session tabs needs the user's attention.
    pub(crate) fn ws_needs_attention(&self, ws_id: &str) -> bool {
        self.embedded
            .get(ws_id)
            .map(|s| s.tabs.iter().any(|t| self.attention.contains(&t.id)))
            .unwrap_or(false)
    }

    /// Core of [`Self::update_pane_activity`], split out for testing: given the
    /// observed `(session_id, output_seq, last_input_at)` for the live panes,
    /// arm a session as active only after two consecutive ticks of new output
    /// (debounce), let it decay after `ACTIVE_WINDOW`, and prune sessions no
    /// longer present. Output arriving within `INPUT_GRACE` of user input to
    /// that pane is the child redrawing in response (a scroll wheel tick, a
    /// keystroke echo), not work: it updates `pane_seen` but neither arms the
    /// spinner nor stamps `last_output_at` (so a scrolled pager stays idle for
    /// [`Self::apply_shell_busy`] too), and it keeps a fully-seen session's
    /// `viewed_seq` current so a scroll-provoked redraw can't latch a false
    /// "needs you" (a genuinely unseen backlog still latches).
    fn apply_pane_activity(&mut self, now: Instant, seqs: &[(String, u64, Option<Instant>)]) {
        // Generous so the spinner rides through Claude's bursty output without
        // flicker; it decays only after a real ~2s pause (feel over accuracy).
        // Kept below ATTENTION_SETTLE so the spinner fades before the "needs you"
        // dot can appear — the two never show at once.
        const ACTIVE_WINDOW: Duration = Duration::from_millis(2000);
        // Interaction-driven redraws land well inside this; real work keeps
        // producing past it, so at worst the spinner starts one grace late.
        const INPUT_GRACE: Duration = Duration::from_millis(500);
        for (id, seq, input_at) in seqs {
            let had_new = self.pane_seen.get(id) != Some(seq);
            // Captured BEFORE the insert: "fully seen" below must compare
            // against what the session had produced before THIS chunk.
            let prev_seen = self.pane_seen.get(id).copied().unwrap_or(0);
            self.pane_seen.insert(id.clone(), *seq);
            let user_caused =
                input_at.is_some_and(|t| now.saturating_duration_since(t) < INPUT_GRACE);
            if had_new && !user_caused {
                // Stamp the last-output time (no debounce) for the settle check.
                self.last_output_at.insert(id.clone(), now);
                if self.pane_pending.contains(id) {
                    self.pane_active_until.insert(id.clone(), now + ACTIVE_WINDOW);
                } else {
                    self.pane_pending.insert(id.clone());
                }
            } else if !had_new {
                self.pane_pending.remove(id);
            } else {
                // had_new && user_caused: swallowed for the spinner. Keep any
                // pending arm so a stray scroll doesn't reset genuinely
                // starting work. A session that was fully seen before this
                // chunk stays seen: the redraw the user's own input provoked
                // (hover-scroll runs tree-focused, where mark_active_viewed
                // never fires) must not latch a false "needs you". A
                // genuinely-unseen backlog still latches.
                if self.viewed_seq.get(id).copied().unwrap_or(0) >= prev_seen {
                    self.viewed_seq.insert(id.clone(), *seq);
                }
            }
        }
        // Drop bookkeeping for panes no longer present this tick.
        let live: HashSet<&str> = seqs.iter().map(|(id, _, _)| id.as_str()).collect();
        self.pane_seen.retain(|id, _| live.contains(id.as_str()));
        self.pane_pending.retain(|id| live.contains(id.as_str()));
        self.pane_active_until
            .retain(|id, _| live.contains(id.as_str()));
        self.last_output_at.retain(|id, _| live.contains(id.as_str()));
        self.waiting_response = self
            .pane_active_until
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(id, _)| id.clone())
            .collect();
    }

    /// Fold the shell-tab foreground-process signal into `waiting_response`,
    /// after [`Self::apply_pane_activity`] has rebuilt it from output deltas.
    /// `Some(true)` (a foreground command is running) marks the shell busy only
    /// if it also produced output within `SHELL_BUSY_IDLE` — a quiet foreground
    /// process (an open editor, a pager, a shell parked in `less`) is you sitting
    /// there, not work, so it decays to idle like any other silent pane.
    /// `Some(false)` clears it, and `None` ("can't tell") leaves the output-based
    /// result untouched. Split out from [`Self::update_pane_activity`] so the
    /// override is unit-testable without a live PTY. Only touches
    /// `waiting_response` — never `attention`, so a busy shell spins without
    /// raising a "needs you" notification.
    fn apply_shell_busy(&mut self, now: Instant, shell_busy: &[(String, Option<bool>)]) {
        // 3s bridges bursty build/test output between lines; bump if a slow step
        // (linker, quiet compile) flickers idle mid-run.
        const SHELL_BUSY_IDLE: Duration = Duration::from_secs(3);
        for (id, busy) in shell_busy {
            match busy {
                Some(true) => {
                    let fresh = self
                        .last_output_at
                        .get(id)
                        .is_some_and(|t| now.duration_since(*t) < SHELL_BUSY_IDLE);
                    if fresh {
                        self.waiting_response.insert(id.clone());
                    } else {
                        // A running-but-quiet foreground command (an open editor
                        // or pager) — not work. Clear it; output-based activity,
                        // if any, has lapsed at this age too.
                        self.waiting_response.remove(id);
                    }
                }
                Some(false) => {
                    self.waiting_response.remove(id);
                }
                None => {}
            }
        }
    }

    /// Get the selected workspace, if any
    pub(crate) fn selected_workspace(&self) -> Option<&Workspace> {
        match self.tree_items.get(self.selected_index) {
            Some(TreeNode::Workspace { ws, .. }) => Some(ws),
            _ => None,
        }
    }
}

/// Outcome of handling a single key event.
#[derive(Debug, PartialEq)]
enum KeyOutcome {
    Continue,
    Quit,
}

/// Append pasted text to the tree filter query (sanitized for a single line via
/// [`modal::sanitize_paste`]), then re-apply the filter. Extracted from the
/// event loop so it's unit-testable and consistent with the modal/palette paste
/// sinks. A paste that sanitizes to nothing is a no-op — the query and the
/// current selection are left untouched (no needless re-rank).
fn handle_filter_paste(app: &mut App, text: &str) {
    let clean = modal::sanitize_paste(text);
    if clean.is_empty() {
        return;
    }
    app.filter_query.push_str(&clean);
    app.apply_filter();
}

/// Handle one key press. Extracted from the main event loop so tests can
/// drive the app without a real terminal.
async fn handle_key(app: &mut App, key: KeyEvent) -> anyhow::Result<KeyOutcome> {
    // Any key dismisses a pane selection highlight (it may be about to change
    // what the pane shows; the copy already happened on mouse-up).
    app.pane_selection = None;
    // A TREE-focused key dismisses a profile-delete notice (vim-statusline
    // semantics, no timers). Keys forwarded to an embedded pane must not
    // wipe an unseen result (and the blocked-quit notice must survive
    // embedded typing). A notice set later in THIS key's handling (palette
    // dispatch, the quit guard) survives until the next tree press.
    if app.focus == Focus::Tree {
        app.profile_notice = None;
    }
    // kommand0's pane commands sit behind a tmux-style prefix (Ctrl+A), armed
    // from either focus: Ctrl+A then q = quit · t = back to tree · s = new
    // shell tab · Ctrl+A = literal Ctrl+A (defaults: the post-prefix keys are
    // the keymap's pane layer, rebindable except for the tab digits and the
    // literal prefix). Any key consumes the prefix; under an overlay that key
    // goes to the overlay instead.
    if std::mem::take(&mut app.prefix_armed) && !app.overlay_active() {
        use keymap::Action;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Fixed (non-rebindable) prefix keys: the tab digits and the
        // literal prefix. Everything else is the keymap's pane layer.
        // `keymap::reserved_reason` mirrors these two guards (any non-Ctrl
        // digit, any Ctrl+A); change them together.
        match key.code {
            KeyCode::Char(c @ '1'..='9') if !ctrl => {
                let idx = (c as u8 - b'1') as usize;
                if let Some(s) = app.selected_sessions_mut() {
                    s.select(idx);
                }
                return Ok(KeyOutcome::Continue);
            }
            KeyCode::Char('a') if ctrl => {
                // Literal Ctrl+A to the pane; from the tree, nothing (a
                // background pane must not get typed into).
                if app.focus == Focus::Embedded {
                    app.forward_to_embedded(key);
                }
                return Ok(KeyOutcome::Continue);
            }
            _ => {}
        }
        // `Ctrl+]` arrives as Char(']') or Char('5') with CTRL: the digit
        // arm above skips Ctrl-modified digits, and a chord carries its
        // modifiers, so neither reads as the `]` tab command here.
        match app.keymap.resolve_pane(&key) {
            Some(Action::Quit) => return Ok(app.request_quit()),
            Some(Action::BackToTree) => app.leave_to_tree(),
            Some(Action::NewClaudeTab) => app.new_tab_for_selected(TabKind::Claude),
            Some(Action::NewShellTab) => app.new_tab_for_selected(TabKind::Shell),
            Some(Action::NewCodexTab) => app.new_tab_for_selected(TabKind::Codex),
            Some(Action::NewGeminiTab) => app.new_tab_for_selected(TabKind::Gemini),
            Some(Action::NewOpencodeTab) => app.new_tab_for_selected(TabKind::Opencode),
            Some(Action::NewPiTab) => app.new_tab_for_selected(TabKind::Pi),
            Some(Action::PrevTab) => {
                if let Some(s) = app.selected_sessions_mut() {
                    s.prev();
                }
            }
            Some(Action::NextTab) => {
                if let Some(s) = app.selected_sessions_mut() {
                    s.next();
                }
            }
            Some(Action::LastTab) => {
                // Last-active tab (tmux prefix-l); no-op with no history.
                if let Some(s) = app.selected_sessions_mut() {
                    s.select_last_active();
                }
            }
            Some(Action::RenameTab) => app.open_rename_active_session(),
            // Pane only: from the tree the user never picked the tab, and a
            // close forgets its persisted resume id.
            Some(Action::CloseTab) => {
                if app.focus == Focus::Embedded {
                    app.close_active_session();
                }
            }
            Some(Action::Detach) => app.detach_selected_workspace(),
            // Same modals as the tree's `a` / `w`, opened over the pane.
            Some(Action::AddRepo) => app.open_add_repo_modal(),
            Some(Action::AddWorkspace) => app.open_add_workspace_modal_for_selection(),
            // An unbound key is swallowed, never forwarded. Tree-only
            // actions never land in the pane layer, so a resolved action
            // without an arm above is a new pane action missing one: the
            // compiler can't flag that, the log does.
            Some(action) => tracing::warn!("pane action {action:?} has no dispatch arm"),
            None => {}
        }
        return Ok(KeyOutcome::Continue);
    }

    // Embedded pane owns the keyboard: every key forwards to the real claude
    // (incl. Ctrl+C, Tab, q, slash commands). A modal (e.g. Rename Session)
    // opens over the embedded pane without leaving Embedded focus, so it must
    // intercept keys before this block forwards them to claude. The modal
    // block below (and the paste/mouse paths) is gated the same way.
    if app.focus == Focus::Embedded && !app.modal.is_active() {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('a') {
            app.prefix_armed = true; // start a prefix sequence
            return Ok(KeyOutcome::Continue);
        }
        // Direct leave alias: Ctrl+] (Kitty CSI-u reports Char(']')+CTRL, a legacy
        // terminal reports Char('5')+CTRL since both are byte 0x1d).
        if ctrl && matches!(key.code, KeyCode::Char(']') | KeyCode::Char('5')) {
            app.focus = Focus::Tree;
            return Ok(KeyOutcome::Continue);
        }
        if !app.forward_to_embedded(key) {
            app.leave_to_tree(); // pane vanished: bail to the tree
        }
        return Ok(KeyOutcome::Continue);
    }

    // Help modal: scrollable, dismissed with ?/Esc, swallows other keys
    if app.show_help {
        let g_was_pending = std::mem::take(&mut app.pending_g);
        match key.code {
            KeyCode::Char('?') | KeyCode::Esc => app.show_help = false,
            KeyCode::Down | KeyCode::Char('j') => {
                app.help_scroll = app.help_scroll.saturating_add(1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.help_scroll = app.help_scroll.saturating_sub(1);
            }
            KeyCode::PageDown => {
                app.help_scroll = app.help_scroll.saturating_add(10);
            }
            KeyCode::PageUp => {
                app.help_scroll = app.help_scroll.saturating_sub(10);
            }
            KeyCode::Char('g') => {
                if g_was_pending {
                    app.help_scroll = 0;
                } else {
                    app.pending_g = true;
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                // Clamped to actual content height at render time
                app.help_scroll = u16::MAX;
            }
            KeyCode::Home => app.help_scroll = 0,
            _ => {} // swallow all other keys
        }
        return Ok(KeyOutcome::Continue);
    }

    // Settings page: full-screen config editor. Browse mode navigates rows;
    // edit mode types into a LineEdit and commits on Enter. Swallows all keys.
    if app.settings.is_some() {
        std::mem::take(&mut app.pending_g); // abandon a half-typed `gg`
        let editing = app.settings.as_ref().is_some_and(|s| s.edit.is_some());
        if editing {
            match key.code {
                KeyCode::Esc => {
                    if let Some(s) = app.settings.as_mut() {
                        s.edit = None;
                        s.error = None;
                    }
                }
                KeyCode::Enter => {
                    // Two-phase: read the pending edit, then commit (needs
                    // `&mut self`), then write the outcome back into the page.
                    let pending = app
                        .settings
                        .as_ref()
                        .and_then(|s| s.edit.as_ref().map(|e| (s.field(), e.buf.clone())));
                    if let Some((field, raw)) = pending {
                        let result = app.commit_setting(field, &raw);
                        if let Some(s) = app.settings.as_mut() {
                            match result {
                                Ok(()) => {
                                    s.edit = None;
                                    s.error = None;
                                }
                                // Keep the edit open so the input can be fixed.
                                Err(e) => s.error = Some(e),
                            }
                        }
                    }
                }
                _ => {
                    if let Some(edit) = app.settings.as_mut().and_then(|s| s.edit.as_mut()) {
                        match key.code {
                            KeyCode::Char(c)
                                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                edit.insert_char(c);
                            }
                            KeyCode::Backspace => edit.backspace(),
                            KeyCode::Left => edit.left(),
                            KeyCode::Right => edit.right(),
                            KeyCode::Home => edit.home(),
                            KeyCode::End => edit.end(),
                            _ => {} // swallow all other keys
                        }
                    }
                }
            }
        } else {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => app.settings = None,
                // The open binding also closes (`,` by default — respects rebinds).
                _ if app.keymap.resolve(&key) == Some(keymap::Action::OpenSettings) => {
                    app.settings = None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(s) = app.settings.as_mut() {
                        s.move_down();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(s) = app.settings.as_mut() {
                        s.move_up();
                    }
                }
                KeyCode::Enter => {
                    if let Some(s) = app.settings.as_mut() {
                        s.error = None;
                        s.edit = Some(modal::LineEdit::new(s.field().current(&app.config)));
                    }
                }
                _ => {} // swallow all other keys
            }
        }
        return Ok(KeyOutcome::Continue);
    }

    // Review-diff dialog: two panes (file tree + diff), dismissed with v/Esc/q,
    // swallows the rest. Tab switches focus; keys act on the focused pane.
    if app.show_diff {
        let g_was_pending = std::mem::take(&mut app.pending_g);
        match key.code {
            // Closing abandons any half-typed `gg` so it can't complete in the
            // tree (the flag is shared). (`mem::take` above already cleared it;
            // stated explicitly so the invariant survives that line changing.)
            KeyCode::Char('v') | KeyCode::Char('q') | KeyCode::Esc => {
                app.show_diff = false;
                app.pending_g = false;
            }
            KeyCode::Tab => app.diff_toggle_focus(),
            _ if app.diff_focus == DiffFocus::Files => match key.code {
                KeyCode::Down | KeyCode::Char('j') => app.diff_select_move(1),
                KeyCode::Up | KeyCode::Char('k') => app.diff_select_move(-1),
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => app.diff_expand_or_enter(),
                KeyCode::Left | KeyCode::Char('h') => app.diff_collapse_or_parent(),
                KeyCode::Char('g') => {
                    if g_was_pending {
                        app.diff_select_first();
                    } else {
                        app.pending_g = true;
                    }
                }
                KeyCode::Char('G') => app.diff_select_last(),
                _ => {} // swallow all other keys
            },
            // Focus == Diff: scroll the right pane (clamped at render time).
            KeyCode::Down | KeyCode::Char('j') => {
                app.diff_scroll = app.diff_scroll.saturating_add(1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.diff_scroll = app.diff_scroll.saturating_sub(1);
            }
            KeyCode::PageDown => app.diff_scroll = app.diff_scroll.saturating_add(10),
            KeyCode::PageUp => app.diff_scroll = app.diff_scroll.saturating_sub(10),
            KeyCode::Char('g') => {
                if g_was_pending {
                    app.diff_scroll = 0;
                } else {
                    app.pending_g = true;
                }
            }
            KeyCode::Char('G') | KeyCode::End => app.diff_scroll = u16::MAX,
            KeyCode::Home => app.diff_scroll = 0,
            _ => {} // swallow all other keys
        }
        return Ok(KeyOutcome::Continue);
    }

    // Modal dialog: swallow all keys
    if app.modal.is_active() {
        // Read before the handler runs: it replaces the state with `None`.
        let was_resolving_issue = matches!(app.modal, modal::ModalState::ResolvingIssue { .. });
        match modal::handle_modal_key(&mut app.modal, key) {
            modal::ModalResult::Consumed => {}
            // Esc during an in-flight issue resolve stops kommand0 WAITING,
            // nothing more: gh may already have created the linked branch, and
            // the next attempt adopts it through `--list` once the worker has
            // finished (`issue_worker_started` holds the retry until then). A
            // cancelled branch fetch keeps running too; once it has landed, the
            // next submit finds the branch locally. Clearing the latch on
            // `Consumed` too would let one stray keypress during the wait drop
            // the real reply as stale. Scoped to the resolving modal so
            // cancelling any OTHER modal can't reach in here.
            modal::ModalResult::Cancelled => {
                if was_resolving_issue {
                    app.issue_req = None;
                }
            }
            modal::ModalResult::SubmitRepo(path) => match app.state.add_repo(&path) {
                Ok(repo) => {
                    // The add plain-saved the whole state: re-baseline.
                    app.state_baseline = app.state.clone();
                    // Expand the just-added repo so its "(no workspaces — press w)"
                    // hint shows immediately, pointing the user at the next step.
                    app.expanded.insert(repo.id.clone());
                    app.repos = app.state.repos.clone();
                    // Keep the cursor on its row (a name-sorted list can put the
                    // new repo above it; from the pane the cursor is the session).
                    app.rebuild_tree_keeping_selection();
                }
                Err(e) => {
                    app.modal = modal::ModalState::AddRepo {
                        input: path,
                        cursor: 0,
                        error: Some(e.to_string()),
                        completions: Vec::new(),
                        completion_index: None,
                    };
                }
            },
            modal::ModalResult::ConfirmDelete(target) => {
                match target {
                    modal::DeleteTarget::Workspace { id, .. } => {
                        app.delete_workspace(&id);
                    }
                    modal::DeleteTarget::Repo { id, .. } => {
                        app.delete_repo(&id);
                    }
                    modal::DeleteTarget::Profile { name, .. } => {
                        app.start_profile_delete(&name);
                    }
                }
            }
            modal::ModalResult::SubmitWorkspace(repo_id, name, branch) => {
                // Look the repo up once. `repo_id` (not name) is the create ref:
                // resolve_repo matches name before id, so a duplicate basename
                // could target the wrong repo. `repo.name` is for the modal text,
                // `repo.path` for the branch detector.
                let repo = app.repos.iter().find(|r| r.id == repo_id).cloned();
                if !branch.is_empty() {
                    // An explicitly-filled Branch field checks out that branch as
                    // today — the detect-and-offer flow is only for a blank one.
                    // A blank name means derive a path-safe one from the branch.
                    // A branch only origin has is fetched first, off the render
                    // loop.
                    match repo {
                        Some(repo) if kommand0_core::needs_fetch(&repo.path, &branch) => {
                            app.start_branch_fetch(&repo, name, branch);
                        }
                        _ => app.create_from_submitted_branch(repo_id, name, branch),
                    }
                } else if let Some(repo) = repo {
                    // An issue reference (123, #123, or an issue URL) in the Name
                    // field means "the branch GitHub links to that issue".
                    // Resolved off the render loop. Checked BEFORE the
                    // slash-means-branch rule (an issue URL has slashes) and
                    // before name validation (a bare number would pass it), but
                    // AFTER the filled-Branch-field check above, which still wins.
                    if kommand0_core::is_issue_ref(&name) {
                        app.start_issue_resolve(&repo, name, None);
                    }
                    // A name with a '/' can only mean an existing branch (workspace
                    // names ban path separators): check it out directly, the
                    // workspace name derived by core, fetching it from origin
                    // first when only origin has it. A missing branch surfaces
                    // the error, with the typed name preserved for a retry.
                    else if name.contains('/') {
                        if kommand0_core::needs_fetch(&repo.path, &name) {
                            app.start_branch_fetch(&repo, name, String::new());
                        } else {
                            app.create_from_submitted_branch(repo_id, name, String::new());
                        }
                    }
                    // Blank branch: offer the checkout only for a valid, unused
                    // name whose bare branch already exists — otherwise fall
                    // through to create, which surfaces core's canonical error
                    // (a duplicate or invalid name never opens the offer).
                    else if app.state.validate_new_workspace_name(&name, &repo_id).is_ok()
                        && kommand0_core::worktree::branch_exists_bare(&repo.path, &name)
                    {
                        app.modal = modal::ModalState::ConfirmBranchCheckout {
                            repo_id,
                            repo_name: repo.name,
                            name,
                        };
                    } else {
                        let ws_name = Some(name.clone());
                        app.start_create(repo_id, name, String::new(), ws_name, None, None);
                    }
                } else {
                    // Repo not found: fall through to create so its resolve error
                    // surfaces (don't call the detector with an empty path).
                    let ws_name = Some(name.clone());
                    app.start_create(repo_id, name, String::new(), ws_name, None, None);
                }
            }
            modal::ModalResult::BranchCheckoutChoice { repo_id, name, checkout } => {
                // Route directly — never back through SubmitWorkspace, or a fork
                // would re-trigger detection and loop.
                let (ws_name, from) = (Some(name.clone()), checkout.then(|| name.clone()));
                app.start_create(repo_id, name, String::new(), ws_name, from, None);
            }
            modal::ModalResult::SubmitRename(ws_id, session_id, title) => {
                // Only title a session that's still live — reap can heal/drop the
                // tab (assigning a new id) while the modal is open, and a title
                // must never outlive its session. Persist immediately (the quit
                // path does not unconditionally save). Focus stays Embedded, so
                // closing the modal drops the user straight back into the pane.
                if app
                    .state
                    .embedded_session_ids(&ws_id)
                    .iter()
                    .any(|id| id == &session_id)
                {
                    app.state.set_embedded_session_title(&ws_id, &session_id, &title);
                    app.save_state();
                }
            }
            modal::ModalResult::ConfirmCleanup(ws_id) => {
                app.start_cleanup(&ws_id);
            }
            modal::ModalResult::ConfirmRepoCleanup(repo_id, plan, base) => {
                app.confirm_repo_cleanup(repo_id, plan, base);
            }
        }
        return Ok(KeyOutcome::Continue);
    }

    // Command palette ("go to workspace"): a flat fuzzy jump overlay. While open
    // it captures every key — Enter jumps to the selection, Esc cancels. The
    // borrow of `app.palette` is scoped so we can mutate `app` after it closes.
    if app.palette.is_some() {
        let mut close = false;
        let mut action: Option<palette::PaletteAction> = None;
        {
            let p = app.palette.as_mut().unwrap();
            match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => close = true,
                KeyCode::Enter => {
                    action = p.selected_action().cloned();
                    close = true;
                }
                KeyCode::Up => p.move_up(),
                KeyCode::Down => p.move_down(),
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => p.move_up(),
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => p.move_down(),
                KeyCode::Backspace => p.pop_char(),
                KeyCode::Char(c) => p.push_char(c),
                _ => {}
            }
        }
        if close {
            app.palette = None;
        }
        if let Some(a) = action {
            app.dispatch_palette_action(a);
        }
        return Ok(KeyOutcome::Continue);
    }

    // Tree filter input: while typing a `/` filter, swallow every key so it
    // edits the query rather than running a tree/global command (incl. q/?).
    if app.filter_input {
        match key.code {
            KeyCode::Esc => {
                app.filter_query.clear();
                app.filter_input = false;
                app.apply_filter();
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.filter_query.clear();
                app.filter_input = false;
                app.apply_filter();
            }
            KeyCode::Enter => app.filter_input = false, // keep the query applied
            // Arrows walk the live matches without leaving the filter box.
            KeyCode::Up => app.move_up(),
            KeyCode::Down => app.move_down(),
            KeyCode::Backspace => {
                app.filter_query.pop();
                app.apply_filter();
            }
            KeyCode::Char(ch) => {
                app.filter_query.push(ch);
                app.apply_filter();
            }
            _ => {}
        }
        return Ok(KeyOutcome::Continue);
    }

    // Vim `gg`: consume the pending flag; only a bare `g` below re-arms it.
    let g_was_pending = std::mem::take(&mut app.pending_g);

    // Tree-pane keys. (Embedded focus is intercepted at the top of handle_key.)
    if app.focus == Focus::Tree {
        // Fixed (non-rebindable) keys: the `gg` motion, Esc-clears-filter and
        // the Ctrl+A prefix (`keymap::reserved_reason` mirrors all three).
        match key.code {
            KeyCode::Char('g') if key.modifiers.is_empty() => {
                if g_was_pending {
                    app.tree_select_first();
                } else {
                    app.pending_g = true;
                }
                return Ok(KeyOutcome::Continue);
            }
            KeyCode::Esc => {
                if !app.filter_query.is_empty() {
                    app.filter_query.clear();
                    app.apply_filter();
                }
                return Ok(KeyOutcome::Continue);
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.prefix_armed = true;
                return Ok(KeyOutcome::Continue);
            }
            _ => {}
        }

        // Everything else dispatches through the (rebindable) keymap.
        if let Some(action) = app.keymap.resolve(&key) {
            use keymap::Action;
            match action {
                Action::Quit => return Ok(app.request_quit()),
                Action::Help => {
                    app.show_help = !app.show_help;
                    app.help_scroll = 0;
                }
                Action::OpenSettings => {
                    app.settings = Some(settings::SettingsState::default());
                }
                Action::MoveUp => app.move_up(),
                Action::MoveDown => app.move_down(),
                Action::CollapseOrParent => app.tree_collapse_or_parent(),
                Action::StepInto => app.tree_expand_or_enter(),
                Action::SelectLast => app.tree_select_last(),
                Action::PrevRepo => app.jump_repo(false),
                Action::NextRepo => app.jump_repo(true),
                Action::WidenTree => app.widen_tree(),
                Action::ShrinkTree => app.shrink_tree(),
                Action::OpenSession => app.toggle_embedded(),
                Action::ActivateSelection => {
                    // Enter on a repo expands it; on a workspace it opens the
                    // embedded interactive claude (the default session experience).
                    match app.tree_items.get(app.selected_index) {
                        Some(TreeNode::Repo { .. }) => app.toggle_expand(),
                        Some(TreeNode::Workspace { .. }) => app.toggle_embedded(),
                        Some(TreeNode::Hint { .. }) | None => {}
                    }
                }
                Action::CloseSession => {
                    // Same teardown as the embedded `Ctrl+A d`: kill the panes,
                    // keep the persisted sessions (the focus flip is a no-op
                    // here — action dispatch only runs in tree focus).
                    app.detach_selected_workspace();
                }
                Action::ReviewDiff => {
                    if let Some(ws_id) = app.selected_workspace().map(|w| w.id.clone()) {
                        app.open_diff(&ws_id);
                    }
                }
                Action::OpenPrInBrowser => app.open_selected_pr(),
                Action::Cleanup => match app.tree_items.get(app.selected_index) {
                    Some(TreeNode::Repo { id, .. }) => {
                        let id = id.clone();
                        app.repo_cleanup_requested(&id);
                    }
                    Some(TreeNode::Workspace { ws, .. }) => {
                        let ws_id = ws.id.clone();
                        app.cleanup_workspace_prompt(&ws_id);
                    }
                    _ => {}
                },
                Action::Filter => {
                    // Enter the tree filter; keep any existing query to edit.
                    app.filter_input = true;
                }
                Action::Palette => {
                    // Open the "go to workspace" jump palette over a snapshot of
                    // every workspace.
                    let candidates = app.palette_candidates();
                    app.palette = Some(palette::Palette::new(candidates));
                }
                Action::NextWaiting => app.jump_to_waiting(true),
                Action::PrevWaiting => app.jump_to_waiting(false),
                Action::ArchiveToggle => {
                    if let Some(ws_id) = app.selected_workspace().map(|w| w.id.clone()) {
                        app.archive_toggle(&ws_id);
                    }
                }
                Action::MoveItemUp => app.move_selected(-1),
                Action::MoveItemDown => app.move_selected(1),
                Action::SortByName => app.cycle_sort(true),
                Action::SortByAdded => app.cycle_sort(false),
                Action::AddRepo => app.open_add_repo_modal(),
                Action::AddWorkspace => app.open_add_workspace_modal_for_selection(),
                Action::Delete => match app.tree_items.get(app.selected_index).cloned() {
                    Some(TreeNode::Workspace { ws, repo_name })
                        if !app.workspace_delete_blocked(&ws.id) =>
                    {
                        app.modal = modal::ModalState::ConfirmDelete {
                            target: modal::DeleteTarget::Workspace {
                                id: ws.id,
                                name: ws.name,
                                repo: repo_name,
                            },
                        };
                    }
                    Some(TreeNode::Repo { id, name, .. })
                        if !app.repo_delete_blocked(&id) =>
                    {
                        let ws_count =
                            app.workspaces.iter().filter(|w| w.repo_id == id).count();
                        app.modal = modal::ModalState::ConfirmDelete {
                            target: modal::DeleteTarget::Repo {
                                id,
                                name,
                                workspace_count: ws_count,
                            },
                        };
                    }
                    _ => {}
                },
                Action::ForceDelete => match app.tree_items.get(app.selected_index).cloned() {
                    Some(TreeNode::Workspace { ws, .. }) => {
                        // The tree node carries the workspace: key everything
                        // on its id (a by-name refetch could hit another
                        // repo's same-named workspace and its live session).
                        app.delete_workspace(&ws.id);
                    }
                    Some(TreeNode::Repo { id, .. }) => {
                        app.delete_repo(&id);
                    }
                    _ => {}
                },
                // The pane layer's actions never resolve from the tree map.
                // Listed rather than `_`, so a new tree action without an arm
                // here still fails to compile.
                Action::NewClaudeTab
                | Action::NewShellTab
                | Action::NewCodexTab
                | Action::NewGeminiTab
                | Action::NewOpencodeTab
                | Action::NewPiTab
                | Action::PrevTab
                | Action::NextTab
                | Action::LastTab
                | Action::RenameTab
                | Action::CloseTab
                | Action::Detach
                | Action::BackToTree => {}
            }
        }
    }
    Ok(KeyOutcome::Continue)
}

/// Route warnings/errors to `<state_dir>/kommand0.log` — they can't go to stderr
/// while the TUI owns the terminal (alt-screen). Best-effort: if the file can't
/// be opened, the app still starts (tracing calls just become no-ops).
fn init_logging() {
    let dir = AppState::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("kommand0.log"))
    {
        let _ = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false)
            .with_target(false)
            .try_init();
    }
}

/// Handle the few non-launching args (`--version`, `--help`) before the TUI
/// takes over the terminal. Returns the text to print, or `None` to launch.
/// (The TUI takes no other arguments — anything else just launches it.)
fn cli_short_circuit(args: &[String]) -> Option<String> {
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return Some(format!("kommand0 {}", env!("CARGO_PKG_VERSION")));
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Some(format!(
            "kommand0 {} — keyboard-first orchestrator for parallel Claude Code sessions\n\n\
             Usage: kommand0                    launch the TUI\n\
             \x20      kommand0 --profile <name>   run an isolated profile (own state, config, log, sessions, worktrees)\n\
             \x20      kommand0 --version          print version\n\n\
             Manage repos/workspaces from the CLI with `kmd` (see the README).",
            env!("CARGO_PKG_VERSION")
        ));
    }
    None
}

/// First `--profile <name>` / `--profile=<name>` anywhere in the args (later
/// duplicates are ignored — first wins; `kmd`/clap errors on duplicates
/// instead, a deliberate divergence). The space form takes the next arg
/// verbatim. `Err(message)` on a missing or empty value.
fn parse_profile_arg(args: &[String]) -> Result<Option<String>, String> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--profile" {
            return match it.next() {
                Some(v) => Ok(Some(v.clone())),
                None => Err("--profile requires a value".to_string()),
            };
        }
        if let Some(v) = arg.strip_prefix("--profile=") {
            if v.is_empty() {
                return Err("--profile requires a value".to_string());
            }
            return Ok(Some(v.to_string()));
        }
    }
    Ok(None)
}

/// Keyboard-enhancement flags requested when the terminal supports the Kitty
/// protocol. `REPORT_ALL_KEYS_AS_ESCAPE_CODES` routes even plain keys through
/// the CSI-u path; `REPORT_ALTERNATE_KEYS` must accompany it so the terminal
/// also reports the *shifted* codepoint. Without it `?` (Shift+/) arrives as
/// `Char('/')` + SHIFT, and `normalize()` drops SHIFT — collapsing `?`→`/`
/// (and `:`→`;`, `<`→`,`, `>`→`.`, uppercase letters, …), so help opened the
/// filter instead and the embedded pane typed `/` for `?`.
fn keyboard_enhancement_flags() -> crossterm::event::KeyboardEnhancementFlags {
    use crossterm::event::KeyboardEnhancementFlags as Flags;
    Flags::DISAMBIGUATE_ESCAPE_CODES | Flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | Flags::REPORT_ALTERNATE_KEYS
}

/// modifyOtherKeys mode 1 request / reset (`CSI >4;1m` / `CSI >4;0m`) — the
/// fallback for tmux, which never passes the kitty protocol through but,
/// with `extended-keys on` + `extended-keys-format csi-u`, delivers
/// Shift+Enter to a requesting pane app as `CSI 13;2u` (which crossterm
/// parses as Shift+Enter). Probed on tmux 3.7b: mode 1 suffices and leaves
/// ordinary keys (Ctrl+C, Tab, Ctrl+arrows, plain Enter) on their classic
/// encodings — mode 2 would rewrite far more keys for no extra gain here.
/// Both the explicit `>4;0m` and bare `>4m` reset there; the explicit form
/// is used.
const MODIFY_OTHER_KEYS_REQUEST: &str = "\x1b[>4;1m";
const MODIFY_OTHER_KEYS_RESET: &str = "\x1b[>4;0m";

/// One tmux server option (`tmux show -sv <name>`), raw stdout. Panic-free
/// and bounded (~2s, the run_gh timeout shape) so a wedged tmux server can't
/// hang startup. `None` when tmux is missing, errors (an older tmux without
/// the option), times out, or prints nothing.
fn tmux_option(name: &str) -> Option<String> {
    let child = std::process::Command::new("tmux")
        .args(["show", "-sv", name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = rx.recv_timeout(Duration::from_secs(2)).ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// Whether tmux will deliver modifyOtherKeys in the CSI u form crossterm
/// parses: `extended-keys` on/always AND `extended-keys-format` csi-u.
/// Takes raw `tmux show -sv` output (a trailing newline is fine). tmux 3.7
/// defaults are off/xterm — BOTH options must be configured — and an older
/// tmux where the query fails (`None`) counts as not delivering: with the
/// xterm format tmux answers `CSI 27;2;13~`, which crossterm cannot parse.
fn tmux_delivers_csi_u(extended_keys: Option<&str>, format: Option<&str>) -> bool {
    matches!(extended_keys.map(str::trim), Some("on") | Some("always"))
        && format.map(str::trim) == Some("csi-u")
}

/// Print a startup error and exit. Only for failures before the alt-screen
/// starts — stderr still reaches the terminal there.
fn die(msg: &str) -> ! {
    eprintln!("kommand0: {msg}");
    std::process::exit(1);
}

// One event loop task and no spawned tasks: worker threads would only idle.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    // Answer `--version`/`--help` before entering the alt-screen, where stdout
    // would be swallowed. (Kept first so `kommand0 --profile --help` prints
    // help and exits rather than treating `--help` as a profile name.)
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(msg) = cli_short_circuit(&args) {
        println!("{msg}");
        return Ok(());
    }
    // Profile errors (bad value, KOMMAND0_STATE_DIR conflict) exit here, while
    // stderr still reaches the terminal — the alt-screen starts below.
    let profile = match parse_profile_arg(&args) {
        Ok(p) => p,
        Err(e) => die(&e),
    };
    // --profile, else an inherited KOMMAND0_PROFILE (a profiled parent TUI
    // exports it to embedded sessions) — the effective name drives the label.
    let profile = match AppState::init_profile(profile.as_deref()) {
        Ok(name) => name,
        Err(e) => die(&e),
    };
    // Announce this instance: a shared flock on the profile's lock file,
    // held until the process exits (any exit path closes the fd), so a
    // `profile delete`/`rename` elsewhere refuses while we run. None under
    // KOMMAND0_STATE_DIR. Taken BEFORE the migration so no delete/rename
    // window opens between the two; creating locks/ cannot trip the
    // migration's idempotence guard, which checks profiles/ only. Also
    // before init_logging so a refusal fails fast, pre-alt-screen, without
    // recreating state dirs.
    let _profile_lock = match kommand0_core::lock::acquire_shared(&profile) {
        Ok(l) => l,
        Err(e) => die(&e.to_string()),
    };
    // Must run BEFORE init_logging(): that create_dir_all's the state dir,
    // which would create profiles/… first and trip the migration guard;
    // reordering this after init_logging silently orphans pre-profiles state.
    if let Err(e) = AppState::migrate_legacy_profiles() {
        die(&e.to_string());
    }
    init_logging();
    tracing::info!("kommand0 started");
    let mut terminal = ratatui::init();
    // DISAMBIGUATE_ESCAPE_CODES lets terminals report Shift+Enter distinctly from Enter
    let supports_enhanced_keys =
        crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    // tmux swallows the kitty protocol (the probe above returns false there),
    // but when its extended-keys options are set it delivers modified keys in
    // the CSI u form to a pane app that requests modifyOtherKeys — probe the
    // options now (cheap, read-only `tmux show`); the request itself is
    // written after the rest of the terminal setup, and reset in every
    // teardown path (normal exit + the panic hook).
    let tmux = std::env::var_os("TMUX").is_some();
    let tmux_extended_keys = tmux
        && !supports_enhanced_keys
        && tmux_delivers_csi_u(
            tmux_option("extended-keys").as_deref(),
            tmux_option("extended-keys-format").as_deref(),
        );
    // The hint only fires when tmux is NOT configured for CSI u delivery —
    // when it is, Shift+Enter just works and there is nothing to hint.
    let tmux_newline_hint = tmux && !supports_enhanced_keys && !tmux_extended_keys;
    // Panic safety net: we've entered raw mode + the alt-screen. `ratatui::init`
    // already installed a hook that restores the terminal on panic, but it does
    // NOT pop the keyboard-enhancement flags or disable mouse/bracketed-paste.
    // Wrap it: do our extra cleanup first, then chain ratatui's hook
    // (`prev_hook`), which leaves raw mode + the alt-screen and prints the
    // backtrace into the restored terminal. Without this, a panic in
    // draw/handle_key/tick would unwind past the teardown below and strand the
    // user on a scrambled screen.
    {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let mut out = std::io::stdout();
            if supports_enhanced_keys {
                let _ = crossterm::execute!(out, crossterm::event::PopKeyboardEnhancementFlags);
            }
            if tmux_extended_keys {
                let _ = crossterm::execute!(out, crossterm::style::Print(MODIFY_OTHER_KEYS_RESET));
            }
            let _ = crossterm::execute!(out, crossterm::event::DisableFocusChange);
            let _ = crossterm::execute!(out, crossterm::event::DisableBracketedPaste);
            let _ = crossterm::execute!(out, crossterm::event::DisableMouseCapture);
            prev_hook(info);
        }));
    }
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste)?;
    // Focus reporting (mode 1004): FocusGained/FocusLost feed the composite
    // focus synthesized for embedded children (App::sync_focus_states).
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableFocusChange)?;
    if supports_enhanced_keys {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::PushKeyboardEnhancementFlags(keyboard_enhancement_flags())
        );
    }
    if tmux_extended_keys {
        // Shift+Enter then arrives as `CSI 13;2u` → crossterm parses
        // Shift+Enter → the pane's existing mapping sends \n.
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::style::Print(MODIFY_OTHER_KEYS_REQUEST)
        );
    }
    let result = run(&mut terminal, profile, tmux_newline_hint).await;
    if supports_enhanced_keys {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::PopKeyboardEnhancementFlags
        );
    }
    if tmux_extended_keys {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::style::Print(MODIFY_OTHER_KEYS_RESET)
        );
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableFocusChange);
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    ratatui::restore();
    result
}

/// The shortest gap between two redraws that visible pane output causes
/// (~66fps).
const WAKE_REDRAW_CAP: Duration = Duration::from_millis(15);
/// How long a synchronized-output frame may hold visible output back before
/// the tick draws it anyway (a child that never closes its frame).
const SYNC_STALL_REDRAW: Duration = Duration::from_millis(100);

/// The event loop's redraw decisions, pulled out of `run` so they are
/// unit-tested: `seq` is the visible pane's output seq, `mid` whether it is
/// inside a synchronized-output frame.
#[derive(Default)]
struct Pacer {
    last_drawn_seq: Option<u64>,
    /// The last draw a wake caused: paces visible output. Input draws never
    /// count, so a key's echo is not held back.
    last_wake_draw: Option<Instant>,
    /// A deferred visible-output draw (the deadline arm).
    wake_draw_at: Option<Instant>,
    /// Since when visible output has been withheld for a frame in progress.
    withheld_since: Option<Instant>,
}

impl Pacer {
    /// After every draw, with the seq sampled before it.
    fn drew(&mut self, seq: Option<u64>) {
        self.last_drawn_seq = seq;
        self.withheld_since = None;
    }

    /// A pane produced output: draw now, at `wake_draw_at`, or not at all.
    fn on_wake(&mut self, now: Instant, seq: Option<u64>, mid: bool) -> bool {
        // Background-only output: the visible frame would be unchanged (a
        // resume storm in other workspaces must not peg the UI thread). Checked
        // first, so it never starts the stall timer.
        if seq == self.last_drawn_seq {
            return false;
        }
        if mid {
            self.withheld_since.get_or_insert(now);
            return false;
        }
        match self.last_wake_draw {
            // Defer rather than drop, so the burst's tail still shows.
            Some(t) if now < t + WAKE_REDRAW_CAP => {
                self.wake_draw_at.get_or_insert(t + WAKE_REDRAW_CAP);
                false
            }
            _ => {
                self.last_wake_draw = Some(now);
                self.wake_draw_at = None;
                true
            }
        }
    }

    /// The deferred draw is due. A mid-frame one is dropped: the frame's
    /// closing wake comes after the cap, so it draws at once.
    fn on_deadline(&mut self, now: Instant, seq: Option<u64>, mid: bool) -> bool {
        self.wake_draw_at = None;
        if mid || seq == self.last_drawn_seq {
            return false;
        }
        self.last_wake_draw = Some(now);
        true
    }

    /// The tick draws what it `changed`, and visible output still undrawn:
    /// outside a frame, or held back by one for `SYNC_STALL_REDRAW`.
    fn on_tick(&self, now: Instant, seq: Option<u64>, mid: bool, changed: bool) -> bool {
        let stalled = self
            .withheld_since
            .is_some_and(|t| now.saturating_duration_since(t) >= SYNC_STALL_REDRAW);
        changed || (seq != self.last_drawn_seq && (!mid || stalled))
    }
}

async fn run(
    terminal: &mut DefaultTerminal,
    profile: String,
    tmux_newline_hint: bool,
) -> anyhow::Result<()> {
    // A corrupt state.json degrades to default (backed up) + a warning, rather
    // than aborting startup.
    let (state, state_warning) = AppState::load_checked()?;
    let mut app = App::new(state);
    // Surface the (effective) profile in the tree title — hidden for the
    // default profile, so `--profile default` looks exactly like no flag.
    app.profile_label = (profile != DEFAULT_PROFILE).then_some(profile);
    // Load user config now (App::new keeps a hermetic default for tests). A
    // present-but-invalid file (or a bad keybinding) surfaces a warning in the
    // tree border, with full detail in the log.
    let (config, config_warning) = Config::load_checked();
    app.config = config;
    app.tree_width_pct = seed_tree_width(app.config.tree_width_pct);
    let (keymap, key_warnings) = keymap::KeyMap::build(&app.config.keybindings);
    app.keymap = keymap;
    let (theme, theme_warnings) =
        theme::Theme::build(app.config.theme.as_deref(), &app.config.theme_colors);
    app.theme = theme;
    let (notify_mode, notify_warning) = notify::NotifyMode::parse(app.config.notify.as_deref());
    app.notify_mode = notify_mode;
    let mut warnings: Vec<String> = state_warning.into_iter().chain(config_warning).collect();
    warnings.extend(key_warnings);
    warnings.extend(theme_warnings);
    warnings.extend(notify_warning);
    for w in &warnings {
        tracing::warn!("config: {w}");
    }
    // Not a config problem, but the tree border + log is the only passive
    // startup notify surface there is.
    if tmux_newline_hint {
        let hint = "tmux: for Shift+Enter newlines add 'set -s extended-keys on' and \
                    'set -s extended-keys-format csi-u' to tmux.conf, then restart tmux — \
                    or use Alt+Enter";
        tracing::info!("{hint}");
        warnings.push(hint.to_string());
    }
    app.config_warning = match warnings.len() {
        0 => None,
        1 => Some(warnings.remove(0)),
        n => Some(format!("{n} config issues — see kommand0.log")),
    };

    // A persisted `Running` is stale (no stream session is resurrected) — heal it.
    if app.normalize_stale_running() > 0 {
        app.save_state();
    }

    // Drop persisted Claude session ids for workspaces that no longer exist.
    let before = app.state.embedded_sessions.len();
    app.state.prune_embedded_sessions();
    if app.state.embedded_sessions.len() != before {
        app.save_state();
    }

    // Terminal input is read on a dedicated blocking thread rather than via
    // crossterm's async `EventStream`: that stream wedges after a rapid SIGWINCH
    // burst (its internal wake task stops delivering events, so keystrokes are
    // never seen again — see the `survives_a_resize_drag_without_wedging_input`
    // e2e test). A plain blocking `event::read()` loop has no such machinery. The thread
    // forwards every event over a channel into the select! loop below, and exits
    // when the receiver is dropped (app shutdown).
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    std::thread::spawn(move || {
        // `read()` erroring ends the `while let` (thread exits); a send error
        // means the receiver was dropped (app shutting down) so we stop too.
        while let Ok(ev) = crossterm::event::read() {
            if input_tx.send(ev).is_err() {
                break;
            }
        }
    });
    let mut tick_interval = tokio::time::interval(Duration::from_millis(50));

    // Embedded panes' reader threads ping this to force a coalesced repaint, so
    // keystroke echo in an embedded `claude` stays responsive (not 50ms-laggy).
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    app.embedded_wake = Some(wake_tx);

    // Off-loop git-status worker → event loop. The tick dispatches the rows
    // that are due (every row starts unchecked), so branch/diff status stays
    // current without ever blocking the render loop on a git call.
    let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel::<StatusMsg>();
    app.status_tx = Some(status_tx);

    // Off-loop PR/CI-status worker → event loop. The tick seeds it once the
    // first branch status lands (the PR lookup keys on the live HEAD branch),
    // then refreshes on a slow interval (one `gh pr list` per repo).
    let (pr_status_tx, mut pr_status_rx) =
        tokio::sync::mpsc::unbounded_channel::<HashMap<String, kommand0_core::PrStatus>>();
    app.pr_status_tx = Some(pr_status_tx);

    // Cleanup worker → event loop, carrying `(workspace_id, Ok(Cleaned) | Err(msg))`.
    let (cleanup_tx, mut cleanup_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, Result<Cleaned, String>)>();
    app.cleanup_tx = Some(cleanup_tx);

    // Repo-cleanup worker → event loop (the scan's plan, then the delete results).
    let (repo_cleanup_tx, mut repo_cleanup_rx) =
        tokio::sync::mpsc::unbounded_channel::<RepoCleanupMsg>();
    app.repo_cleanup_tx = Some(repo_cleanup_tx);

    // Profile-delete worker → event loop, carrying `(profile name, result)`.
    let (profile_delete_tx, mut profile_delete_rx) =
        tokio::sync::mpsc::unbounded_channel::<ProfileDeleteMsg>();
    app.profile_delete_tx = Some(profile_delete_tx);

    // Issue-resolve worker → event loop, carrying `(request id, result)`.
    let (issue_tx, mut issue_rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
    app.issue_tx = Some(issue_tx);
    let (pr_url_tx, mut pr_url_rx) = tokio::sync::mpsc::unbounded_channel::<Result<String, String>>();
    app.pr_url_tx = Some(pr_url_tx);

    // Review-diff worker → event loop, carrying `(request id, files)`.
    let (diff_tx, mut diff_rx) = tokio::sync::mpsc::unbounded_channel::<DiffMsg>();
    app.diff_tx = Some(diff_tx);

    // Delete worker → event loop, carrying `(what was deleted, outcome)`.
    let (delete_tx, mut delete_rx) = tokio::sync::mpsc::unbounded_channel::<DeleteMsg>();
    app.delete_tx = Some(delete_tx);

    // Create worker → event loop, carrying the made workspace or why not.
    let (create_tx, mut create_rx) = tokio::sync::mpsc::unbounded_channel::<CreateMsg>();
    app.create_tx = Some(create_tx);

    // Codex early-capture pollers → event loop, carrying the captured entry
    // as `(workspace_id, tab_id, "codex:<uuid>", spawn generation)`.
    let (codex_capture_tx, mut codex_capture_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, String, String, Instant)>();
    app.codex_capture_tx = Some(codex_capture_tx);

    // When the visible pane's output is drawn (see Pacer), and whether the arm
    // that just ran proved the next frame would be identical.
    let mut pacer = Pacer::default();
    let mut skip_draw = false;
    // A draw or key error ends the loop like a quit, so the teardown below
    // still runs; `run` returns the error after it.
    let mut loop_error: Option<anyhow::Error> = None;

    loop {
        if !skip_draw {
            // Seed the viewed session before drawing so a just-opened/just-switched
            // tab is never momentarily flagged "needs you" before the next tick.
            app.mark_active_viewed();
            // Edge-triggered focus synthesis for embedded children, once per frame:
            // covers every transition (terminal focus, Tree<->Embedded, tab and
            // workspace switches, a child opting in mid-run) without per-site wiring.
            app.sync_focus_states();
            // Sample BEFORE drawing: a read after could record a seq whose chunk
            // is not in the frame just drawn, silently skipping that output.
            let seq = app.visible_pane_seq();
            if let Err(e) = terminal.draw(|frame| render::ui(frame, &mut app)) {
                loop_error = Some(e.into());
                break;
            }
            pacer.drew(seq);
        }
        skip_draw = false;

        tokio::select! {
            _ = wake_rx.recv() => {
                // Drain any backlog so we coalesce into a single redraw.
                while wake_rx.try_recv().is_ok() {}
                // Invariant: this arm stays mutation-free beyond draining and
                // pacing. The seq-only comparison in the pacer relies on every
                // visible-pane identity change (tab/workspace switches, opens,
                // reaps) repainting: input always does, and the tick does
                // whenever its TickView changed.
                let (seq, mid) = (app.visible_pane_seq(), app.visible_pane_mid_frame());
                skip_draw = !pacer.on_wake(Instant::now(), seq, mid);
            }
            // A visible-output draw the wake arm deferred (a disabled branch's
            // sleep is built but never polled).
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                pacer.wake_draw_at.unwrap_or_else(Instant::now),
            )), if pacer.wake_draw_at.is_some() => {
                let (seq, mid) = (app.visible_pane_seq(), app.visible_pane_mid_frame());
                skip_draw = !pacer.on_deadline(Instant::now(), seq, mid);
            }
            Some(results) = status_rx.recv() => {
                // A status pass finished: merge it (an unchanged cache needs no
                // redraw) and allow the next pass.
                skip_draw = !app.apply_branch_status(results);
                app.status_inflight = false;
            }
            Some(pr_status) = pr_status_rx.recv() => {
                // A PR-status refresh finished: replace the cache wholesale (drops
                // entries for deleted workspaces / closed PRs) and allow the next.
                app.pr_status = pr_status;
                app.pr_status_inflight = false;
                if std::mem::take(&mut app.pr_status_rerun) {
                    app.request_pr_status_refresh();
                }
            }
            Some((req, result)) = issue_rx.recv() => {
                app.finish_issue_resolve(req, result);
            }
            Some(result) = pr_url_rx.recv() => {
                app.finish_pr_url(result);
            }
            Some((req, files)) = diff_rx.recv() => {
                app.finish_diff(req, files);
            }
            Some((ws_id, result)) = cleanup_rx.recv() => {
                app.on_cleanup_done(ws_id, result);
            }
            Some((target, outcome)) = delete_rx.recv() => {
                app.on_delete_done(target, outcome);
            }
            Some(result) = create_rx.recv() => {
                app.finish_create(result);
            }
            Some(msg) = repo_cleanup_rx.recv() => {
                app.repo_cleanup_inflight = None;
                match msg {
                    RepoCleanupMsg::Scanned(id, result) => app.on_repo_cleanup_scanned(id, result),
                    RepoCleanupMsg::Deleted(id, results, skipped) => {
                        app.on_repo_cleanup_deleted(id, results, skipped);
                    }
                }
            }
            Some((name, result)) = profile_delete_rx.recv() => {
                app.profile_delete_inflight = false;
                // The notice is one line and any-key-cleared; the log keeps
                // the full warning texts and the failure.
                match &result {
                    Ok((_, warnings)) => for w in warnings {
                        tracing::warn!("profile delete: {w}");
                    },
                    Err(e) => tracing::warn!("profile delete '{name}' failed: {e}"),
                }
                app.profile_notice = Some(profile_delete_notice(&name, &result));
            }
            Some((ws_id, tab_id, captured, generation)) = codex_capture_rx.recv() => {
                // `app` holds `codex_capture_tx` for the loop's lifetime, so
                // recv() can never yield None while the loop runs (same
                // pattern as the worker arms above).
                app.apply_codex_capture(&ws_id, &tab_id, &captured, generation);
            }
            maybe_event = input_rx.recv() => {
                let Some(event) = maybe_event else { break; }; // reader thread ended
                match event {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        match handle_key(&mut app, key).await {
                            Ok(KeyOutcome::Quit) => break,
                            Ok(KeyOutcome::Continue) => {}
                            Err(e) => {
                                loop_error = Some(e);
                                break;
                            }
                        }
                    }
                    Event::Resize(_, _) => {
                        // No-op: the redraw at the top of the loop re-queries the
                        // terminal size (ratatui autoresize) and repaints, so a
                        // resize needs no explicit handling. (Input is read on a
                        // blocking thread above because crossterm's async
                        // EventStream wedges on a rapid resize burst.)
                    }
                    // Terminal focus (mode 1004, enabled at startup). Handled
                    // here at the top level on purpose: these aren't keys, so
                    // no overlay/focus guard may swallow them — the composite
                    // focus for embedded children must always track reality.
                    Event::FocusGained => app.terminal_focused = true,
                    Event::FocusLost => app.terminal_focused = false,
                    Event::Paste(text) => {
                        app.prefix_armed = false;
                        // Bracketed paste arrives as one event (not Char keys).
                        // Route it with the SAME precedence handle_key uses: the
                        // embedded pane wins unless a modal is up, then modal →
                        // palette → filter. The pane must be checked first because
                        // a stale `/` filter can coexist with a mouse-opened pane
                        // (toggle_embedded leaves filter_input set, and handle_key
                        // checks embedded before filter too) — routing filter first
                        // would steal the pane's paste. Help swallows keys and
                        // implies Focus::Tree, so it falls through to a no-op here,
                        // matching its key behavior.
                        if app.show_diff {
                            // The diff overlay owns input (its key handler swallows
                            // too) — don't leak a paste to the tree/filter behind it.
                        } else if let Some(s) = app.settings.as_mut() {
                            // Settings owns the screen (implies Focus::Tree); paste
                            // only lands in an open field edit, else it's dropped.
                            if let Some(edit) = s.edit.as_mut() {
                                edit.paste(&text);
                            }
                        } else if app.focus == Focus::Embedded && !app.modal.is_active() {
                            // Forward raw to the embedded app as a bracketed paste
                            // (claude enables it, so a multi-line paste stays one
                            // block). Keep newlines here — the pane wants them.
                            let sent = app.active_pane_mut().map(|pane| {
                                let mut bytes = b"\x1b[200~".to_vec();
                                bytes.extend_from_slice(text.as_bytes());
                                bytes.extend_from_slice(b"\x1b[201~");
                                let _ = pane.send(&bytes);
                            });
                            if sent.is_none() {
                                app.leave_to_tree();
                            }
                        } else if app.modal.is_active() {
                            modal::handle_modal_paste(&mut app.modal, &text);
                        } else if let Some(p) = app.palette.as_mut() {
                            p.paste(&text);
                        } else if app.filter_input {
                            handle_filter_paste(&mut app, &text);
                        }
                    }
                    Event::Mouse(mouse_event) => {
                        // A pointer move changes the screen only through the
                        // hover, or by dropping a selection under an overlay.
                        let before = (app.hovered_region(), app.pane_selection.is_some());
                        if app.show_diff {
                            mouse::handle_diff_mouse(&mut app, mouse_event);
                        } else if app.overlay_active() {
                            // An overlay owns the screen — ignore mouse (don't leak
                            // stray clicks to the tree/embedded claude behind it; a
                            // leaked click could even open a modal and orphan the
                            // palette, which captures keys after the modal block).
                            // An overlay opening mid-drag must not strand the flag.
                            // (Inside the select! loop — unit-unreachable;
                            // review-only coverage.)
                            app.dragging_divider = false;
                            app.pane_selection = None;
                        } else if mouse::handle_divider_drag(&mut app, mouse_event) {
                            // A tree/content border drag — consumed; don't route on.
                        } else if mouse::handle_selection(
                            &mut app,
                            mouse_event,
                            &mut std::io::stdout(),
                        ) {
                            // A drag-selection gesture over a mouse-less embedded
                            // pane (before the focus split on purpose: a Down from
                            // the tree both focuses and anchors). OSC 52 copy
                            // happens on release, inside handle_selection.
                        } else if app.focus == Focus::Embedded {
                            app.handle_embedded_mouse(mouse_event);
                        } else {
                            mouse::handle_mouse(&mut app, mouse_event);
                        }
                        skip_draw = matches!(mouse_event.kind, MouseEventKind::Moved)
                            && (app.hovered_region(), app.pane_selection.is_some()) == before;
                    }
                    _ => {}
                }

                // Process pending button actions (from mouse clicks)
                // No prefix clear here: every click that queues one went
                // through handle_selection's mouse-down clear first.
                if let Some(action) = app.pending_button_action.take() {
                    match action {
                        // Detail-pane first button, [Claude] or [Open] (uses selected workspace)
                        buttons::HitAction::StartSession => {
                            app.toggle_embedded();
                        }
                        // Tree-icon start/resume/retry buttons: open the embedded claude.
                        buttons::HitAction::StartSessionFor { workspace_id }
                        | buttons::HitAction::ResumeSessionFor { workspace_id }
                        | buttons::HitAction::RetrySessionFor { workspace_id } => {
                            app.embed_workspace_by_id(&workspace_id);
                        }
                        // Session tab strip: select a tab, or open a new one.
                        buttons::HitAction::SelectSessionTab { workspace_id, index } => {
                            app.select_session_tab(&workspace_id, index);
                        }
                        buttons::HitAction::NewSessionTab { workspace_id, kind } => {
                            app.new_tab(kind, &workspace_id);
                        }
                        buttons::HitAction::CleanupWorkspaceFor { workspace_id } => {
                            app.cleanup_workspace_prompt(&workspace_id);
                        }
                        buttons::HitAction::CleanupRepoFor { repo_id } => {
                            app.repo_cleanup_requested(&repo_id);
                        }
                        buttons::HitAction::StopSessionFor { workspace_id } => {
                            // The mouse twin of detach: entries survive, so give
                            // the capture-kind panes their exit-hint capture too.
                            app.capture_panes_on_teardown(Some(&workspace_id));
                            app.drop_panes(&workspace_id);
                            if let Some(session_id) = app.state.find_session_by_workspace(&workspace_id)
                                .filter(|s| s.status == SessionStatus::Running)
                                .map(|s| s.id.clone())
                            {
                                let _ = app.state.update_session_status(&session_id, SessionStatus::Stopped);
                                app.update_active_session();
                            }
                            app.status_checked.remove(&workspace_id);
                        }
                        buttons::HitAction::FocusComposerFor { workspace_id } => {
                            // Focus the embedded claude for the given workspace.
                            if app.embedded.contains_key(&workspace_id) {
                                app.embed_workspace_by_id(&workspace_id);
                            }
                        }
                        buttons::HitAction::ToggleIconsFor { workspace_id } => {
                            // Toggle force-expanded icons for narrow pane
                            if app.expanded_icon_rows.contains(&workspace_id) {
                                app.expanded_icon_rows.remove(&workspace_id);
                            } else {
                                app.expanded_icon_rows.insert(workspace_id);
                            }
                        }
                        buttons::HitAction::DeleteWorkspaceFor { workspace_id } => {
                            // A row already gone is the helper's no-op. Event
                            // loop only, so unit tests cover it through `D`.
                            app.delete_workspace(&workspace_id);
                        }
                        buttons::HitAction::DeleteRepoFor { repo_id } => {
                            // Event loop only, so unit tests cover it through `D`.
                            app.delete_repo(&repo_id);
                        }
                        buttons::HitAction::AddWorkspaceFor { repo_id } => {
                            // Open modal to add workspace to this repo
                            if let Some(repo) = app.state.repos.iter().find(|r| r.id == repo_id).cloned() {
                                app.open_add_workspace_modal(repo_id, repo.name);
                            }
                        }
                        buttons::HitAction::AddRepo => app.open_add_repo_modal(),
                    }
                }
            }
            _ = tick_interval.tick() => {
                let now = Instant::now();
                let changed = app.tick(now);
                let (seq, mid) = (app.visible_pane_seq(), app.visible_pane_mid_frame());
                skip_draw = !pacer.on_tick(now, seq, mid, changed);
            }
        }
    }

    // Every loop exit lands here. Quitting may wait below (live panes, kill
    // threads, a profile delete, a create): say so on screen first.
    let waits = !app.embedded.is_empty()
        || app.teardowns.iter().any(|(_, h)| !h.is_finished())
        || app.profile_delete_join.as_ref().is_some_and(|h| !h.is_finished())
        || app.create.is_some();
    if waits {
        app.profile_notice = Some(("Finishing background work…".to_string(), false));
        let _ = terminal.draw(|frame| render::ui(frame, &mut app));
    }

    // A profile delete still in flight (the quit guard covers key-driven
    // quits, but the input channel can close under it) must finish before
    // any teardown: exiting mid-remove_dir_all would leave half a profile.
    // A finished worker joins immediately.
    if let Some(handle) = app.profile_delete_join.take() {
        let _ = handle.join();
    }

    // The quit window for codex early capture: a queued poller result can no
    // longer be received by the loop, and losing it would leave the tab's
    // `tab-` sentinel forever (codex prints no hint on SIGTERM). Drain the
    // queue, then give every codex tab still on its sentinel one final
    // synchronous store scan; each adoption persists itself. Repeated after
    // the teardown below for anything landing during it.
    while let Ok((ws_id, tab_id, captured, generation)) = codex_capture_rx.try_recv() {
        app.apply_codex_capture(&ws_id, &tab_id, &captured, generation);
    }
    if let Some(store) = kommand0_core::codex_sessions_dir() {
        app.sweep_codex_captures(&store);
    }
    // Tear down all embedded panes in one shared grace period (not N×250ms).
    app.shutdown_panes();
    // Closed tabs and detaches may still be in their grace: a child that
    // ignores SIGHUP would outlive us.
    app.join_teardowns();
    // A follow must not start `gh` now.
    app.pr_status_tx = None;
    // A create still making its worktree gets a bounded wait, then is adopted
    // and saved; past it, its dir and branch are left behind unregistered.
    if let Some(c) = &app.create {
        let what = format!("{:?} (branch {:?}) in {}", c.input, c.branch, c.repo_name);
        match tokio::time::timeout(CREATE_QUIT_WAIT, create_rx.recv()).await {
            Ok(Some(result)) => app.finish_create(result),
            _ => tracing::warn!("quit: abandoned creating workspace {what}"),
        }
    }
    // Cleanup and delete replies already in get saved; one still running is
    // abandoned (its row stays in state, and deleting it again finishes the
    // job).
    while let Ok((ws_id, result)) = cleanup_rx.try_recv() {
        app.on_cleanup_done(ws_id, result);
    }
    while let Ok((target, outcome)) = delete_rx.try_recv() {
        app.on_delete_done(target, outcome);
    }
    // The teardown window: shutdown_panes itself takes up to ~1.75s (the
    // SIGTERM capture grace plus the SIGHUP grace), and a poller event or a
    // rollout landing DURING it would be lost with the sentinel kept
    // forever. The panes are dead now, but `embedded` still holds the tabs
    // (the teardown kills processes, it never clears the map) and the sweep
    // needs no live pane, so drain and sweep once more before exiting.
    while let Ok((ws_id, tab_id, captured, generation)) = codex_capture_rx.try_recv() {
        app.apply_codex_capture(&ws_id, &tab_id, &captured, generation);
    }
    if let Some(store) = kommand0_core::codex_sessions_dir() {
        app.sweep_codex_captures(&store);
    }
    loop_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // These two Kitty-protocol flags must travel together: REPORT_ALL_KEYS_AS_ESCAPE_CODES
    // routes shifted keys through CSI-u, and REPORT_ALTERNATE_KEYS is what makes the
    // terminal report the shifted codepoint. The behavioral contract they enable
    // (`?` resolves to Help, not Filter) is pinned in keymap.rs::shifted_symbols_resolve.
    #[test]
    fn enhancement_flags_pair_alternate_with_report_all() {
        use crossterm::event::KeyboardEnhancementFlags as Flags;
        let flags = keyboard_enhancement_flags();
        assert!(flags.contains(Flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES));
        assert!(flags.contains(Flags::REPORT_ALTERNATE_KEYS));
    }

    #[test]
    fn translate_mouse_maps_content_and_rejects_strip_and_border() {
        // Right pane x=30,w=70 -> inner x=31,y=1; the active pane content starts
        // below the 1-row tab strip, at (31, 2).
        let area = ratatui::layout::Rect::new(30, 0, 70, 30);
        assert_eq!(translate_mouse(area, 31, 2), Some((0, 0))); // top-left content cell
        assert_eq!(translate_mouse(area, 59, 11), Some((28, 9)));
        // Rejected: borders, the tab strip row, and the tree pane.
        assert_eq!(translate_mouse(area, 30, 5), None); // left border
        assert_eq!(translate_mouse(area, 50, 0), None); // top border
        assert_eq!(translate_mouse(area, 50, 1), None); // tab strip row
        assert_eq!(translate_mouse(area, 10, 5), None); // tree pane
        assert_eq!(translate_mouse(area, 99, 5), None); // right border
        assert_eq!(translate_mouse(area, 50, 29), None); // bottom border
    }

    fn test_app() -> App {
        // Redirect persistence to a hermetic per-process temp dir so tests that
        // save (archive, rename, close-session) never touch the dev's
        // `.kommand0-dev`. Set once, early, to a single value.
        use std::sync::Once;
        static STATE_DIR: Once = Once::new();
        STATE_DIR.call_once(|| {
            let dir = std::env::temp_dir().join(format!("kommand0-tests-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            unsafe { std::env::set_var("KOMMAND0_STATE_DIR", &dir) };
        });

        let mut state = AppState::default();
        state.repos.push(RepoEntry {
            id: "r1".into(),
            name: "alpha".into(),
            path: "/tmp/alpha".into(),
            added_at: None,
        });
        state.repos.push(RepoEntry {
            id: "r2".into(),
            name: "beta".into(),
            path: "/tmp/beta".into(),
            added_at: None,
        });
        state.workspaces.push(Workspace {
            id: "w1".into(),
            name: "ws-one".into(),
            repo_id: "r1".into(),
            working_dir: "/tmp/alpha".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        let mut app = App::new(state);
        // Every test that commits a setting writes to `config_path` — give each
        // App its own file (the KOMMAND0_STATE_DIR above is process-wide, so
        // the effective_path default would race under parallel tests).
        static NEXT_CONFIG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT_CONFIG.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        app.config_path = std::env::temp_dir().join(format!(
            "kommand0-tests-{}-config-{n}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&app.config_path); // stale file from a reused pid
        app
    }

    async fn press(app: &mut App, code: KeyCode) -> KeyOutcome {
        handle_key(app, key(code)).await.unwrap()
    }

    /// Repo names in tree order, ignoring workspace/hint rows.
    fn tree_repos(app: &App) -> Vec<String> {
        app.tree_items
            .iter()
            .filter_map(|n| match n {
                TreeNode::Repo { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Workspace names in tree order.
    fn tree_workspaces(app: &App) -> Vec<String> {
        app.tree_items
            .iter()
            .filter_map(|n| match n {
                TreeNode::Workspace { ws, .. } => Some(ws.name.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn s_cycles_the_repo_name_sort_through_off() {
        // test_app seeds alpha then beta, so the manual order is already A→Z:
        // rename so a sort is observable.
        let mut app = test_app();
        app.state.repos[0].name = "zulu".into();
        app.repos = app.state.repos.clone();
        app.rebuild_tree();
        assert_eq!(tree_repos(&app), ["zulu", "beta"], "manual order");

        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(tree_repos(&app), ["beta", "zulu"], "asc");
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(tree_repos(&app), ["zulu", "beta"], "desc");
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(app.state.repo_sort, kommand0_core::SortMode::Manual);
        assert_eq!(tree_repos(&app), ["zulu", "beta"], "off, the saved order");
    }

    #[tokio::test]
    async fn t_sorts_by_date_added_and_is_exclusive_with_s() {
        let mut app = test_app();
        app.state.repos[0].added_at = Some(100); // alpha, older
        app.state.repos[1].added_at = Some(200); // beta, newer
        app.repos = app.state.repos.clone();

        press(&mut app, KeyCode::Char('t')).await;
        assert_eq!(tree_repos(&app), ["alpha", "beta"], "oldest first");
        press(&mut app, KeyCode::Char('t')).await;
        assert_eq!(tree_repos(&app), ["beta", "alpha"], "newest first");

        // The name toggle takes over rather than stacking on the date sort.
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(app.state.repo_sort, kommand0_core::SortMode::NameAsc);
    }

    #[tokio::test]
    async fn shift_j_k_move_the_selected_repo_and_carry_the_cursor() {
        let mut app = test_app();
        app.selected_index = 0; // alpha
        press(&mut app, KeyCode::Char('J')).await;
        assert_eq!(tree_repos(&app), ["beta", "alpha"]);
        assert_eq!(app.state.repos[1].name, "alpha", "the saved order moved too");
        assert!(
            matches!(&app.tree_items[app.selected_index], TreeNode::Repo { id, .. } if id == "r1"),
            "the cursor followed the item it moved"
        );

        press(&mut app, KeyCode::Char('K')).await;
        assert_eq!(tree_repos(&app), ["alpha", "beta"]);
    }

    #[tokio::test]
    async fn moving_at_the_edge_does_nothing() {
        let mut app = test_app();
        app.selected_index = 0; // alpha, already first
        press(&mut app, KeyCode::Char('K')).await;
        assert_eq!(tree_repos(&app), ["alpha", "beta"]);
        assert_eq!(app.selected_index, 0);
    }

    #[tokio::test]
    async fn moving_while_sorted_freezes_the_visible_order() {
        // The headline flow: sort, nudge, and the nudged order is what "off"
        // returns to from then on.
        let mut app = test_app();
        press(&mut app, KeyCode::Char('s')).await; // name asc: alpha, beta
        press(&mut app, KeyCode::Char('s')).await; // name desc: beta, alpha
        assert_eq!(tree_repos(&app), ["beta", "alpha"]);

        app.selected_index = 0; // beta
        press(&mut app, KeyCode::Char('J')).await;
        assert_eq!(app.state.repo_sort, kommand0_core::SortMode::Manual, "the move wins");
        assert_eq!(tree_repos(&app), ["alpha", "beta"]);

        // Round-trip through a sort and back: the edited manual order survives.
        press(&mut app, KeyCode::Char('s')).await; // asc
        press(&mut app, KeyCode::Char('s')).await; // desc
        press(&mut app, KeyCode::Char('s')).await; // off
        assert_eq!(tree_repos(&app), ["alpha", "beta"]);
    }

    #[tokio::test]
    async fn the_sort_toggle_follows_the_selected_row_s_level() {
        let mut app = test_app();
        app.state.workspaces.push(Workspace {
            id: "w2".into(),
            name: "aardvark".into(),
            repo_id: "r1".into(),
            working_dir: "/tmp/alpha".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        app.workspaces = app.state.workspaces.clone();
        app.expanded.insert("r1".into());
        app.rebuild_tree();
        assert_eq!(tree_workspaces(&app), ["ws-one", "aardvark"], "manual order");

        // On a repo row, `s` is the repo sort.
        app.selected_index = 0;
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(app.state.repo_sort, kommand0_core::SortMode::NameAsc);
        assert_eq!(app.state.workspace_sort, kommand0_core::SortMode::Manual);

        // On a workspace row, the same key is the workspace sort.
        let ws_row = app
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Workspace { .. }))
            .expect("a workspace row");
        app.selected_index = ws_row;
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(app.state.workspace_sort, kommand0_core::SortMode::NameAsc);
        assert_eq!(app.state.repo_sort, kommand0_core::SortMode::NameAsc, "repo sort untouched");
        assert_eq!(tree_workspaces(&app), ["aardvark", "ws-one"]);
    }

    #[tokio::test]
    async fn moving_under_a_filter_swaps_the_rows_that_are_on_screen() {
        // Storage order is alpha, beta, alpaca. The filter "alp" hides beta,
        // which sits *between* the two visible rows: moving alpaca up must put
        // it above alpha, not silently trade places with the hidden beta.
        let mut app = test_app();
        app.state.repos.push(RepoEntry {
            id: "r3".into(),
            name: "alpaca".into(),
            path: "/tmp/alpaca".into(),
            added_at: None,
        });
        // A repo with no matching workspaces is dropped from a filtered tree,
        // so give alpaca one.
        app.state.workspaces.push(Workspace {
            id: "w3".into(),
            name: "ws-three".into(),
            repo_id: "r3".into(),
            working_dir: "/tmp/alpaca".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        app.repos = app.state.repos.clone();
        app.workspaces = app.state.workspaces.clone();
        app.filter_query = "alp".into();
        app.rebuild_tree();
        assert_eq!(tree_repos(&app), ["alpha", "alpaca"], "beta is filtered out");

        app.selected_index = app
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Repo { id, .. } if id == "r3"))
            .expect("alpaca row");
        press(&mut app, KeyCode::Char('K')).await;
        assert_eq!(tree_repos(&app), ["alpaca", "alpha"], "swapped with what was on screen");

        // Clearing the filter shows where the hidden repo actually ended up.
        app.filter_query.clear();
        app.rebuild_tree();
        assert_eq!(tree_repos(&app), ["alpaca", "beta", "alpha"]);
    }

    #[tokio::test]
    async fn a_repo_move_skips_over_the_workspaces_between_repo_rows() {
        // alpha is expanded, so its workspace row sits between the two repo
        // headers: moving alpha down must land past beta, not inside itself.
        let mut app = test_app();
        app.expanded.insert("r1".into());
        app.rebuild_tree();
        app.selected_index = 0; // alpha
        press(&mut app, KeyCode::Char('J')).await;
        assert_eq!(tree_repos(&app), ["beta", "alpha"]);
    }

    #[tokio::test]
    async fn a_workspace_cannot_be_moved_out_of_its_repo() {
        let mut app = test_app();
        app.state.workspaces.push(Workspace {
            id: "x1".into(),
            name: "other".into(),
            repo_id: "r2".into(),
            working_dir: "/tmp/beta".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        app.workspaces = app.state.workspaces.clone();
        app.expanded.insert("r1".into());
        app.expanded.insert("r2".into());
        app.rebuild_tree();

        // ws-one is r1's only workspace; the next workspace row below belongs
        // to r2, with a repo header in between.
        let ws_one = app
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Workspace { ws, .. } if ws.id == "w1"))
            .expect("ws-one row");
        app.selected_index = ws_one;
        press(&mut app, KeyCode::Char('J')).await;
        assert_eq!(tree_workspaces(&app), ["ws-one", "other"], "unchanged");
        assert_eq!(app.selected_index, ws_one, "and the cursor stayed put");
    }

    #[tokio::test]
    async fn moving_a_workspace_stays_inside_its_repo() {
        let mut app = test_app();
        app.state.workspaces.push(Workspace {
            id: "w2".into(),
            name: "ws-two".into(),
            repo_id: "r1".into(),
            working_dir: "/tmp/alpha".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        // A workspace of the OTHER repo sits between them in the flat vector.
        app.state.workspaces.insert(
            1,
            Workspace {
                id: "x1".into(),
                name: "other".into(),
                repo_id: "r2".into(),
                working_dir: "/tmp/beta".into(),
                active: true,
                created_at: 0,
                worktree_path: None,
                branch_name: None,
            },
        );
        app.workspaces = app.state.workspaces.clone();
        app.expanded.insert("r1".into());
        app.expanded.insert("r2".into());
        app.rebuild_tree();

        let ws_two = app
            .tree_items
            .iter()
            .position(|n| matches!(n, TreeNode::Workspace { ws, .. } if ws.id == "w2"))
            .expect("ws-two row");
        app.selected_index = ws_two;
        press(&mut app, KeyCode::Char('K')).await;
        assert_eq!(tree_workspaces(&app), ["ws-two", "ws-one", "other"]);
    }

    #[test]
    fn seed_tree_width_defaults_and_clamps() {
        assert_eq!(seed_tree_width(None), TREE_WIDTH_DEFAULT);
        assert_eq!(seed_tree_width(Some(5)), TREE_WIDTH_MIN); // below min
        assert_eq!(seed_tree_width(Some(999)), TREE_WIDTH_MAX); // above max
        assert_eq!(seed_tree_width(Some(40)), 40); // in range, unchanged
    }

    #[test]
    fn shrink_and_widen_tree_clamp_at_bounds() {
        let mut app = test_app();

        app.tree_width_pct = TREE_WIDTH_MIN;
        app.shrink_tree();
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MIN, "shrink @min stays at min");

        app.tree_width_pct = TREE_WIDTH_MAX;
        app.widen_tree();
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MAX, "widen @max stays at max");

        app.tree_width_pct = 30;
        app.shrink_tree();
        assert_eq!(app.tree_width_pct, 25);

        app.tree_width_pct = 30;
        app.widen_tree();
        assert_eq!(app.tree_width_pct, 35);
    }

    #[test]
    fn set_tree_width_pct_clamps() {
        let mut app = test_app();
        app.set_tree_width_pct(5);
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MIN); // below min
        app.set_tree_width_pct(95);
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MAX); // above max
        app.set_tree_width_pct(40);
        assert_eq!(app.tree_width_pct, 40); // in range, unchanged
    }

    #[test]
    fn divider_drag_lifecycle() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let ev = |kind, column| MouseEvent {
            kind,
            column,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        let mut app = test_app();
        // tree width 30 in a body of 100 → divider col 29.
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        app.pane_areas.body = ratatui::layout::Rect::new(0, 0, 100, 8);
        app.tree_width_pct = 30;

        // Down on the divider grabs it; width unchanged until the drag.
        assert!(mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Down(MouseButton::Left), 29)
        ));
        assert!(app.dragging_divider);
        assert_eq!(app.tree_width_pct, 30, "grab alone must not resize");

        // Drag far from the divider still resizes (no per-Drag hit-test): col 49
        // in a width-100 body → 50%, and the event stays consumed.
        assert!(mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Drag(MouseButton::Left), 49)
        ));
        assert_eq!(app.tree_width_pct, 50);

        // A drag past the max clamps to TREE_WIDTH_MAX.
        assert!(mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Drag(MouseButton::Left), 90)
        ));
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MAX);

        // Up ends the drag.
        assert!(mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Up(MouseButton::Left), 90)
        ));
        assert!(!app.dragging_divider);

        // A Down off the divider is not consumed (normal routing still runs).
        assert!(!mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Down(MouseButton::Left), 5)
        ));

        // With the flag clear, Drag/Up are not consumed and don't resize —
        // the gate that keeps drag-select / scroll routing alive.
        let before = app.tree_width_pct;
        assert!(!mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Drag(MouseButton::Left), 10)
        ));
        assert!(!mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Up(MouseButton::Left), 10)
        ));
        assert_eq!(app.tree_width_pct, before, "no resize while not dragging");

        // Release-safety: a stray non-Drag/Up event mid-drag (the `_` arm) ends
        // the grab and routes on — the flag can never get stranded true.
        assert!(mouse::handle_divider_drag(
            &mut app,
            ev(MouseEventKind::Down(MouseButton::Left), 29)
        ));
        assert!(app.dragging_divider, "re-grabbed the divider");
        let held = app.tree_width_pct;
        assert!(
            !mouse::handle_divider_drag(&mut app, ev(MouseEventKind::ScrollDown, 5)),
            "a stray event mid-drag is not consumed"
        );
        assert!(!app.dragging_divider, "stray event cleared the drag flag");
        assert_eq!(app.tree_width_pct, held, "stray event didn't resize");
    }

    fn mk_ws(id: &str, name: &str, repo: &str, branch: Option<&str>) -> Workspace {
        Workspace {
            id: id.into(),
            name: name.into(),
            repo_id: repo.into(),
            working_dir: "/tmp".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: branch.map(Into::into),
        }
    }

    fn ws_names(app: &App) -> Vec<String> {
        app.tree_items
            .iter()
            .filter_map(|n| match n {
                TreeNode::Workspace { ws, .. } => Some(ws.name.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn rebuild_tree_filters_by_name_and_branch() {
        let mut app = test_app();
        app.workspaces = vec![
            mk_ws("w1", "auth-refactor", "r1", None),
            mk_ws("w2", "docs", "r1", None),
            mk_ws("w3", "misc", "r1", Some("billing")),
            mk_ws("w4", "ui", "r2", None),
        ];
        app.expanded.insert("r1".to_string());
        app.expanded.insert("r2".to_string());

        // Name match.
        app.filter_query = "auth".into();
        app.rebuild_tree();
        assert_eq!(ws_names(&app), vec!["auth-refactor"]);
        assert!(
            !app.tree_items.iter().any(|n| matches!(n, TreeNode::Hint { .. })),
            "no hint rows while filtering"
        );

        // Branch match (workspace name doesn't contain the query).
        app.filter_query = "billing".into();
        app.rebuild_tree();
        assert_eq!(ws_names(&app), vec!["misc"]);

        // A match in repo r2 force-expands r2 even though r1 is also expanded.
        app.filter_query = "ui".into();
        app.rebuild_tree();
        assert_eq!(ws_names(&app), vec!["ui"]);

        // Empty query => no filter (all four shown).
        app.filter_query.clear();
        app.rebuild_tree();
        assert_eq!(ws_names(&app).len(), 4);
    }

    #[test]
    fn paste_appends_to_filter_query_and_reapplies() {
        let mut app = test_app();
        app.workspaces = vec![
            mk_ws("w1", "auth", "r1", None),
            mk_ws("w2", "docs", "r1", None),
        ];
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.filter_input = true;

        handle_filter_paste(&mut app, "au\n"); // newline stripped
        assert_eq!(app.filter_query, "au", "control chars stripped, text appended");
        assert_eq!(ws_names(&app), vec!["auth"], "the filter is re-applied after paste");
    }

    #[test]
    fn paste_of_only_control_chars_leaves_the_filter_untouched() {
        let mut app = test_app();
        app.filter_query = "keep".into();
        app.filter_input = true;
        handle_filter_paste(&mut app, "\n\t");
        assert_eq!(app.filter_query, "keep", "a paste that sanitizes to nothing is a no-op");
    }

    #[tokio::test]
    async fn slash_filters_and_q_does_not_quit_while_typing() {
        let mut app = test_app();
        app.workspaces = vec![
            mk_ws("w1", "auth", "r1", None),
            mk_ws("w2", "docs", "r1", None),
        ];
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();

        press(&mut app, KeyCode::Char('/')).await;
        assert!(app.filter_input, "slash enters filter input");

        // A literal 'q' must edit the query, not quit the app.
        let outcome = press(&mut app, KeyCode::Char('q')).await;
        assert_eq!(outcome, KeyOutcome::Continue, "q while typing must not quit");
        assert_eq!(app.filter_query, "q");

        press(&mut app, KeyCode::Backspace).await;
        for c in "au".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        assert_eq!(app.filter_query, "au");
        assert_eq!(ws_names(&app), vec!["auth"], "tree narrows live");

        press(&mut app, KeyCode::Esc).await;
        assert!(!app.filter_input && app.filter_query.is_empty(), "Esc clears the filter");
        assert_eq!(ws_names(&app).len(), 2, "tree restored");
    }

    #[tokio::test]
    async fn filter_to_zero_matches_is_safe_and_enter_keeps_the_filter() {
        let mut app = test_app();
        app.workspaces = vec![mk_ws("w1", "auth", "r1", None)];
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();

        press(&mut app, KeyCode::Char('/')).await;
        for c in "zzz".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        // No match: the tree is empty, selection stays in-range, nothing panics.
        assert!(app.tree_items.is_empty());
        assert!(app.selected_workspace().is_none());

        // Narrow back to a match, then Enter keeps the filter applied for nav.
        for _ in 0..3 {
            press(&mut app, KeyCode::Backspace).await;
        }
        for c in "au".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;
        assert!(!app.filter_input, "Enter exits input mode");
        assert_eq!(app.filter_query, "au", "Enter keeps the query applied");
        assert_eq!(ws_names(&app), vec!["auth"]);
        // Navigation works on the filtered tree (j/k reach the handlers now).
        assert!(app.selected_workspace().is_some());
    }

    #[test]
    fn expanded_empty_repo_shows_press_w_hint() {
        let mut app = test_app();
        // r2 (from test_app) has no workspaces; expanding it surfaces the hint
        // that points at the in-TUI `w` key.
        app.expanded.insert("r2".to_string());
        app.rebuild_tree();
        assert!(
            app.tree_items.iter().any(|n| matches!(
                n,
                TreeNode::Hint { text } if text.as_str() == "(no workspaces — press w to add)"
            )),
            "an expanded empty repo guides the user to press w"
        );
    }

    #[tokio::test]
    async fn adding_a_repo_auto_expands_it() {
        let mut app = test_app();
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        // Submit the Add-Repo modal pre-filled with a real directory.
        app.modal = modal::ModalState::AddRepo {
            input: path.clone(),
            cursor: path.len(),
            error: None,
            completions: Vec::new(),
            completion_index: None,
        };
        press(&mut app, KeyCode::Enter).await;

        // The freshly added repo is tracked, auto-expanded, and immediately shows
        // its "press w" hint (no extra expand keypress needed).
        let new = app
            .state
            .repos
            .iter()
            .find(|r| r.id != "r1" && r.id != "r2")
            .expect("repo was added");
        assert!(app.expanded.contains(&new.id), "freshly added repo is auto-expanded");
        assert!(
            app.tree_items.iter().any(|n| matches!(
                n,
                TreeNode::Hint { text } if text.as_str() == "(no workspaces — press w to add)"
            )),
            "the new empty repo guides the user to press w"
        );
    }

    /// A real git repo at `dir` with an initial commit and an extra branch named
    /// `branch`. Mirrors the `init_git_repo` harness in `worktree.rs`/`lib.rs`.
    fn git_repo_with_branch(dir: &std::path::Path, branch: &str) {
        let git = |args: &[&str]| {
            std::process::Command::new("git").args(args).current_dir(dir).output().unwrap()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        git(&["branch", branch]);
    }

    /// Add a real git repo (id `real`) to the app, returning its TempDir guard.
    fn add_real_repo(app: &mut App, branch: &str) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        git_repo_with_branch(dir.path(), branch);
        let repo = RepoEntry {
            id: "real".into(),
            name: "real".into(),
            path: dir.path().to_string_lossy().into_owned(),
            added_at: None,
        };
        app.state.repos.push(repo.clone());
        app.repos.push(repo);
        dir
    }

    /// Add a clone (id `real`) whose origin gained `branch` only after the
    /// clone, so the clone has never seen it. The TempDir holds `origin/` and
    /// `clone/`.
    fn add_real_repo_with_origin(app: &mut App, branch: &str) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git_repo_with_branch(&origin, "seed");
        let clone = tmp.path().join("clone");
        git_in(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        git_in(&origin, &["branch", branch]);
        let repo = RepoEntry {
            id: "real".into(),
            name: "real".into(),
            path: clone.to_string_lossy().into_owned(),
            added_at: None,
        };
        app.state.repos.push(repo.clone());
        app.repos.push(repo);
        tmp
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    fn add_workspace_modal_with_branch(name: &str, branch: &str) -> modal::ModalState {
        modal::ModalState::AddWorkspace {
            repo_id: "real".into(),
            repo_name: "real".into(),
            input: name.into(),
            cursor: name.len(),
            branch: branch.into(),
            branch_cursor: branch.len(),
            field: modal::AddWorkspaceField::Name,
            error: None,
        }
    }

    fn add_workspace_modal_for(repo_id: &str, name: &str) -> modal::ModalState {
        modal::ModalState::AddWorkspace {
            repo_id: repo_id.to_string(),
            repo_name: "real".to_string(),
            input: name.to_string(),
            cursor: name.len(),
            branch: String::new(),
            branch_cursor: 0,
            field: modal::AddWorkspaceField::Name,
            error: None,
        }
    }

    #[tokio::test]
    async fn blank_branch_matching_existing_branch_offers_checkout() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        // Name matches the existing branch, Branch blank, Enter.
        app.modal = add_workspace_modal_for("real", "feat");
        press(&mut app, KeyCode::Enter).await;

        match &app.modal {
            modal::ModalState::ConfirmBranchCheckout { repo_id, name, .. } => {
                assert_eq!(repo_id, "real");
                assert_eq!(name, "feat");
            }
            _ => panic!("expected the branch-exists confirm modal to open"),
        }
        // Creation is deferred — no workspace yet.
        assert!(!app.workspaces.iter().any(|w| w.name == "feat"), "creation deferred until the choice");
    }

    #[tokio::test]
    async fn a_head_name_never_opens_the_checkout_offer() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "head");
        app.modal = add_workspace_modal_for("real", "head");
        press(&mut app, KeyCode::Enter).await;

        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), .. } => {
                assert!(e.contains("invalid workspace name"), "{e}")
            }
            _ => panic!("expected AddWorkspace reopened with the name error"),
        }
    }

    #[tokio::test]
    async fn blank_branch_no_matching_branch_creates_workspace() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        // A name with no matching branch forks a fresh one immediately.
        app.modal = add_workspace_modal_for("real", "fresh");
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "no prompt, modal closes");
        let ws = app.workspaces.iter().find(|w| w.name == "fresh").expect("workspace created");
        assert_eq!(
            ws.branch_name.as_deref(),
            Some("fresh"),
            "forked a fresh branch named after the workspace (not a repo-root fallback)"
        );
    }

    #[tokio::test]
    async fn slash_name_checks_out_the_existing_branch_directly() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "user/slashed");
        // A '/' name can only be a branch: no offer prompt, straight to checkout
        // with the path-safe derived workspace name.
        app.modal = add_workspace_modal_for("real", "user/slashed");
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "no prompt, modal closes");
        let ws = app.workspaces.iter().find(|w| w.name == "user-slashed").expect("workspace created");
        assert_eq!(
            ws.branch_name.as_deref(),
            Some("user/slashed"),
            "checked out the existing slash branch, not a fresh fork"
        );
    }

    #[tokio::test]
    async fn a_missing_branch_starts_a_fetch_and_a_failure_reopens_with_both_fields() {
        // (Name, Branch, the ref the modal names.) The reply is made up here;
        // the worker test below runs a real fetch.
        let rows = [
            ("ghost/nope", "", "ghost/nope"),
            ("ws", "ghost", "ghost"),
            ("ws", "origin/ghost", "ghost"),
        ];
        for (name, branch, target) in rows {
            let mut app = test_app();
            let _repo = add_real_repo_with_origin(&mut app, "seen");
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;

            match &app.modal {
                modal::ModalState::ResolvingIssue { branch: Some(b), .. } => assert_eq!(b, branch),
                _ => panic!("{name}: expected a branch fetch in flight"),
            }
            let req = app.issue_req.expect("the fetch is latched in flight");
            assert!(!app.workspaces.iter().any(|w| w.repo_id == "real"), "{name}: nothing created yet");
            let text = render_to_string(&mut app, 100, 30);
            assert!(text.contains(&format!("Fetching {target} from real's origin")), "{text}");
            assert!(!text.contains("linked branch"), "no issue wording: {text}");

            let err = format!("couldn't fetch {target} from origin: boom");
            app.finish_issue_resolve(req, Err(err.clone()));
            match &app.modal {
                modal::ModalState::AddWorkspace { error, input, branch: b, .. } => {
                    assert_eq!(error.as_deref(), Some(err.as_str()));
                    assert_eq!(input, name, "the typed name is preserved for a retry");
                    assert_eq!(b, branch, "the typed branch too");
                }
                _ => panic!("{name}: expected AddWorkspace reopened with an error"),
            }
        }
    }

    #[tokio::test]
    async fn a_repo_without_origin_reports_a_missing_branch_without_a_fetch() {
        // Nothing to fetch from: core's "branch not found", not git's
        // "'origin' does not appear to be a git repository".
        for (name, branch) in [("ghost/nope", ""), ("ws", "ghost")] {
            let mut app = test_app();
            let _repo = add_real_repo(&mut app, "feat");
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;

            assert!(app.issue_req.is_none(), "{name}: no fetch in flight");
            match &app.modal {
                modal::ModalState::AddWorkspace { error: Some(e), input, branch: b, .. } => {
                    assert!(e.contains("branch not found"), "{name}: {e}");
                    assert_eq!((input.as_str(), b.as_str()), (name, branch));
                }
                _ => panic!("{name}: expected AddWorkspace reopened with an error"),
            }
        }
    }

    #[tokio::test]
    async fn a_taken_name_is_refused_before_the_fetch() {
        // Waiting out a fetch only to hear the name is taken would be wasted;
        // a derived name (the `/` path, a blank Name) is checked the same way.
        // (Name, Branch, the taken workspace name.)
        for (name, branch, taken) in [("ws", "late/x", "ws"), ("late/x", "", "late-x"), ("", "late/x", "late-x")] {
            let mut app = test_app();
            let repo = add_real_repo_with_origin(&mut app, "late/x");
            app.state.workspaces.push(Workspace {
                id: "w-taken".into(),
                name: taken.into(),
                repo_id: "real".into(),
                working_dir: repo.path().to_string_lossy().into_owned(),
                active: true,
                created_at: 0,
                worktree_path: None,
                branch_name: None,
            });
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;

            assert!(app.issue_req.is_none(), "{name:?}: no fetch started");
            match &app.modal {
                modal::ModalState::AddWorkspace { error: Some(e), input, branch: b, .. } => {
                    assert!(e.contains("already exists"), "{name:?}: {e}");
                    assert_eq!((input.as_str(), b.as_str()), (name, branch));
                }
                _ => panic!("{name:?}: expected AddWorkspace reopened with the name error"),
            }
        }
    }

    #[tokio::test]
    async fn a_fetched_branch_creates_the_workspace_without_a_linked_branch_notice() {
        // (Name, Branch, the branch only origin has, the workspace it becomes.)
        let rows = [
            ("fetched/late", "", "fetched/late", "fetched-late"),
            ("fetched-ws", "fetched/late2", "fetched/late2", "fetched-ws"),
            ("", "fetched/late3", "fetched/late3", "fetched-late3"),
        ];
        for (name, branch, on_origin, ws_name) in rows {
            let mut app = test_app();
            let _repo = add_real_repo_with_origin(&mut app, on_origin);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
            app.issue_tx = Some(tx);
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;
            assert!(
                matches!(app.modal, modal::ModalState::ResolvingIssue { branch: Some(_), .. }),
                "{on_origin}: fetched off the render loop"
            );

            let (req, result) = recv(&mut rx).await;
            app.finish_issue_resolve(req, result);
            let ws = app.workspaces.iter().find(|w| w.name == ws_name).expect("workspace created");
            assert_eq!(ws.branch_name.as_deref(), Some(on_origin));
            assert!(matches!(app.modal, modal::ModalState::None), "modal closes");
            assert!(app.issue_req.is_none(), "latch cleared");
            assert!(app.profile_notice.is_none(), "nothing was linked, so no notice");
        }
    }

    #[tokio::test]
    async fn an_already_fetched_branch_is_created_without_a_fetch() {
        let mut app = test_app();
        let repo = add_real_repo_with_origin(&mut app, "synced/b");
        git_in(&repo.path().join("clone"), &["fetch", "-q", "origin"]);
        app.modal = add_workspace_modal_for("real", "synced/b");
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "no fetch modal, created at once");
        assert!(app.issue_req.is_none(), "no worker");
        let ws = app.workspaces.iter().find(|w| w.name == "synced-b").expect("workspace created");
        assert_eq!(ws.branch_name.as_deref(), Some("synced/b"));
    }

    #[tokio::test]
    async fn the_worker_guard_is_shared_between_branch_fetches_and_issue_lookups() {
        // A branch fetch releasing the guard early would let a second `gh issue
        // develop` start next to a running one. Starts with the fetch (of a
        // branch the local origin lacks, so it fails fast) so no real gh ever
        // runs.
        let mut app = test_app();
        let _repo = add_real_repo_with_origin(&mut app, "guardshared");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
        app.issue_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "ghost/nope");
        press(&mut app, KeyCode::Enter).await;
        assert!(app.issue_worker_started.is_some(), "the fetch worker is latched");
        press(&mut app, KeyCode::Esc).await;

        for (name, branch) in [("1", ""), ("ws", "other/missing")] {
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;
            match &app.modal {
                modal::ModalState::AddWorkspace { error: Some(e), input, branch: b, .. } => {
                    assert!(e.contains("still running"), "{name}: says why it refused: {e}");
                    assert_eq!(input, name);
                    assert_eq!(b, branch);
                }
                _ => panic!("{name}: expected AddWorkspace reopened with an error"),
            }
        }

        // The fetch's own reply (stale after the Esc) is what releases the guard.
        let (req, result) = recv(&mut rx).await;
        let err = result.clone().unwrap_err();
        assert!(err.contains("couldn't fetch ghost/nope from origin"), "the real fetch error: {err}");
        app.finish_issue_resolve(req, result);
        assert!(app.issue_worker_started.is_none(), "the reply releases the guard");
    }

    #[tokio::test]
    async fn an_invalid_branch_name_fails_without_a_fetch() {
        // Behind an origin, so only the name rule can stop the fetch.
        for (name, branch) in [("ghost/..nope", ""), ("ws", "a..b"), ("ws", ".hidden"), ("x/a.lock", "")] {
            let mut app = test_app();
            let _repo = add_real_repo_with_origin(&mut app, "seen");
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
            app.issue_tx = Some(tx);
            app.modal = add_workspace_modal_with_branch(name, branch);
            press(&mut app, KeyCode::Enter).await;

            assert!(app.issue_req.is_none(), "{name}: no fetch in flight");
            assert!(app.issue_worker_started.is_none(), "{name}: no worker");
            match &app.modal {
                modal::ModalState::AddWorkspace { error: Some(e), input, branch: b, .. } => {
                    assert!(e.contains("branch not found"), "{name}: {e}");
                    assert_eq!(input, name);
                    assert_eq!(b, branch);
                }
                _ => panic!("{name}: expected AddWorkspace reopened with an error"),
            }
        }
    }

    #[tokio::test]
    async fn explicit_branch_blank_name_derives_the_workspace_name() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "team/derive-me");
        // Branch filled, name blank: the workspace name is derived path-safe
        // from the branch.
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "real".into(),
            repo_name: "real".into(),
            input: String::new(),
            cursor: 0,
            branch: "team/derive-me".into(),
            branch_cursor: 14,
            field: modal::AddWorkspaceField::Branch,
            error: None,
        };
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "modal closes");
        let ws = app.workspaces.iter().find(|w| w.name == "team-derive-me").expect("workspace created");
        assert_eq!(ws.branch_name.as_deref(), Some("team/derive-me"));
    }

    #[tokio::test]
    async fn an_issue_ref_routes_to_the_resolver_not_the_branch_path() {
        // Detection beats the '/'-means-branch rule (an issue URL has slashes)
        // and name validation (a bare number would pass it).
        for issue_ref in ["https://github.com/o/r/issues/7", "123"] {
            let mut app = test_app();
            let _repo = add_real_repo(&mut app, "issueroute");
            app.modal = add_workspace_modal_for("real", issue_ref);
            press(&mut app, KeyCode::Enter).await;

            match &app.modal {
                modal::ModalState::ResolvingIssue { input, .. } => assert_eq!(input, issue_ref),
                _ => panic!("{issue_ref}: expected ResolvingIssue"),
            }
            assert!(app.issue_req.is_some(), "{issue_ref}: the resolve is latched in flight");
            assert!(
                !app.workspaces.iter().any(|w| w.repo_id == "real"),
                "{issue_ref}: nothing created yet"
            );
        }
    }

    #[tokio::test]
    async fn a_filled_branch_field_beats_an_issue_like_name() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuebranchwins");
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "real".into(),
            repo_name: "real".into(),
            input: "123".into(),
            cursor: 3,
            branch: "issuebranchwins".into(),
            branch_cursor: "issuebranchwins".len(),
            field: modal::AddWorkspaceField::Branch,
            error: None,
        };
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "modal closes");
        assert!(app.issue_req.is_none(), "no issue lookup, so no remote write");
        let ws = app.workspaces.iter().find(|w| w.name == "123").expect("workspace created");
        assert_eq!(ws.branch_name.as_deref(), Some("issuebranchwins"));
    }

    #[tokio::test]
    async fn a_stale_issue_reply_creates_nothing() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuestale");
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        press(&mut app, KeyCode::Esc).await;
        assert!(app.issue_req.is_none(), "Esc releases the latch");
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;

        // Request 1's reply lands after Esc + a resubmit.
        app.finish_issue_resolve(
            1,
            Ok(kommand0_core::IssueBranch { branch: "issuestale".into(), reused: true }),
        );

        assert!(!app.workspaces.iter().any(|w| w.name == "issuestale"), "stale reply creates nothing");
        assert_eq!(app.issue_req, Some(2), "the live request is untouched");
        assert!(matches!(app.modal, modal::ModalState::ResolvingIssue { .. }), "still waiting");
    }

    #[tokio::test]
    async fn a_live_issue_reply_creates_the_workspace() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuelive");
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        let req = app.issue_req.unwrap();
        // A stray key during the wait must not orphan the in-flight reply.
        press(&mut app, KeyCode::Char('x')).await;
        app.finish_issue_resolve(
            req,
            Ok(kommand0_core::IssueBranch { branch: "issuelive".into(), reused: true }),
        );

        assert!(matches!(app.modal, modal::ModalState::None), "modal closes");
        assert!(app.issue_req.is_none(), "latch cleared");
        let ws = app.workspaces.iter().find(|w| w.name == "issuelive").expect("workspace created");
        assert_eq!(ws.branch_name.as_deref(), Some("issuelive"));
        // The modal (and its remote-write warning) is gone, so the notice is
        // the only remaining record of what happened on origin.
        let (msg, is_error) = app.profile_notice.clone().expect("notice set");
        assert!(msg.contains("Using existing linked branch issuelive"), "{msg}");
        assert!(!is_error, "a successful adopt is not an error");
    }

    #[tokio::test]
    async fn a_created_linked_branch_says_so_in_the_tree_notice() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuecreated");
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        let req = app.issue_req.unwrap();
        app.finish_issue_resolve(
            req,
            Ok(kommand0_core::IssueBranch { branch: "issuecreated".into(), reused: false }),
        );

        let (msg, _) = app.profile_notice.clone().expect("notice set");
        assert!(
            msg.contains("Created linked branch issuecreated on origin"),
            "names the remote write: {msg}"
        );
    }

    #[tokio::test]
    async fn a_resubmit_while_a_worker_is_alive_is_refused() {
        // Esc stops the waiting, not the `gh issue develop`. A second resolve
        // launched on top of the first can make GitHub link two branches to the
        // issue, which dead-ends every later lookup. The worker latch outlives
        // Esc precisely so the retry is held until the first one lands.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuereentry");
        // Wire a channel so the worker path is taken (the unwired unit-test
        // path deliberately never latches).
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
        app.issue_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        assert!(app.issue_worker_started.is_some(), "the worker is latched");

        press(&mut app, KeyCode::Esc).await;
        assert!(app.issue_req.is_none(), "Esc stops the waiting");
        assert!(app.issue_worker_started.is_some(), "but the worker is still running");

        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), input, .. } => {
                assert!(e.contains("still running"), "says why it refused: {e}");
                assert_eq!(input, "1", "the typed ref is preserved for a retry");
            }
            _ => panic!("expected AddWorkspace reopened with an error"),
        }

        // The first worker's reply releases the latch, so the retry can proceed.
        app.finish_issue_resolve(1, Err("boom".into()));
        assert!(app.issue_worker_started.is_none(), "a reply releases the worker latch");
    }

    #[tokio::test]
    async fn a_stale_reply_still_releases_the_worker_latch() {
        // Otherwise Esc + a reply that arrives as stale would wedge the feature
        // for the rest of the session.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuerelease");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<IssueMsg>();
        app.issue_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        press(&mut app, KeyCode::Esc).await;

        app.finish_issue_resolve(1, Ok(kommand0_core::IssueBranch {
            branch: "issuerelease".into(),
            reused: true,
        }));
        assert!(
            app.issue_worker_started.is_none(),
            "the latch is released before the staleness check"
        );
        assert!(
            !app.workspaces.iter().any(|w| w.name == "issuerelease"),
            "and the stale reply still creates nothing"
        );
    }

    #[tokio::test]
    async fn a_reply_landing_under_a_foreign_modal_changes_nothing() {
        // Defensive arm: some other modal replaced ours without clearing the
        // latch. It must not create a workspace, and must leave that modal up.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issueforeign");
        app.issue_req = Some(5);
        app.modal = modal::ModalState::ConfirmDelete {
            target: modal::DeleteTarget::Workspace {
                id: "x".into(),
                name: "x".into(),
                repo: "real".into(),
            },
        };
        app.finish_issue_resolve(5, Ok(kommand0_core::IssueBranch {
            branch: "issueforeign".into(),
            reused: true,
        }));

        assert!(matches!(app.modal, modal::ModalState::ConfirmDelete { .. }), "modal survives");
        assert!(
            !app.workspaces.iter().any(|w| w.name == "issueforeign"),
            "nothing created"
        );
        assert!(app.issue_req.is_none(), "the latch is released either way");
    }

    #[tokio::test]
    async fn a_failed_issue_reply_reopens_add_workspace_with_the_error() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuefail");
        app.modal = add_workspace_modal_for("real", "#42");
        press(&mut app, KeyCode::Enter).await;
        let req = app.issue_req.unwrap();
        app.finish_issue_resolve(req, Err("couldn't look up issue 42: boom".into()));

        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), input, .. } => {
                assert!(e.contains("couldn't look up issue 42"), "surfaces gh's message: {e}");
                assert_eq!(input, "#42", "the typed ref is preserved for a retry");
            }
            _ => panic!("expected AddWorkspace reopened with an error"),
        }
        assert!(!app.workspaces.iter().any(|w| w.repo_id == "real"), "nothing created");
    }

    #[tokio::test]
    async fn cancelling_another_modal_does_not_drop_an_in_flight_issue_reply() {
        // `Cancelled` is returned by every modal. Clearing the latch on all of
        // them would make one Esc elsewhere discard the real reply as stale.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "issuescope");
        app.issue_req = Some(1);
        app.modal = modal::ModalState::ConfirmDelete {
            target: modal::DeleteTarget::Workspace {
                id: "x".into(),
                name: "x".into(),
                repo: "real".into(),
            },
        };
        press(&mut app, KeyCode::Esc).await;

        assert!(matches!(app.modal, modal::ModalState::None), "the other modal closed");
        assert_eq!(app.issue_req, Some(1), "the issue latch is untouched");
    }

    #[tokio::test]
    async fn checkout_choice_fork_on_taken_name_reopens_with_blank_branch() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        // A workspace named "feat" already exists, so the create fails; the fork
        // route must reopen AddWorkspace with the error and a BLANK branch.
        app.state.workspaces.push(Workspace {
            id: "taken".into(),
            name: "feat".into(),
            repo_id: "real".into(),
            working_dir: "/tmp/x".into(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        app.workspaces = app.state.workspaces.clone();
        app.modal = modal::ModalState::ConfirmBranchCheckout {
            repo_id: "real".into(),
            repo_name: "real".into(),
            name: "feat".into(),
        };
        // `f` forks; the create bails "workspace already exists".
        press(&mut app, KeyCode::Char('f')).await;

        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), branch, input, .. } => {
                assert!(e.contains("already exists"), "surfaces the create error: {e}");
                assert!(branch.is_empty(), "branch reopens blank, not the checkout name");
                assert_eq!(input, "feat", "the typed name is preserved for a retry");
            }
            _ => panic!("expected AddWorkspace reopened with an error"),
        }
    }

    #[tokio::test]
    async fn checkout_choice_checks_out_the_existing_bare_branch() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        // The branch-exists prompt is open for the real local `feat`; Enter checks
        // it out (the existing branch, NOT a fresh suffixed fork).
        app.modal = modal::ModalState::ConfirmBranchCheckout {
            repo_id: "real".into(),
            repo_name: "real".into(),
            name: "feat".into(),
        };
        press(&mut app, KeyCode::Enter).await;

        assert!(matches!(app.modal, modal::ModalState::None), "the choice closes the modal");
        let ws = app.workspaces.iter().find(|w| w.name == "feat").expect("workspace created");
        assert_eq!(
            ws.branch_name.as_deref(),
            Some("feat"),
            "checked out the existing branch, not a suffixed fork"
        );
    }

    #[tokio::test]
    async fn checkout_choice_fork_on_free_name_creates_the_suffixed_branch() {
        let mut app = test_app();
        // Unique workspace name: worktrees land in the shared per-process state
        // dir and these tests share the literal repo id "real"
        // (`worktrees/real/<name>`), so reusing "feat" would race the checkout
        // test's worktree under parallel runs.
        let _repo = add_real_repo(&mut app, "forkme");
        // The prompt is open because local `forkme` exists; `f` forks — the
        // fork must land on the suffixed branch, never shadow the existing one.
        app.modal = modal::ModalState::ConfirmBranchCheckout {
            repo_id: "real".into(),
            repo_name: "real".into(),
            name: "forkme".into(),
        };
        press(&mut app, KeyCode::Char('f')).await;

        assert!(matches!(app.modal, modal::ModalState::None), "the choice closes the modal");
        let ws = app.workspaces.iter().find(|w| w.name == "forkme").expect("workspace created");
        assert_eq!(ws.branch_name.as_deref(), Some("forkme-2"), "forked the suffixed branch");
    }

    #[tokio::test]
    async fn confirm_branch_checkout_copy_does_not_name_the_fork() {
        // The fork's final name (suffixing) isn't known at render time, so the
        // modal must offer "fork a new branch" generically — naming one would lie.
        let mut app = test_app();
        app.modal = modal::ModalState::ConfirmBranchCheckout {
            repo_id: "r1".into(),
            repo_name: "alpha".into(),
            name: "feat".into(),
        };
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("fork a new branch"), "generic fork wording: {text}");
        assert!(!text.contains("fork kommand0/"), "never names a branch it can't know");
    }

    #[tokio::test]
    async fn explicit_branch_preserves_typed_branch_on_error() {
        let mut app = test_app();
        let repo = add_real_repo(&mut app, "feat");
        app.state.workspaces.push(Workspace {
            id: "w-ws".into(),
            name: "ws".into(),
            repo_id: "real".into(),
            working_dir: repo.path().to_string_lossy().into_owned(),
            active: true,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        // A local branch needs no fetch, so the create fails right away (the
        // name is taken), and the reopened modal must keep the typed branch.
        app.modal = add_workspace_modal_with_branch("ws", "feat");
        press(&mut app, KeyCode::Enter).await;

        assert!(app.issue_req.is_none(), "no worker for a local branch");
        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), branch, input, .. } => {
                assert!(e.contains("already exists"), "surfaces the create error: {e}");
                assert_eq!(branch, "feat", "the typed branch is preserved on error, not wiped");
                assert_eq!(input, "ws", "the typed name is preserved too");
            }
            _ => panic!("expected AddWorkspace reopened with an error"),
        }
    }

    /// A create into `repo_id` in flight, as `start_create` leaves it.
    fn creating(repo_id: &str) -> Creating {
        Creating {
            repo_id: repo_id.into(),
            repo_name: "real".into(),
            input: "busy".into(),
            branch: String::new(),
            notice: None,
        }
    }

    /// The error Add Workspace was reopened with, and what it kept typed.
    fn reopened(app: &App) -> (String, String) {
        match &app.modal {
            modal::ModalState::AddWorkspace { error: Some(e), input, .. } => (e.clone(), input.clone()),
            _ => panic!("expected AddWorkspace reopened with an error"),
        }
    }

    #[tokio::test]
    async fn a_submit_shows_creating_and_the_worker_reply_adopts() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "adoptme");
        press(&mut app, KeyCode::Enter).await;
        assert!(matches!(app.modal, modal::ModalState::CreatingWorkspace { .. }), "the note is up");
        assert!(!app.workspaces.iter().any(|w| w.name == "adoptme"), "not listed yet");

        let result = recv(&mut rx).await;
        app.finish_create(result);

        assert!(!app.modal.is_active(), "the note closes");
        assert!(app.create.is_none(), "no create is running");
        let ws = app.workspaces.iter().find(|w| w.name == "adoptme").expect("adopted");
        assert_eq!(ws.branch_name.as_deref(), Some("adoptme"), "on its own worktree");
        assert!(
            app.state_baseline.workspaces.iter().any(|w| w.name == "adoptme"),
            "persisted: the baseline moves only after a successful save"
        );
    }

    #[tokio::test]
    async fn esc_while_creating_still_adopts_and_keeps_the_notice() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "escissue");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "1");
        press(&mut app, KeyCode::Enter).await;
        let req = app.issue_req.unwrap();
        app.finish_issue_resolve(
            req,
            Ok(kommand0_core::IssueBranch { branch: "escissue".into(), reused: true }),
        );
        press(&mut app, KeyCode::Esc).await;
        assert!(!app.modal.is_active(), "Esc hides the note");
        app.open_add_repo_modal();

        let result = recv(&mut rx).await;
        app.finish_create(result);

        assert!(matches!(app.modal, modal::ModalState::AddRepo { .. }), "the other modal stays up");
        assert!(app.workspaces.iter().any(|w| w.name == "escissue"), "still adopted");
        let (msg, is_error) = app.profile_notice.clone().expect("notice set");
        assert!(msg.contains("Using existing linked branch escissue"), "{msg}");
        assert!(!is_error);
    }

    #[tokio::test]
    async fn a_create_failing_after_esc_leaves_an_error_notice() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "real".into(),
            repo_name: "real".into(),
            input: "failme".into(),
            cursor: 6,
            // Local, so no fetch first; checked out in the repo root, so the
            // worktree add fails.
            branch: "main".into(),
            branch_cursor: 4,
            field: modal::AddWorkspaceField::Name,
            error: None,
        };
        press(&mut app, KeyCode::Enter).await;
        press(&mut app, KeyCode::Esc).await;
        app.open_add_repo_modal();

        let result = recv(&mut rx).await;
        app.finish_create(result);

        assert!(matches!(app.modal, modal::ModalState::AddRepo { .. }), "the other modal stays up");
        let (msg, is_error) = app.profile_notice.clone().expect("notice set");
        assert!(msg.contains("couldn't check out branch"), "{msg}");
        assert!(is_error);
        assert!(!app.workspaces.iter().any(|w| w.name == "failme"), "nothing created");
    }

    #[tokio::test]
    async fn a_second_create_while_one_runs_is_refused() {
        let mut app = test_app();
        app.create = Some(creating("r1"));
        app.modal = add_workspace_modal_for("r1", "second");
        press(&mut app, KeyCode::Enter).await;

        let (e, input) = reopened(&app);
        assert!(e.contains("still being created"), "{e}");
        assert_eq!(input, "second", "the typed name is kept");
        assert_eq!(app.create.as_ref().map(|c| c.input.as_str()), Some("busy"), "the first runs on");
    }

    #[tokio::test]
    async fn an_issue_resolve_while_a_create_runs_is_refused() {
        let mut app = test_app();
        app.create = Some(creating("r1"));
        app.modal = add_workspace_modal_for("r1", "123");
        press(&mut app, KeyCode::Enter).await;

        let (e, input) = reopened(&app);
        assert!(e.contains("still being created"), "{e}");
        assert_eq!(input, "123");
        assert!(app.issue_req.is_none(), "no lookup started");
    }

    #[tokio::test]
    async fn a_create_while_an_issue_resolve_runs_is_refused() {
        let mut app = test_app();
        app.issue_worker_started = Some(Instant::now());
        app.modal = add_workspace_modal_for("r1", "plain");
        press(&mut app, KeyCode::Enter).await;

        let (e, input) = reopened(&app);
        assert!(e.contains("lookup is still running"), "{e}");
        assert_eq!(input, "plain");
        assert!(app.create.is_none(), "no create started");
    }

    #[tokio::test]
    async fn a_create_into_a_repo_being_deleted_is_refused() {
        // A plain name and an issue ref: both end in a create.
        for name in ["late", "123"] {
            let mut app = test_app();
            app.delete_inflight.insert("r1".into());
            app.modal = add_workspace_modal_for("r1", name);
            press(&mut app, KeyCode::Enter).await;

            let (e, _) = reopened(&app);
            assert!(e.contains("being deleted"), "{name}: {e}");
            assert!(app.create.is_none() && app.issue_req.is_none(), "{name}: nothing started");
        }
    }

    #[tokio::test]
    async fn a_refused_adopt_names_the_leftover_path() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "dupe");
        press(&mut app, KeyCode::Enter).await;
        // The name is taken by the time the worker reports.
        app.state.workspaces.push(mk_ws("other", "dupe", "real", None));

        let result = recv(&mut rx).await;
        let path = result.as_ref().unwrap().0.worktree_path.clone().unwrap();
        app.finish_create(result);

        let (e, input) = reopened(&app);
        assert!(e.contains(&path) && e.contains("already exists"), "{e}");
        assert_eq!(input, "dupe");
        assert!(std::path::Path::new(&path).exists(), "the worktree is left there");
    }

    #[tokio::test]
    async fn a_create_whose_save_fails_says_so() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = add_workspace_modal_for("real", "unsaved");
        press(&mut app, KeyCode::Enter).await;
        app.fail_saves = true;

        let result = recv(&mut rx).await;
        let path = result.as_ref().unwrap().0.worktree_path.clone().unwrap();
        app.finish_create(result);

        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert!(msg.contains(&path) && msg.contains("couldn't save"), "{msg}");
        assert!(is_error);
        assert!(app.workspaces.iter().any(|w| w.name == "unsaved"), "the row stays listed");
    }

    #[test]
    fn a_failed_post_checkout_hook_is_named_in_the_create_notice() {
        let mut app = test_app();
        let notice = Some("Created linked branch ws-nine on origin".to_string());
        app.create = Some(Creating { notice, ..creating("r1") });

        app.finish_create(Ok((mk_ws("w9", "ws-nine", "r1", None), Some("hook says no".into()))));

        assert!(app.workspaces.iter().any(|w| w.id == "w9"), "the workspace is adopted");
        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert_eq!(
            msg,
            "Created linked branch ws-nine on origin; \
             created ws-nine, but its post-checkout hook failed: hook says no"
        );
        assert!(!is_error, "the workspace is usable");
    }

    #[tokio::test]
    async fn palette_opens_types_and_esc_closes() {
        let mut app = test_app();
        app.rebuild_tree();
        press(&mut app, KeyCode::Char(':')).await;
        assert!(app.palette.is_some(), "`:` opens the palette");
        press(&mut app, KeyCode::Char('w')).await;
        press(&mut app, KeyCode::Char('s')).await;
        assert_eq!(app.palette.as_ref().unwrap().query, "ws", "keys edit the query");
        press(&mut app, KeyCode::Esc).await;
        assert!(app.palette.is_none(), "Esc closes the palette");
    }

    #[tokio::test]
    async fn palette_jumps_to_a_workspace_under_a_collapsed_repo() {
        let mut app = test_app();
        app.rebuild_tree();
        // r1 is collapsed by default, so its workspace w1 ("ws-one") has no row.
        assert!(app.expanded.is_empty());
        assert!(
            !app.tree_items.iter().any(|n| matches!(n, TreeNode::Workspace { ws, .. } if ws.id == "w1")),
            "precondition: the target row is hidden under a collapsed repo"
        );

        press(&mut app, KeyCode::Char(':')).await;
        for c in "ws-one".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        assert!(
            matches!(
                app.palette.as_ref().unwrap().selected_action(),
                Some(palette::PaletteAction::OpenWorkspace { ws_id }) if ws_id == "w1"
            ),
            "the workspace jump for w1 is the top match for its name"
        );
        press(&mut app, KeyCode::Enter).await;

        // The palette closed and the jump expanded r1 + selected w1 — even though
        // its row didn't exist when the palette opened. (Opening the embedded pane
        // itself needs a claude stub; that's covered e2e.)
        assert!(app.palette.is_none(), "Enter closes the palette");
        assert!(app.expanded.contains("r1"), "jump expanded the target's repo");
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w1"));
    }

    #[tokio::test]
    async fn palette_runs_an_action_not_just_a_jump() {
        let mut app = test_app();
        app.rebuild_tree();
        assert!(app.workspaces.iter().find(|w| w.id == "w1").unwrap().active, "w1 starts active");

        press(&mut app, KeyCode::Char(':')).await;
        for c in "archive".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        // "archive" isn't a subsequence of the plain jump text, so only the
        // Archive action matches — the palette runs actions, not just jumps.
        assert!(
            matches!(
                app.palette.as_ref().unwrap().selected_action(),
                Some(palette::PaletteAction::ArchiveToggle { ws_id }) if ws_id == "w1"
            ),
            "the Archive action is the match for 'archive'"
        );
        press(&mut app, KeyCode::Enter).await;
        assert!(app.palette.is_none(), "Enter closes the palette");
        assert!(
            !app.workspaces.iter().find(|w| w.id == "w1").unwrap().active,
            "running the action archived the workspace"
        );
    }

    #[tokio::test]
    async fn palette_jumps_to_a_specific_session_tab() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("s1", &["-c", "sleep 30"]), tab("s2", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );

        press(&mut app, KeyCode::Char(':')).await;
        for c in "tab 2".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        assert!(
            matches!(
                app.palette.as_ref().unwrap().selected_action(),
                Some(palette::PaletteAction::JumpTab { ws_id, index }) if ws_id == "w1" && *index == 1
            ),
            "'tab 2' selects the second session tab"
        );
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.embedded.get("w1").unwrap().active, 1, "jumped to tab 2 (index 1)");
        assert_eq!(app.focus, Focus::Embedded, "and focused the embedded pane");
    }

    #[tokio::test]
    async fn jump_to_next_waiting_cycles_through_needing_workspaces() {
        let mut app = test_app();
        for nth in 2..=4 {
            app.state.workspaces.push(Workspace {
                id: format!("w{nth}"),
                name: format!("ws-{nth}"),
                repo_id: "r1".into(),
                working_dir: "/tmp".into(),
                active: true,
                created_at: 0,
                worktree_path: None,
                branch_name: None,
            });
        }
        app.workspaces = app.state.workspaces.clone();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        // Mark w2 and w4 as "needs you": an embedded tab whose id is in attention.
        for ws in ["w2", "w4"] {
            let tab_id = format!("{ws}-s");
            app.embedded.insert(
                ws.to_string(),
                WorkspaceSessions { tabs: vec![tab(&tab_id, &["-c", "sleep 30"])], active: 0, last_active: None },
            );
            app.attention.insert(tab_id);
        }
        app.select_workspace_row("w1"); // start on a non-waiting row

        app.jump_to_waiting(true);
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w2"));
        app.jump_to_waiting(true);
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w4"), "skips non-waiting w3");
        app.jump_to_waiting(true);
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w2"), "wraps");
        app.jump_to_waiting(false);
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w4"), "previous wraps to w4");
    }

    #[tokio::test]
    async fn new_shell_session_persists_a_shell_sentinel() {
        let mut app = test_app();
        app.config.shell = Some("sh".to_string()); // deterministic, not the real $SHELL
        // Make sure the spawn cwd exists.
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();

        app.new_tab(TabKind::Shell, "w1");
        let s = app.embedded.get("w1").expect("a tab was opened");
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].kind, TabKind::Shell, "it's a shell tab");
        assert!(
            s.tabs[0].id.starts_with("shell:"),
            "the tab id IS the persisted sentinel: {}",
            s.tabs[0].id
        );
        assert_eq!(app.focus, Focus::Embedded);
        // Persisted at creation, so reopening the workspace restores the tab.
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            std::slice::from_ref(&s.tabs[0].id),
            "the shell sentinel is persisted for reopen"
        );
    }

    /// test_app with every bin pinned to `sh`, w1 in /tmp and selected.
    fn app_with_pinned_bins() -> App {
        let mut app = test_app();
        app.config.claude_bin = Some("sh".to_string());
        app.config.shell = Some("sh".to_string());
        app.config.codex_bin = Some("sh".to_string());
        app.config.gemini_bin = Some("sh".to_string());
        app.config.opencode_bin = Some("sh".to_string());
        app.config.pi_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app
    }

    #[tokio::test]
    async fn new_tab_reopens_persisted_tabs_before_appending() {
        let mut app = app_with_pinned_bins();
        app.state.add_embedded_session("w1", "shell:a");
        app.state.add_embedded_session("w1", "codex:tab-x");

        app.new_tab(TabKind::Shell, "w1");

        let s = app.embedded.get("w1").expect("tabs opened");
        assert_eq!(s.tabs.len(), 3, "both persisted tabs come back, plus the new one");
        assert_eq!(&ids(s)[..2], ["shell:a", "codex:tab-x"]);
        assert_eq!(s.tabs[0].kind, TabKind::Shell);
        assert_eq!(s.tabs[1].kind, TabKind::Codex);
        assert_eq!(s.tabs[2].kind, TabKind::Shell);
        assert_eq!(s.active, 2, "the new tab is the active one");
        assert_eq!(app.state.embedded_session_ids("w1").len(), 3);
        assert_eq!(app.focus, Focus::Embedded);
    }

    #[tokio::test]
    async fn new_tab_with_live_panes_does_not_reopen() {
        let mut app = app_with_pinned_bins();
        app.state.add_embedded_session("w1", "a");
        app.state.add_embedded_session("w1", "shell:b");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![tab("a", &["-c", "sleep 30"])], active: 0, last_active: None },
        );

        app.new_tab(TabKind::Shell, "w1");

        let s = &app.embedded["w1"];
        assert_eq!(s.tabs.len(), 2, "the live tab plus the new one, no reopen");
        assert_eq!(s.tabs[0].id, "a");
    }

    #[tokio::test]
    async fn new_tab_cap_counts_reopened_tabs() {
        let mut app = app_with_pinned_bins();
        for i in 0..MAX_SESSION_TABS - 1 {
            app.state.add_embedded_session("w1", &format!("shell:s{i}"));
        }
        app.new_tab(TabKind::Shell, "w1");
        assert_eq!(app.embedded["w1"].tabs.len(), MAX_SESSION_TABS);
        assert_eq!(app.focus, Focus::Embedded);

        // At the cap: refused before anything reopens, so no pane starts in
        // the background and every saved id stays.
        let mut app = app_with_pinned_bins();
        for i in 0..MAX_SESSION_TABS {
            app.state.add_embedded_session("w1", &format!("shell:s{i}"));
        }
        let saved = app.state.embedded_session_ids("w1").to_vec();
        app.new_tab(TabKind::Shell, "w1");
        assert!(!app.embedded.contains_key("w1"), "nothing reopened");
        assert_eq!(app.state.embedded_session_ids("w1"), saved);
        let (_, err) = app.embed_error.clone().expect("cap error shown");
        assert!(err.contains(&format!("Maximum {MAX_SESSION_TABS}")), "{err}");
        assert!(err.contains("saved"), "the detached message: {err}");
        assert_eq!(app.focus, Focus::Tree);

        // Live and full: refused, the tab count stays at the cap.
        let mut app = app_with_pinned_bins();
        let tabs = (0..MAX_SESSION_TABS).map(|i| tab(&format!("t{i}"), &["-c", "sleep 30"])).collect();
        app.embedded.insert("w1".to_string(), WorkspaceSessions { tabs, active: 0, last_active: None });
        app.new_tab(TabKind::Shell, "w1");
        assert_eq!(app.embedded["w1"].tabs.len(), MAX_SESSION_TABS);
        let (_, err) = app.embed_error.clone().expect("cap error shown");
        assert!(err.contains("reached"), "the live message: {err}");
    }

    #[tokio::test]
    async fn new_tab_persists_kind_prefixed_sentinels() {
        let mut app = test_app();
        // Pinned bins: never launch the real CLIs (see pick_bin's fallback).
        app.config.codex_bin = Some("sh".to_string());
        app.config.gemini_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();

        app.new_tab(TabKind::Codex, "w1");
        app.new_tab(TabKind::Gemini, "w1");

        let s = app.embedded.get("w1").expect("tabs opened");
        assert_eq!(s.tabs.len(), 2);
        assert_eq!(s.tabs[0].kind, TabKind::Codex);
        assert!(
            s.tabs[0].id.starts_with("codex:"),
            "a codex tab persists a codex: sentinel: {}",
            s.tabs[0].id
        );
        assert_eq!(s.tabs[1].kind, TabKind::Gemini);
        assert!(
            s.tabs[1].id.starts_with("gemini:"),
            "a gemini tab persists a gemini: id: {}",
            s.tabs[1].id
        );
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[s.tabs[0].id.clone(), s.tabs[1].id.clone()],
            "both persisted for reopen"
        );
    }

    #[tokio::test]
    async fn reopening_a_junk_resumable_entry_persists_the_fresh_mint() {
        // A resumable entry that fails the uuid guard (hand-edited or legacy
        // junk) spawns fresh instead of resuming; the persisted entry and the
        // tab must both converge on the minted id, or the junk would stick
        // across restarts forever.
        let mut app = test_app();
        // Pinned bins: never launch the real CLIs (see pick_bin's fallback).
        // No screen assertions here: that the argv carries the mint's bare
        // uuid is pinned by session_args_refuses_a_non_uuid_resume_target
        // and the e2e ARGS asserts; polling this instantly-exiting pane's
        // grid was flaky under parallel load (the output can vanish with
        // the PTY before the reader drains).
        app.config.gemini_bin = Some("echo".to_string());
        app.config.claude_bin = Some("echo".to_string());
        app.state.add_embedded_session("w1", "gemini:--yolo");
        app.state.add_embedded_session("w1", "gone-junk"); // legacy bare-id junk

        assert!(app.spawn_tab(TabKind::Gemini, "w1", "/tmp", "ws-one", Some("gemini:--yolo")));
        assert!(app.spawn_tab(TabKind::Claude, "w1", "/tmp", "ws-one", Some("gone-junk")));

        let persisted = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(persisted.len(), 2, "replaced in place, not appended: {persisted:?}");
        let g_bare = persisted[0].strip_prefix("gemini:").expect("the mint keeps the kind prefix");
        assert!(
            AppState::is_valid_session_uuid(g_bare),
            "the junk entry converged on a real mint: {persisted:?}"
        );
        assert!(
            AppState::is_valid_session_uuid(&persisted[1]),
            "bare claude junk converges too: {persisted:?}"
        );
        let s = &app.embedded["w1"];
        assert_eq!(s.tabs[0].id, persisted[0], "the tab id IS the persisted mint");
        assert_eq!(s.tabs[1].id, persisted[1]);
        assert!(!s.tabs[0].was_resume, "a junk reopen is a fresh spawn, not a resume");
        assert!(!s.tabs[1].was_resume);
    }

    #[test]
    fn capture_kind_reopen_sets_was_resume_only_for_eligible_ids() {
        let mut app = test_app();
        // Pinned bin: never launch the real CLI (see pick_bin's fallback).
        app.config.codex_bin = Some("sh".to_string());
        // Config passthrough args are appended AFTER was_resume is computed;
        // they must not fake a resume on a bare spawn.
        app.config.codex_args = vec!["--foo".to_string()];

        let (_, _, was_resume) = app
            .spawn_pane(TabKind::Codex, "/tmp", Some("codex:019f7db3-4810-7213-83c7-58e1e93baded"))
            .unwrap();
        assert!(was_resume, "an eligible captured id is a resume (rides the failure nets)");

        let (_, _, was_resume) = app
            .spawn_pane(
                TabKind::Codex,
                "/tmp",
                Some("codex:tab-019f7db3-4810-7213-83c7-58e1e93baded"),
            )
            .unwrap();
        assert!(!was_resume, "a tab- sentinel opens fresh, out of the resume nets");
    }

    #[tokio::test]
    async fn palette_new_tab_actions_carry_their_kind() {
        let mut app = app_with_pinned_bins();

        // Pull each agent entry out of the live candidate list and run it
        // through the real dispatch: the tab kind and persisted prefix must
        // follow the label (the snapshot pins labels only, so a copy-pasted
        // Claude kind would otherwise ship green).
        for (label, kind, prefix) in [
            ("New shell — ws-one", TabKind::Shell, "shell:"),
            ("New codex — ws-one", TabKind::Codex, "codex:"),
            ("New gemini — ws-one", TabKind::Gemini, "gemini:"),
            ("New opencode — ws-one", TabKind::Opencode, "opencode:"),
            ("New pi — ws-one", TabKind::Pi, "pi:"),
        ] {
            let action = app
                .palette_candidates()
                .into_iter()
                .find(|c| c.label == label)
                .unwrap_or_else(|| panic!("palette offers {label}"))
                .action;
            app.dispatch_palette_action(action);
            let t = app.embedded["w1"].tabs.last().unwrap();
            assert_eq!(t.kind, kind, "{label} opens its own kind");
            assert!(t.id.starts_with(prefix), "{label} persists {prefix}: {}", t.id);
            assert!(
                app.state.embedded_session_ids("w1").contains(&t.id),
                "{label}'s tab is persisted"
            );
        }
    }

    #[tokio::test]
    async fn toggle_embedded_restores_mixed_tabs_in_order() {
        // Every kind's bin pinned to `sh` so a restore can never launch the
        // real CLIs (present on dev machines, absent on CI); the children may
        // exit at once, but tabs live until a reap runs, so the assertions
        // right after the call are deterministic.
        let mut app = app_with_pinned_bins();
        // Ten interleaved entries of every kind: one past MAX_SESSION_TABS, so
        // the cap shows too. The gemini and pi entries and one claude entry
        // carry real uuids (only kommand0-minted uuids resume, see
        // session_args' junk guard); the junk claude ids fall through to
        // fresh mints, and the persisted slots converge on those mints.
        let seeded: Vec<String> = [
            "c0",
            "shell:s1",
            "gemini:eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee",
            "codex:c3",
            "opencode:o4",
            "55555555-5555-4555-8555-555555555555",
            "shell:s6",
            "c7",
            "pi:88888888-8888-4888-8888-888888888888",
            "c9",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for id in &seeded {
            app.state.add_embedded_session("w1", id);
        }

        app.toggle_embedded();

        let s = app.embedded.get("w1").expect("tabs restored");
        assert_eq!(s.tabs.len(), MAX_SESSION_TABS, "capped at the tab limit");
        let want_kinds = [
            TabKind::Claude,
            TabKind::Shell,
            TabKind::Gemini,
            TabKind::Codex,
            TabKind::Opencode,
            TabKind::Claude,
            TabKind::Shell,
            TabKind::Claude,
            TabKind::Pi,
        ];
        for ((tab, want), want_kind) in s.tabs.iter().zip(&seeded).zip(want_kinds) {
            assert_eq!(tab.kind, want_kind, "kind follows the sentinel for {want}");
            match want_kind {
                TabKind::Gemini | TabKind::Pi => {
                    assert_eq!(&tab.id, want, "a valid {want_kind:?} uuid is kept");
                    assert!(tab.was_resume, "a reopened {want_kind:?} uuid resumes")
                }
                TabKind::Shell | TabKind::Codex | TabKind::Opencode => {
                    assert_eq!(&tab.id, want, "non-resumable sentinels reopen as-is");
                    assert!(!tab.was_resume, "non-resumable reopens stay out of the resume nets")
                }
                TabKind::Claude if AppState::is_valid_session_uuid(want) => {
                    assert_eq!(&tab.id, want, "a valid claude uuid is kept");
                    assert!(tab.was_resume, "a reopened claude uuid resumes")
                }
                TabKind::Claude => {
                    assert_ne!(&tab.id, want, "junk claude ids fall through to a fresh mint");
                    assert!(
                        AppState::is_valid_session_uuid(&tab.id),
                        "the mint is a real uuid: {}",
                        tab.id
                    );
                    assert!(!tab.was_resume, "a junk reopen is a fresh spawn, not a resume")
                }
            }
        }
        assert_eq!(s.active, 0, "reopen focuses the first tab");
        // Persisted list: same slots, junk claude entries converged on the
        // mints (== the tab ids), the capped 10th entry untouched.
        let mut want_persisted: Vec<String> = s.tabs.iter().map(|t| t.id.clone()).collect();
        want_persisted.push(seeded[9].clone());
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            want_persisted.as_slice(),
            "persisted order kept; junk slots replaced in place"
        );
    }

    #[tokio::test]
    async fn reap_drops_an_exited_shell_tab_but_keeps_claude() {
        let mut app = test_app();
        // All persisted, so the reap's forgetting is observable per kind.
        for id in ["claude-1", "shell:sh-1", "claude-2", "codex:cx-1", "opencode:oc-1", "gemini:gm-1"]
        {
            app.state.add_embedded_session("w1", id);
        }
        let claude = tab("claude-1", &["-c", "sleep 30"]); // stays alive
        let mut shell = tab("shell:sh-1", &["-c", "exit 0"]); // exits immediately
        shell.kind = TabKind::Shell;
        let claude2 = tab("claude-2", &["-c", "exit 0"]); // a clean claude exit (code 0)
        let mut codex = tab("codex:cx-1", &["-c", "exit 0"]);
        codex.kind = TabKind::Codex;
        let mut opencode = tab("opencode:oc-1", &["-c", "exit 0"]);
        opencode.kind = TabKind::Opencode;
        let mut gemini = tab("gemini:gm-1", &["-c", "exit 0"]); // a clean gemini exit
        gemini.kind = TabKind::Gemini;
        let mut s = WorkspaceSessions {
            tabs: vec![claude, shell, claude2, codex, opencode, gemini],
            active: 1,
            last_active: None,
        };
        for t in &mut s.tabs[1..=5] {
            wait_exit(&mut t.pane);
        }
        // The capture kinds drain-defer their reap; wait so one call reaps.
        wait_drained(&s.tabs[3].pane);
        wait_drained(&s.tabs[4].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        let ids: Vec<String> = app
            .embedded
            .get("w1")
            .map(|s| s.tabs.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default();
        assert_eq!(ids, vec!["claude-1".to_string()], "exited tabs dropped, live Claude kept");
        // The asymmetry, pinned both ways: an exited non-resumable tab (shell,
        // codex, opencode) forgets its sentinel (that tab is gone for good),
        // while an exited resumable one (claude, gemini) keeps its id (an
        // exited conversation resumes later).
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["claude-1".to_string(), "claude-2".to_string(), "gemini:gm-1".to_string()],
            "shell/codex/opencode forgotten; exited claude and gemini still persisted"
        );
    }

    #[tokio::test]
    async fn reap_captures_exit_hint_and_adopts_the_tool_id() {
        // A codex/opencode tab that printed its session id at close: the reap
        // captures it and adopts it in place of the tab- sentinel (same slot,
        // title moved), so the next reopen resumes the tool's session.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "codex:tab-c1");
        app.state.add_embedded_session("w1", "opencode:tab-o1");
        app.state.set_embedded_session_title("w1", "codex:tab-c1", "build");
        let mut cx = tab(
            "codex:tab-c1",
            &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'"],
        );
        cx.kind = TabKind::Codex;
        let mut oc = tab(
            "opencode:tab-o1",
            &["-c", "printf 'opencode -s ses_065287c2dffe50qgIn97S9Y0Yf\\r\\n'"],
        );
        oc.kind = TabKind::Opencode;
        let mut s = WorkspaceSessions { tabs: vec![cx, oc], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_exit(&mut s.tabs[1].pane);
        // The reader thread drains the hint after the exit; wait for the
        // hint AND the reader's EOF so the single reap below takes the
        // no-defer fast path deterministically.
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_screen_contains(&s.tabs[1].pane, "opencode -s ");
        wait_drained(&s.tabs[0].pane);
        wait_drained(&s.tabs[1].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[
                "codex:019f7db3-4810-7213-83c7-58e1e93baded".to_string(),
                "opencode:ses_065287c2dffe50qgIn97S9Y0Yf".to_string()
            ],
            "the captured tool ids replace the sentinels in the same slots"
        );
        assert_eq!(
            app.state.embedded_session_title("w1", "codex:019f7db3-4810-7213-83c7-58e1e93baded"),
            Some("build"),
            "the user's tab title moves onto the captured id"
        );
        assert!(
            !app.embedded.contains_key("w1"),
            "dead tabs are dropped; the entries persist for reopen"
        );
    }

    #[tokio::test]
    async fn reap_defers_capture_until_the_reader_drains() {
        // "try_wait reports the exit but the reader hasn't drained yet": a
        // reap in that window must DEFER the tab whole (no scan, no forget,
        // tab kept), then capture on a later tick once the reader finished.
        // The window is pinned via the pane's test seam: it cannot be held
        // open with real processes (macOS revokes the pty when the
        // session-leader child exits, so a grandchild's slave fd doesn't
        // block EOF), while everything else here is a real exited pane.
        let mut app = test_app();
        app.config.codex_bin = Some("sh".to_string()); // never launch a real codex
        app.state.add_embedded_session("w1", "codex:tab-c1");
        let mut cx = tab(
            "codex:tab-c1",
            &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'"],
        );
        cx.kind = TabKind::Codex;
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_drained(&s.tabs[0].pane);
        s.tabs[0].pane.force_reader_unfinished = true; // reopen the window
        app.embedded.insert("w1".to_string(), s);

        // Reader "still running": one reap must defer (this fails
        // immediately if the drain-defer is removed: the hint-less exit
        // would forget the sentinel and drop the tab).
        app.reap_embedded(Instant::now());
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["codex:tab-c1".to_string()],
            "a deferred tab's entry is untouched"
        );
        assert_eq!(app.embedded["w1"].tabs.len(), 1, "the undrained tab is not reaped");

        // The reader finishes: the next reap captures.
        app.embedded.get_mut("w1").unwrap().tabs[0].pane.force_reader_unfinished = false;
        app.reap_embedded(Instant::now());
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["codex:019f7db3-4810-7213-83c7-58e1e93baded".to_string()],
            "the captured id replaces the sentinel once the reader drained"
        );
        assert!(!app.embedded.contains_key("w1"), "the drained tab was reaped");
    }

    #[tokio::test]
    async fn reap_grace_expiry_never_scans_the_undrained_grid() {
        // A reader still not finished when EXIT_DRAIN_GRACE expires: the tab
        // is reaped so a pathological reader can't pin it forever, but the
        // grid is NEVER scanned, even though this one holds a fully valid
        // hint: an undrained grid can hold a truncated yet shape-valid
        // token, and a partial hint must never be adopted (the teardown
        // capture has the same policy). Hint-less, the codex sentinel entry
        // follows the forget rule. Same pane test seam as the defer test
        // above (the window can't be held open with real processes).
        let mut app = test_app();
        app.config.codex_bin = Some("sh".to_string()); // never launch a real codex
        app.state.add_embedded_session("w1", "codex:tab-c1");
        let mut cx = tab(
            "codex:tab-c1",
            &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'"],
        );
        cx.kind = TabKind::Codex;
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_drained(&s.tabs[0].pane);
        s.tabs[0].pane.force_reader_unfinished = true; // never "finishes"
        app.embedded.insert("w1".to_string(), s);

        // First reap stamps exit_seen (= t0) and defers.
        let t0 = Instant::now();
        app.reap_embedded(t0);
        assert_eq!(app.embedded["w1"].tabs.len(), 1, "still deferred inside the grace");

        // Past the grace with the reader still unfinished: reaped WITHOUT a
        // scan (adopting the grid's valid hint here means the gate is gone).
        app.reap_embedded(t0 + EXIT_DRAIN_GRACE + Duration::from_millis(1));
        assert!(!app.embedded.contains_key("w1"), "the tab is reaped at grace expiry");
        assert!(
            app.state.embedded_session_ids("w1").is_empty(),
            "the undrained grid's hint was not adopted; the sentinel is forgotten"
        );
    }

    #[tokio::test]
    async fn reap_keeps_a_reprinted_captured_id_without_rewriting() {
        // A reopened captured id whose close re-prints the same id: keep the
        // entry (and its title) with no write. A replace here would trip
        // replace_embedded_session's old == new debug_assert.
        let mut app = test_app();
        let id = "codex:019f7db3-4810-7213-83c7-58e1e93baded";
        app.state.add_embedded_session("w1", id);
        app.state.set_embedded_session_title("w1", id, "build");
        let mut cx =
            tab(id, &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'"]);
        cx.kind = TabKind::Codex;
        cx.was_resume = true; // a reopened captured id IS a resume (exit 0 here)
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_drained(&s.tabs[0].pane); // one reap call must not drain-defer
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[id.to_string()],
            "the entry survives untouched, no duplicate appended"
        );
        assert_eq!(
            app.state.embedded_session_title("w1", id),
            Some("build"),
            "the title survives the no-op"
        );
    }

    #[tokio::test]
    async fn reap_forgets_the_entry_when_the_hint_duplicates_another_slot() {
        // A hint naming an id that is already persisted in another slot (the
        // user manually ran `codex resume X` in a new tab) must NOT be
        // adopted: a duplicate entry breaks the id-keyed restore/remove
        // invariants (and trips replace_embedded_session's debug_assert).
        // The tab falls through to the forget arm, exactly pre-capture.
        let mut app = test_app();
        let captured = "codex:019f7db3-4810-7213-83c7-58e1e93baded";
        app.state.add_embedded_session("w1", captured);
        app.state.add_embedded_session("w1", "codex:tab-t1");
        let mut cx = tab(
            "codex:tab-t1",
            &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'"],
        );
        cx.kind = TabKind::Codex;
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_drained(&s.tabs[0].pane); // one reap call must not drain-defer
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[captured.to_string()],
            "the duplicate hint is dropped and the exited tab's sentinel forgotten"
        );
    }

    #[test]
    fn reap_keeps_a_captured_id_on_a_hintless_exit() {
        // A codex tab already carrying a captured id (early store capture)
        // whose process dies without printing a hint: the entry survives
        // like an exited claude tab's does (the captured session resumes on
        // reopen); only the dead runtime tab drops. `Ctrl+A x` still
        // forgets. Pre-clause, the forget arm deleted the good captured id.
        let mut app = test_app();
        let id = "codex:019f7db3-4810-7213-83c7-58e1e93baded";
        app.state.add_embedded_session("w1", id);
        let mut cx = tab(id, &["-c", "printf 'no hint here\\r\\n'"]);
        cx.kind = TabKind::Codex;
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_drained(&s.tabs[0].pane); // one reap call must not drain-defer
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[id.to_string()],
            "a captured (resume-eligible) entry survives a hint-less exit"
        );
        assert!(!app.embedded.contains_key("w1"), "the dead tab is dropped");
    }

    #[tokio::test]
    async fn grid_hint_never_downgrades_a_store_verified_codex_id() {
        // Codex: the persisted id came from its session store (early capture
        // or the quit sweep), which is authoritative; conversation TEXT that
        // happens to render `codex resume <other-uuid>` (a quoted
        // transcript, a help snippet) must not override it at exit. Opencode
        // has no store capture: its exit hint is the only source and
        // legitimately changes when the user switches sessions in-tab, so an
        // eligible opencode entry stays adoptable.
        let mut app = test_app();
        let cx_id = "codex:019f7db3-4810-7213-83c7-58e1e93baded";
        let oc_id = "opencode:ses_065287c2dffe50qgIn97S9Y0Yf";
        app.state.add_embedded_session("w1", cx_id);
        app.state.add_embedded_session("w1", oc_id);
        let mut cx = tab(
            cx_id,
            &["-c", "printf 'codex resume 019faaaa-aaaa-7aaa-aaaa-aaaaaaaaaaaa\\r\\n'"],
        );
        cx.kind = TabKind::Codex;
        let mut oc = tab(oc_id, &["-c", "printf 'opencode -s ses_freshB42\\r\\n'"]);
        oc.kind = TabKind::Opencode;
        let mut s = WorkspaceSessions { tabs: vec![cx, oc], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_exit(&mut s.tabs[1].pane);
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_screen_contains(&s.tabs[1].pane, "opencode -s ");
        wait_drained(&s.tabs[0].pane);
        wait_drained(&s.tabs[1].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[cx_id.to_string(), "opencode:ses_freshB42".to_string()],
            "codex keeps the store-verified id; opencode adopts its new exit hint"
        );
        assert!(!app.embedded.contains_key("w1"), "the dead tabs are dropped");
    }

    #[tokio::test]
    async fn reap_skips_capture_on_a_failed_resume_and_heals_fresh() {
        // A captured-resume that fails fast non-zero is healed by the
        // resume-failure net (same kind, fresh tab- sentinel, in place). The
        // capture loop must SKIP the healed tab: its old entry was already
        // replaced, so a capture-write would ghost-append next to the fresh
        // slot. Seeded as a legacy PR-#104 style codex:<uuid> sentinel,
        // which doubles as the one-time-wart coverage: it looks
        // resume-eligible, attempts once, and self-corrects here.
        let mut app = test_app();
        // Pin the bin: the heal's fresh spawn must never launch a real
        // `codex` (present on dev machines, absent on CI).
        app.config.codex_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        let seeded = "codex:aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaaa";
        app.state.add_embedded_session("w1", seeded);
        let mut cx = tab(
            seeded,
            &["-c", "printf 'codex resume 019f7db3-4810-7213-83c7-58e1e93baded\\r\\n'; exit 1"],
        );
        cx.kind = TabKind::Codex;
        cx.was_resume = true;
        let mut s = WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        // Wait for the drain too, or the skip assertion below could pass
        // vacuously on a lost reader race (no hint = nothing to skip); the
        // reader-EOF wait also keeps the single reap off the drain-defer.
        wait_screen_contains(&s.tabs[0].pane, "codex resume ");
        wait_drained(&s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        let s = &app.embedded["w1"];
        assert_eq!(s.tabs.len(), 1, "healed in place, not dropped");
        assert_eq!(s.tabs[0].kind, TabKind::Codex, "the heal respawns the same kind");
        assert!(
            s.tabs[0].capture_since.is_some(),
            "the heal-respawned fresh codex tab re-arms the store-scan cutoff"
        );
        let persisted = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(persisted.len(), 1, "one fresh entry, no ghost append: {persisted:?}");
        assert!(
            persisted[0].starts_with("codex:tab-"),
            "the heal minted a fresh sentinel: {persisted:?}"
        );
        assert_ne!(
            persisted[0], "codex:019f7db3-4810-7213-83c7-58e1e93baded",
            "the failed tab's hint was not captured"
        );
    }

    /// A `sh -c` script that traps SIGTERM, prints an opencode exit hint for
    /// `ses_id`, and exits. The trap kills the background sleep too: it
    /// inherited the PTY slave, and reader EOF (the teardown scan gate)
    /// needs every slave fd closed (the real tools are single processes).
    /// `sleep & wait` rather than a foreground sleep so the trap runs
    /// promptly; READY (printed after the trap is installed) gates the
    /// signal against racing the installation.
    fn term_hint_script(ses_id: &str) -> String {
        format!(
            "trap 'printf \"opencode -s {ses_id}\\r\\n\"; kill $! 2>/dev/null; exit 0' TERM; \
             printf READY; sleep 60 & wait $!"
        )
    }

    #[test]
    fn teardown_capture_adopts_hint_from_a_sigtermed_pane() {
        // The quit/detach path for a LIVE opencode tab: SIGTERM makes the
        // tool print its resumable session id (verified against the real
        // binary); the teardown drains the reader and adopts the id in the
        // entry's slot, saving state itself (at quit nothing saves after).
        let mut app = test_app();
        app.state.add_embedded_session("w1", "opencode:tab-o1");
        let script = term_hint_script("ses_TESTCAP123");
        let mut oc = tab("opencode:tab-o1", &["-c", &script]);
        oc.kind = TabKind::Opencode;
        wait_screen_contains(&oc.pane, "READY");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![oc], active: 0, last_active: None },
        );

        app.capture_panes_on_teardown(None);

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["opencode:ses_TESTCAP123".to_string()],
            "the SIGTERM-printed id replaces the sentinel"
        );
    }

    #[test]
    fn teardown_capture_never_hangs_on_a_term_ignoring_child() {
        // The drain is ONE shared bounded grace: a child that ignores
        // SIGTERM (its reader never hits EOF) can't hang quit, its grid is
        // just not scanned, and the pane is left for the kill machinery.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "opencode:tab-o1");
        let mut oc = tab("opencode:tab-o1", &["-c", "trap '' TERM; printf READY; sleep 60"]);
        oc.kind = TabKind::Opencode;
        wait_screen_contains(&oc.pane, "READY");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![oc], active: 0, last_active: None },
        );

        let start = Instant::now();
        app.capture_panes_on_teardown(None);

        assert!(
            start.elapsed() < TEARDOWN_CAPTURE_GRACE + Duration::from_secs(1),
            "bounded: returned once the shared grace elapsed ({:?})",
            start.elapsed()
        );
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["opencode:tab-o1".to_string()],
            "no drained hint, entry unchanged"
        );
        assert!(
            !app.embedded.get_mut("w1").unwrap().tabs[0].pane.has_exited(),
            "the TERM-ignoring child is left alive for the SIGHUP/SIGKILL teardown"
        );
    }

    #[test]
    fn teardown_capture_scopes_to_the_given_workspace() {
        // Detach/stop/cleanup capture ONE workspace: the other workspace's
        // pane must not be signaled and its entry must not change.
        let mut app = test_app();
        app.workspaces.push(Workspace {
            id: "w2".into(),
            name: "ws-two".into(),
            repo_id: "r1".into(),
            working_dir: "/tmp/alpha".into(),
            active: false,
            created_at: 0,
            worktree_path: None,
            branch_name: None,
        });
        app.state.add_embedded_session("w1", "opencode:tab-o1");
        app.state.add_embedded_session("w2", "opencode:tab-o2");
        let s1 = term_hint_script("ses_TESTCAPWONE");
        let s2 = term_hint_script("ses_TESTCAPWTWO");
        let mut o1 = tab("opencode:tab-o1", &["-c", &s1]);
        o1.kind = TabKind::Opencode;
        let mut o2 = tab("opencode:tab-o2", &["-c", &s2]);
        o2.kind = TabKind::Opencode;
        wait_screen_contains(&o1.pane, "READY");
        wait_screen_contains(&o2.pane, "READY");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![o1], active: 0, last_active: None },
        );
        app.embedded.insert(
            "w2".to_string(),
            WorkspaceSessions { tabs: vec![o2], active: 0, last_active: None },
        );

        app.capture_panes_on_teardown(Some("w1"));

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["opencode:ses_TESTCAPWONE".to_string()],
            "the scoped workspace's hint is captured"
        );
        assert_eq!(
            app.state.embedded_session_ids("w2"),
            &["opencode:tab-o2".to_string()],
            "the other workspace's entry is untouched"
        );
        assert!(
            !app.embedded.get_mut("w2").unwrap().tabs[0].pane.has_exited(),
            "the other workspace's pane was never signaled"
        );
    }

    #[test]
    fn teardown_capture_ignores_non_capture_kinds() {
        // Claude/shell tabs never print an exit hint: zero capture targets
        // means an immediate return (quit stays instant) and no signal.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "claude-1");
        let cl = tab("claude-1", &["-c", "sleep 60"]);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![cl], active: 0, last_active: None },
        );

        let start = Instant::now();
        app.capture_panes_on_teardown(None);

        assert!(
            start.elapsed() < Duration::from_millis(500),
            "zero targets: no drain wait at all ({:?})",
            start.elapsed()
        );
        assert!(
            !app.embedded.get_mut("w1").unwrap().tabs[0].pane.has_exited(),
            "a claude pane is never SIGTERMed by the capture pass"
        );
    }

    #[test]
    fn teardown_capture_scans_an_already_exited_pane() {
        // "User exited opencode, quit before the reap's drain-defer fired":
        // the exited pane's drained grid still holds the hint, and it must
        // count as a target (not trip the zero-target early return).
        let mut app = test_app();
        app.state.add_embedded_session("w1", "opencode:tab-o1");
        let mut oc =
            tab("opencode:tab-o1", &["-c", "printf 'opencode -s ses_TESTCAP456\\r\\n'"]);
        oc.kind = TabKind::Opencode;
        let mut s = WorkspaceSessions { tabs: vec![oc], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        wait_screen_contains(&s.tabs[0].pane, "opencode -s ");
        wait_drained(&s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);

        app.capture_panes_on_teardown(None);

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["opencode:ses_TESTCAP456".to_string()],
            "the dead-but-drained grid is scanned without any reap"
        );
    }

    #[test]
    fn codex_early_capture_adopts_id_and_updates_the_runtime_tab() {
        // An early-capture event for a LIVE codex tab: the entry is adopted
        // in its slot (title moved), the runtime tab is renamed to keep the
        // SessionTab.id == persisted-entry invariant, and the id-keyed
        // activity state migrates: a reset seen watermark would read as
        // unseen output and false-latch "needs you" on a background tab, a
        // stale `last_active` would degrade Ctrl+A l to a no-op, and a
        // dropped `waiting_response` entry would blink the spinner for a
        // tick.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "codex:tab-c1");
        app.state.set_embedded_session_title("w1", "codex:tab-c1", "build");
        let mut cx = tab("codex:tab-c1", &["-c", "printf READY; sleep 30"]);
        cx.kind = TabKind::Codex;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![cx],
                active: 0,
                last_active: Some("codex:tab-c1".to_string()),
            },
        );
        app.viewed_seq.insert("codex:tab-c1".to_string(), 7);
        app.waiting_response.insert("codex:tab-c1".to_string());

        let captured = "codex:019faaaa-aaaa-7aaa-aaaa-aaaaaaaaaaaa";
        let generation = app.embedded["w1"].tabs[0].spawned;
        app.apply_codex_capture("w1", "codex:tab-c1", captured, generation);

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[captured.to_string()],
            "the captured id replaces the sentinel in its slot"
        );
        assert_eq!(
            app.state.embedded_session_title("w1", captured),
            Some("build"),
            "the user's tab title moves onto the captured id"
        );
        assert_eq!(
            app.embedded["w1"].tabs[0].id, captured,
            "the runtime tab follows (id == entry invariant)"
        );
        assert_eq!(
            app.viewed_seq.get(captured).copied(),
            Some(7),
            "the viewed watermark migrates to the new id"
        );
        assert!(
            !app.viewed_seq.contains_key("codex:tab-c1"),
            "nothing stays keyed under the old id"
        );
        assert_eq!(
            app.embedded["w1"].last_active.as_deref(),
            Some(captured),
            "Ctrl+A l keeps pointing at the renamed tab"
        );
        assert!(
            app.waiting_response.contains(captured)
                && !app.waiting_response.contains("codex:tab-c1"),
            "the activity spinner follows without a one-tick blip"
        );
    }

    #[test]
    fn codex_early_capture_drops_a_stale_generation() {
        // Detach then reopen respawns the SAME `tab-` sentinel with a NEW
        // process; an event from the OLD process's poller (carrying the old
        // spawn stamp) must not rename the new tab's entry off the old
        // process's rollout.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "codex:tab-c1");
        let mut cx = tab("codex:tab-c1", &["-c", "sleep 30"]);
        cx.kind = TabKind::Codex;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![cx], active: 0, last_active: None },
        );
        let stale = app.embedded["w1"].tabs[0].spawned + Duration::from_secs(1);

        let captured = "codex:019faaaa-aaaa-7aaa-aaaa-aaaaaaaaaaaa";
        app.apply_codex_capture("w1", "codex:tab-c1", captured, stale);

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &["codex:tab-c1".to_string()],
            "a stale poller's event never writes"
        );
        assert_eq!(
            app.embedded["w1"].tabs[0].id, "codex:tab-c1",
            "the runtime tab keeps its sentinel"
        );
    }

    #[test]
    fn quit_sweep_captures_an_uncaptured_codex_sentinel() {
        // The quit window: a codex tab opened shortly before quit whose
        // poller hasn't fired (or whose event was lost with the loop) must
        // still converge via the final synchronous store sweep, or it keeps
        // its `tab-` sentinel forever (codex prints no hint on SIGTERM).
        // The tabs are built through spawn_tab so the sweep consumes the
        // PRODUCTION capture_since stamping (fresh spawn: Some; resume:
        // None), not a hand-set value.
        let mut app = test_app();
        app.config.codex_bin = Some("sh".to_string()); // never launch a real codex
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into(); // the spawn cwd must exist
        }
        let resumed = "codex:019f7db3-4810-7213-83c7-58e1e93baded";
        app.state.add_embedded_session("w1", resumed);
        assert!(app.spawn_tab(TabKind::Codex, "w1", "/tmp", "ws-one", None));
        assert!(app.spawn_tab(TabKind::Codex, "w1", "/tmp", "ws-one", Some(resumed)));
        let sentinel = app.embedded["w1"].tabs[0].id.clone();
        assert!(sentinel.starts_with("codex:tab-"), "fresh mint: {sentinel}");
        assert!(
            app.embedded["w1"].tabs[0].capture_since.is_some(),
            "a fresh codex spawn stamps the store-scan cutoff"
        );
        assert!(
            app.embedded["w1"].tabs[1].capture_since.is_none(),
            "a resumed codex spawn arms no store capture"
        );

        // The rollout appears AFTER the spawn (so its timestamp passes the
        // production cutoff), codex-0.145.0-shaped line 1 for w1's
        // working_dir (the format is pinned by core's latest_codex_rollout
        // tests).
        let uuid = "019faaaa-aaaa-7aaa-aaaa-aaaaaaaaaaaa";
        let store = tempfile::tempdir().unwrap();
        let day = store
            .path()
            .join(chrono::Local::now().date_naive().format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&day).unwrap();
        let line = serde_json::json!({
            "type": "session_meta",
            "payload": {
                "id": uuid,
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "cwd": "/tmp",
                "originator": "codex-tui",
            }
        });
        std::fs::write(
            day.join(format!("rollout-2026-01-01T00-00-00-{uuid}.jsonl")),
            format!("{line}\n"),
        )
        .unwrap();

        app.sweep_codex_captures(store.path());

        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[resumed.to_string(), format!("codex:{uuid}")],
            "the sweep adopts the rollout id onto the sentinel; the resumed entry is untouched"
        );
        assert_eq!(
            app.embedded["w1"].tabs[0].id,
            format!("codex:{uuid}"),
            "the runtime tab follows"
        );
    }

    #[test]
    fn codex_early_capture_guards_stale_events() {
        let captured = "codex:019faaaa-aaaa-7aaa-aaaa-aaaaaaaaaaaa";
        // No case below has a runtime tab, so the generation guard never
        // engages and any stamp will do.
        let generation = Instant::now();

        // (a) The captured id is already persisted in the workspace (a
        // duplicate would break the id-keyed invariants): no write.
        let mut app = test_app();
        app.state.add_embedded_session("w1", captured);
        app.state.add_embedded_session("w1", "codex:tab-c1");
        app.apply_codex_capture("w1", "codex:tab-c1", captured, generation);
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[captured.to_string(), "codex:tab-c1".to_string()],
            "a duplicate capture is dropped"
        );

        // (b) The entry was closed/forgotten before the event landed: it
        // must not resurrect via replace's absent-old append fallback.
        let mut app = test_app();
        app.apply_codex_capture("w1", "codex:tab-c1", captured, generation);
        assert!(
            app.state.embedded_session_ids("w1").is_empty(),
            "a late capture for a closed tab does not resurrect it"
        );

        // (c) Detached before the capture landed: no runtime tab, but the
        // persisted entry still adopts (the point of early capture is that
        // the id survives without a live pane).
        let mut app = test_app();
        app.state.add_embedded_session("w1", "codex:tab-c1");
        app.apply_codex_capture("w1", "codex:tab-c1", captured, generation);
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            &[captured.to_string()],
            "a detached tab's entry is still adopted"
        );
    }

    #[tokio::test]
    async fn closing_a_shell_tab_forgets_entry_and_title() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.state.add_embedded_session("w1", "shell:s1");
        app.state.set_embedded_session_title("w1", "shell:s1", "build");
        let mut sh = tab("shell:s1", &["-c", "sleep 30"]);
        sh.kind = TabKind::Shell;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![sh], active: 0, last_active: None },
        );
        app.focus = Focus::Embedded;

        app.close_active_session();

        assert!(app.state.embedded_session_ids("w1").is_empty(), "the sentinel is forgotten");
        assert_eq!(
            app.state.embedded_session_title("w1", "shell:s1"),
            None,
            "the title goes in lockstep"
        );
        assert_eq!(app.focus, Focus::Tree, "last tab closed: back to the tree");
    }

    #[tokio::test]
    async fn closed_tab_does_not_resurrect_from_a_stale_baseline() {
        // The merge baseline must advance on every successful save. Left at the
        // startup snapshot, a workspace key first persisted mid-run reads as a
        // concurrent add once its last tab is closed (mine=absent,
        // baseline=absent, disk=present) and the closed tab resurrects on the
        // next reopen. Disk is modeled explicitly via merged_over (the exact
        // merge merge_save applies) because the test suite shares one
        // process-wide KOMMAND0_STATE_DIR, so reading state.json back races
        // other saving tests.
        let mut app = test_app();
        app.config.shell = Some("sh".to_string());
        app.config.claude_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        assert!(app.state_baseline.embedded_session_ids("w1").is_empty(), "fresh at startup");

        // Shell flavor: the sentinel is born on disk mid-run.
        app.new_tab(TabKind::Shell, "w1");
        let shell_id = app.embedded["w1"].tabs[0].id.clone();
        assert_eq!(
            app.state_baseline.embedded_session_ids("w1"),
            std::slice::from_ref(&shell_id),
            "a successful save advances the baseline"
        );
        // The merge that close's own save performs: against the baseline as it
        // stands at close time and a disk that holds the entry (what the
        // spawn's save wrote). Pre-fix the baseline is still the startup
        // snapshot, so the entry reads as a concurrent add and survives.
        let baseline_at_close = app.state_baseline.clone();
        app.close_active_session();
        let mut disk = AppState::default();
        disk.add_embedded_session("w1", &shell_id);
        let merged = app.state.merged_over(&baseline_at_close, disk);
        assert!(
            merged.embedded_session_ids("w1").is_empty(),
            "the closed shell must read as our deletion, not a concurrent add"
        );
        assert!(
            app.state_baseline.embedded_session_ids("w1").is_empty(),
            "close's save advances the baseline past the deletion"
        );

        // Claude flavor: same bug class, fresh --session-id persisted mid-run.
        app.new_tab(TabKind::Claude, "w1");
        let claude_id = app.embedded["w1"].tabs[0].id.clone();
        assert_eq!(
            app.state_baseline.embedded_session_ids("w1"),
            std::slice::from_ref(&claude_id),
            "the claude save advances the baseline too"
        );
        let baseline_at_close = app.state_baseline.clone();
        app.close_active_session();
        let mut disk = AppState::default();
        disk.add_embedded_session("w1", &claude_id);
        let merged = app.state.merged_over(&baseline_at_close, disk);
        assert!(
            merged.embedded_session_ids("w1").is_empty(),
            "the closed claude tab must not resurrect either"
        );
    }

    #[tokio::test]
    async fn ctrl_a_d_detaches_panes_but_keeps_persisted_sessions() {
        let mut app = test_app();
        app.config.shell = Some("sh".to_string());
        app.config.claude_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.new_tab(TabKind::Claude, "w1");
        app.new_tab(TabKind::Shell, "w1");
        let ids = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(ids.len(), 2, "one claude + one shell tab persisted");
        assert_eq!(app.focus, Focus::Embedded);
        // An unrelated workspace's live pane must survive the detach.
        app.embedded.insert(
            "w2".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("sess-w2", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );

        // Through the real dispatch, not a direct method call: Ctrl+A arms the
        // prefix, d detaches.
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        press(&mut app, KeyCode::Char('d')).await;

        assert!(!app.embedded.contains_key("w1"), "the live panes are gone");
        assert!(
            app.embedded.contains_key("w2"),
            "detach is scoped to the selected workspace"
        );
        assert!(!app.prefix_armed, "the prefix is consumed");
        assert_eq!(
            app.state.embedded_session_ids("w1"),
            ids,
            "detach keeps every persisted entry (unlike close_active_session)"
        );
        assert_eq!(app.focus, Focus::Tree, "detach lands back on the tree");
    }

    #[test]
    fn closing_a_hup_ignoring_tab_does_not_wait_for_it() {
        let mut app = app_with_pane(HUP_IGNORING);
        let pid = pane::tests::wait_for_pid(&app.embedded["w1"].tabs[0].pane);
        app.focus = Focus::Embedded;

        app.close_active_session();
        let left = !app.embedded.contains_key("w1");
        let queued = queued_teardowns(&app);
        let alive_after_close = alive(pid);
        app.join_teardowns();
        let died = pane::tests::wait_for_death(pid, Duration::from_secs(5));
        if !died {
            pane::tests::kill_leftovers(pid);
        }

        assert!(left, "the tab left at once");
        assert_eq!(queued, [vec!["w1".to_string()]], "its kill runs in the background");
        assert!(alive_after_close, "close returned before the process died");
        assert!(died, "the join waited for the kill");
    }

    #[tokio::test]
    async fn detaching_returns_before_its_panes_die() {
        let mut app = app_with_pane(HUP_IGNORING);
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", HUP_IGNORING]));
        let pids: Vec<i32> =
            app.embedded["w1"].tabs.iter().map(|t| pane::tests::wait_for_pid(&t.pane)).collect();
        app.focus = Focus::Embedded;

        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        press(&mut app, KeyCode::Char('d')).await;
        let left = !app.embedded.contains_key("w1");
        let queued = queued_teardowns(&app);
        let alive_after_detach = pids.iter().all(|&p| alive(p));
        app.join_teardowns();
        let survivors: Vec<i32> = pids
            .iter()
            .copied()
            .filter(|&p| !pane::tests::wait_for_death(p, Duration::from_secs(5)))
            .collect();
        for &p in &survivors {
            pane::tests::kill_leftovers(p);
        }

        assert!(left, "the tabs left at once");
        assert_eq!(queued, [vec!["w1".to_string()]], "one background kill for the workspace");
        assert!(alive_after_detach, "detach returned before the processes died");
        assert!(survivors.is_empty(), "the join waited for the kill");
    }

    #[tokio::test]
    async fn reopen_shell_spawn_failure_forgets_the_entry() {
        // KOMMAND0_SHELL would override config.shell and mask the failure path.
        assert!(
            std::env::var("KOMMAND0_SHELL").is_err(),
            "test needs the config-shell path; unset KOMMAND0_SHELL"
        );
        let mut app = test_app();
        // A missing binary makes Pane::spawn return Err (the claude twin of this
        // trick is pinned by the failed-resume e2e).
        app.config.shell = Some("/nonexistent/kommand0-shell".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.state.add_embedded_session("w1", "shell:s1");

        app.toggle_embedded();

        assert!(!app.embedded.contains_key("w1"), "no tabs opened");
        assert!(
            app.state.embedded_session_ids("w1").is_empty(),
            "the unspawnable sentinel is forgotten so the Vec stays aligned"
        );
        assert!(
            app.embed_error
                .as_ref()
                .is_some_and(|(_, m)| m.contains("Failed to start shell")),
            "the failure is surfaced: {:?}",
            app.embed_error
        );
        assert_eq!(app.focus, Focus::Tree, "nothing spawned: stay on the tree");
    }

    #[tokio::test]
    async fn jump_to_waiting_is_a_noop_when_nothing_waits() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let before = app.selected_workspace().map(|w| w.id.clone());
        app.jump_to_waiting(true);
        assert_eq!(app.selected_workspace().map(|w| w.id.clone()), before, "nothing waiting: no move");
    }

    #[test]
    fn mouse_tree_click_accounts_for_scroll_offset() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let click = |app: &mut App, row: u16| {
            mouse::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        let mut app = test_app();
        // Enough workspace rows that the list could scroll.
        for n in 2..=5 {
            app.state.workspaces.push(Workspace {
                id: format!("w{n}"),
                name: format!("ws-{n}"),
                repo_id: "r1".into(),
                working_dir: "/tmp".into(),
                active: true,
                created_at: 0,
                worktree_path: None,
                branch_name: None,
            });
        }
        app.workspaces = app.state.workspaces.clone();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);

        // Screen row 2 = the 2nd in-pane row (viewport row 1), a workspace row
        // (row 1 is the repo header). Offset 0 selects it directly.
        app.tree_scroll_offset = 0;
        click(&mut app, 2);
        let base = app.selected_index;
        // Same screen row, but the list has scrolled 2 rows: select 2 lower.
        app.tree_scroll_offset = 2;
        click(&mut app, 2);
        assert_eq!(
            app.selected_index,
            base + 2,
            "a tree click maps the viewport row through the scroll offset"
        );
    }

    #[test]
    fn embedded_tree_click_returns_focus_to_tree() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = test_app();
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 20);
        app.focus = Focus::Embedded;
        // A left-click in empty tree space (well below any row) must focus the
        // tree — with one repo/one workspace the tree is mostly empty, so this
        // is the only way to click back out of the embedded pane.
        app.handle_embedded_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 15,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focus, Focus::Tree);
    }

    #[test]
    fn content_click_without_a_session_keeps_tree_focus() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = test_app();
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 20);
        app.focus = Focus::Tree;
        // No embedded session is live, so a click in the content pane must not
        // steal focus into a dead pane.
        mouse::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 50,
                row: 10,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.focus, Focus::Tree);
    }

    #[test]
    fn tree_click_on_a_running_workspace_focuses_its_session() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 20);
        let click = |app: &mut App, row: u16| {
            mouse::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        // Screen row 2 = ws-one (row 1 is the repo header). Without a live
        // session the click selects it but keeps the tree: nothing to type into.
        click(&mut app, 2);
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w1"));
        assert_eq!(app.focus, Focus::Tree);

        // With a live session the same click hands the keyboard to it, and
        // drops a half-typed Ctrl+A prefix like every other focus flip.
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![tab("claude-1", &["-c", "sleep 30"])], active: 0, last_active: None },
        );
        app.prefix_armed = true;
        click(&mut app, 2);
        assert_eq!(app.focus, Focus::Embedded);
        assert!(!app.prefix_armed);

        // A repo row has no session: it still focuses the tree.
        click(&mut app, 1);
        assert_eq!(app.focus, Focus::Tree);
    }

    #[test]
    fn diff_overlay_renders_the_diff_note_for_an_empty_diff() {
        let mut app = test_app();
        app.show_diff = true;
        app.diff_title = "ws-one".into();
        // No files → empty rows → the left pane shows `diff_note` (set here as
        // open_diff would for a genuinely-empty diff).
        app.diff_files.clear();
        app.rebuild_diff_rows();
        app.diff_note = "No committed changes on this branch vs the default branch.".into();
        let text = render_to_string(&mut app, 100, 30);
        assert!(
            text.contains("No committed changes"),
            "an empty diff renders diff_note, not a blank dialog:\n{text}"
        );
    }

    #[test]
    fn open_diff_on_a_fallback_workspace_notes_no_branch_and_renders_it() {
        // A fallback workspace (no worktree_path) has no branch to review: the
        // note distinguishes it from an empty diff / a non-repo, and it renders.
        let mut app = test_app();
        app.workspaces = app.state.workspaces.clone();
        // test_app's w1 already has worktree_path = None (a fallback workspace).
        app.open_diff("w1");
        assert!(app.diff_rows.is_empty());
        assert_eq!(app.diff_note, "This workspace has no branch to review.");
        let text = render_to_string(&mut app, 100, 30);
        assert!(
            text.contains("branch to review"),
            "the no-branch note renders in the dialog:\n{text}"
        );
    }

    #[test]
    fn open_diff_titles_by_branch_and_gates_on_worktree() {
        let mut app = test_app();
        app.workspaces = app.state.workspaces.clone();
        // With a worktree + branch, the title carries the branch.
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.worktree_path = Some("/nonexistent/worktree".into());
            w.branch_name = Some("feat".into());
        }
        app.open_diff("w1");
        assert!(app.show_diff);
        assert_eq!(app.diff_title, "ws-one (feat)");
        // Without a worktree (fallback workspace) it shows the no-branch note.
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.worktree_path = None;
        }
        app.open_diff("w1");
        assert_eq!(app.diff_title, "ws-one");
        assert!(app.diff_rows.is_empty());
        assert!(app.diff_files.is_empty());
    }

    #[tokio::test]
    async fn reopening_the_diff_shows_loading_not_the_old_rows() {
        let (mut app, _repo, _tmp, wt) = app_with_a_real_worktree();
        std::fs::write(wt.join("work.txt"), "work").unwrap();
        git_ok(&wt, &["add", "."]);
        git_ok(&wt, &["commit", "-m", "work"]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.diff_tx = Some(tx);

        press(&mut app, KeyCode::Char('v')).await;
        let (req, files) = recv(&mut rx).await;
        app.finish_diff(req, files);
        assert_eq!(row_labels(&app), ["F:work.txt"], "the first open lists the branch's file");

        // Reopened, its reply not in yet: the old rows must not render
        // against the cleared files.
        press(&mut app, KeyCode::Esc).await;
        press(&mut app, KeyCode::Char('v')).await;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Loading diff"), "{text}");
        press(&mut app, KeyCode::Enter).await;
        press(&mut app, KeyCode::Char('l')).await;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Loading diff"), "{text}");
    }

    #[test]
    fn a_diff_reply_for_a_closed_or_newer_request_is_dropped() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/nonexistent/wt".into());
        let files = || Some(vec![file_diff("a.txt", "@@ -0,0 +1 @@\n+x\n")]);

        app.open_diff("w1");
        let first = app.diff_seq;
        app.show_diff = false;
        app.finish_diff(first, files());
        assert!(app.diff_rows.is_empty(), "a closed dialog takes no reply");

        app.open_diff("w1");
        app.finish_diff(first, files());
        assert!(app.diff_rows.is_empty(), "the earlier request's reply is dropped");
        assert_eq!(app.diff_note, "Loading diff…");

        app.finish_diff(app.diff_seq, files());
        assert_eq!(row_labels(&app), ["F:a.txt"], "the newest request's reply lands");
    }

    #[test]
    fn a_failed_diff_says_so() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/nonexistent/wt".into());
        app.open_diff("w1");
        app.finish_diff(app.diff_seq, None);
        assert!(app.diff_rows.is_empty());
        assert_eq!(app.diff_note, "Couldn't compute a diff: not a git repo.");
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Couldn't compute"), "{text}");
    }

    #[tokio::test]
    async fn open_pr_without_a_branch_of_its_own_says_so() {
        // `p` on a fallback workspace (no worktree): nothing to look up, so the
        // notice says why instead of doing nothing.
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        assert!(app.selected_workspace().is_some_and(|w| w.worktree_path.is_none()));
        assert_eq!(press(&mut app, KeyCode::Char('p')).await, KeyOutcome::Continue);
        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert!(msg.contains("no branch of its own"), "{msg}");
        assert!(is_error);
        assert!(!app.pr_url_inflight);
    }

    #[tokio::test]
    async fn open_pr_lookup_result_shows_the_reason_or_clears_the_wait() {
        let mut app = test_app();
        app.pr_url_inflight = true;
        app.finish_pr_url(Err("no pull requests found for branch \"b\"".into()));
        assert!(!app.pr_url_inflight);
        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert_eq!(msg, "No PR to open: no pull requests found for branch \"b\"");
        assert!(is_error);

        // A found PR clears the "Looking up" notice. (A non-https url, so the
        // test never launches a browser: open_url ignores it.)
        app.profile_notice = Some((PR_LOOKUP_NOTICE.to_string(), false));
        app.finish_pr_url(Ok("http://not-opened".into()));
        assert!(app.profile_notice.is_none());
        // ...but not a notice that replaced it meanwhile.
        app.profile_notice = Some(("other".into(), false));
        app.finish_pr_url(Ok("http://not-opened".into()));
        assert_eq!(app.profile_notice, Some(("other".into(), false)));
    }

    // --- two-pane diff dialog ---

    fn file_diff(path: &str, body: &str) -> kommand0_core::FileDiff {
        kommand0_core::FileDiff {
            path: path.to_string(),
            text: format!("diff --git a/{path} b/{path}\n{body}"),
        }
    }

    /// A diff dialog seeded with `paths` (each an empty-ish section), all folders
    /// expanded, rows rebuilt, selection on the first File.
    fn diff_app(paths: &[&str]) -> App {
        let mut app = test_app();
        app.show_diff = true;
        app.diff_files = paths.iter().map(|p| file_diff(p, "@@ -0,0 +1 @@\n+x\n")).collect();
        for p in paths {
            for parent in folder_prefixes(p) {
                app.diff_expanded.insert(parent);
            }
        }
        app.rebuild_diff_rows();
        app.diff_selected = app
            .diff_rows
            .iter()
            .position(|r| matches!(r, DiffRow::File { .. }))
            .unwrap_or(0);
        app
    }

    fn row_labels(app: &App) -> Vec<String> {
        app.diff_rows
            .iter()
            .map(|r| match r {
                DiffRow::Folder { path, .. } => format!("D:{path}"),
                DiffRow::File { file_idx, .. } => format!("F:{}", app.diff_files[*file_idx].path),
            })
            .collect()
    }

    #[test]
    fn rebuild_diff_rows_nests_folders_and_files_sorted() {
        // Paths in two dirs (out of order) → folder rows before their files, in a
        // stable sorted order, with the right depths.
        let app = diff_app(&["src/main.rs", "README.md", "src/lib.rs", "docs/guide.md"]);
        assert_eq!(
            row_labels(&app),
            vec![
                "F:README.md",   // top-level file
                "D:docs",        // folder
                "F:docs/guide.md",
                "D:src",         // folder (its two files, sorted)
                "F:src/lib.rs",
                "F:src/main.rs",
            ]
        );
        // Depth: top-level file 0, folder 0, nested file 1.
        assert!(matches!(app.diff_rows[0], DiffRow::File { depth: 0, .. }));
        assert!(matches!(app.diff_rows[1], DiffRow::Folder { depth: 0, .. }));
        assert!(matches!(app.diff_rows[2], DiffRow::File { depth: 1, .. }));
    }

    #[test]
    fn rebuild_diff_rows_hides_a_collapsed_folders_descendants() {
        let mut app = diff_app(&["src/main.rs", "src/lib.rs", "README.md"]);
        // Collapse `src`: its two files disappear; the folder row stays.
        app.diff_expanded.remove("src");
        app.rebuild_diff_rows();
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src"]);
        // Re-expand: files reappear.
        app.diff_expanded.insert("src".into());
        app.rebuild_diff_rows();
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src", "F:src/lib.rs", "F:src/main.rs"]);
    }

    #[test]
    fn rebuild_diff_rows_hides_a_nested_collapsed_subtree() {
        // Path-sorted: "a/b/deep.rs" < "a/top.rs" ('/' < 't', and 'b' < 't'), so
        // the `a/b` subtree comes before the top-level file.
        let mut app = diff_app(&["a/b/deep.rs", "a/top.rs"]);
        assert_eq!(
            row_labels(&app),
            vec!["D:a", "D:a/b", "F:a/b/deep.rs", "F:a/top.rs"]
        );
        // Collapsing the outer `a` hides everything under it (including `a/b`).
        app.diff_expanded.remove("a");
        app.rebuild_diff_rows();
        assert_eq!(row_labels(&app), vec!["D:a"]);
    }

    #[tokio::test]
    async fn diff_tab_toggles_focus_between_panes() {
        let mut app = diff_app(&["a.txt"]);
        assert_eq!(app.diff_focus, DiffFocus::Files);
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.diff_focus, DiffFocus::Diff);
        press(&mut app, KeyCode::Tab).await;
        assert_eq!(app.diff_focus, DiffFocus::Files);
    }

    #[tokio::test]
    async fn diff_pending_g_is_reset_on_tab_and_on_close() {
        // The overlay and the tree share `pending_g`; toggling focus or closing
        // must clear it so a half-typed `gg` can't complete across the boundary.
        let mut app = diff_app(&["a.txt"]);
        app.pending_g = true;
        press(&mut app, KeyCode::Tab).await;
        assert!(!app.pending_g, "Tab clears a pending g");

        app.pending_g = true;
        press(&mut app, KeyCode::Esc).await; // close
        assert!(!app.show_diff);
        assert!(!app.pending_g, "closing clears a pending g");
    }

    #[tokio::test]
    async fn diff_jk_move_the_file_selection_in_files_focus() {
        let mut app = diff_app(&["a.txt", "b.txt", "c.txt"]);
        assert_eq!(app.diff_selected, 0);
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(app.diff_selected, 1);
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(app.diff_selected, 2);
        press(&mut app, KeyCode::Char('j')).await; // clamps at the last row
        assert_eq!(app.diff_selected, 2);
        press(&mut app, KeyCode::Char('k')).await;
        assert_eq!(app.diff_selected, 1);
    }

    #[tokio::test]
    async fn diff_enter_expands_and_collapses_a_folder() {
        let mut app = diff_app(&["src/main.rs", "README.md"]);
        // Select the `src` folder row (index 1: README.md, src, src/main.rs).
        app.diff_selected = 1;
        assert!(matches!(app.diff_rows[1], DiffRow::Folder { .. }));
        // h collapses an expanded folder — its file vanishes.
        press(&mut app, KeyCode::Char('h')).await;
        assert!(!app.diff_expanded.contains("src"));
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src"]);
        // Enter (l/Right) re-expands it.
        press(&mut app, KeyCode::Enter).await;
        assert!(app.diff_expanded.contains("src"));
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src", "F:src/main.rs"]);
    }

    #[tokio::test]
    async fn diff_enter_on_a_file_moves_focus_to_the_diff_pane() {
        let mut app = diff_app(&["a.txt"]);
        assert!(matches!(app.diff_rows[app.diff_selected], DiffRow::File { .. }));
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.diff_focus, DiffFocus::Diff);
    }

    #[tokio::test]
    async fn diff_selecting_a_new_file_resets_the_diff_scroll() {
        let mut app = diff_app(&["a.txt", "b.txt"]);
        app.diff_scroll = 5; // as if scrolled into the first file
        press(&mut app, KeyCode::Char('j')).await; // move onto b.txt (a File)
        assert_eq!(app.diff_selected, 1);
        assert_eq!(app.diff_scroll, 0, "landing on a new file resets the body scroll");
    }

    #[test]
    fn diff_overlay_renders_file_tree_and_selected_diff() {
        let mut app = diff_app(&["src/main.rs", "README.md"]);
        // Select the nested file so the right pane shows its added line.
        app.diff_selected = row_labels(&app).iter().position(|l| l == "F:src/main.rs").unwrap();
        let text = render_to_string(&mut app, 100, 30);
        // Left pane: a folder caret and the file names.
        assert!(text.contains('\u{25BE}'), "an expanded folder shows the ▾ caret:\n{text}");
        assert!(text.contains("README.md"), "the left pane lists a filename:\n{text}");
        assert!(text.contains("main.rs"), "the left pane lists the nested filename:\n{text}");
        // Right pane: the selected file's added line.
        assert!(text.contains("+x"), "the right pane shows an added diff line:\n{text}");
    }

    #[test]
    fn diff_overlay_shows_collapsed_caret_for_a_collapsed_folder() {
        let mut app = diff_app(&["src/main.rs"]);
        app.diff_expanded.remove("src");
        app.rebuild_diff_rows();
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains('\u{25B8}'), "a collapsed folder shows the ▸ caret:\n{text}");
    }

    #[test]
    fn diff_click_in_list_selects_and_toggles_a_folder() {
        let mut app = diff_app(&["src/main.rs", "README.md"]);
        // Render to populate the pane rects.
        let _ = render_to_string(&mut app, 100, 30);
        let la = app.diff_list_area;
        // Row index 1 is the `src` folder (README.md, src, src/main.rs).
        let clicked = app.diff_handle_click(la.x + 1, la.y + 1);
        assert!(clicked, "a click in the list area is consumed");
        assert_eq!(app.diff_selected, 1);
        assert!(!app.diff_expanded.contains("src"), "clicking a folder toggles it collapsed");
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src"]);
    }

    #[test]
    fn diff_click_on_a_file_row_selects_it_without_toggling_the_folder() {
        let mut app = diff_app(&["src/main.rs", "README.md"]);
        let _ = render_to_string(&mut app, 100, 30);
        // Rows: [F:README.md (0), D:src (1), F:src/main.rs (2)].
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src", "F:src/main.rs"]);
        let la = app.diff_list_area;
        app.diff_scroll = 7; // as if scrolled into another file's diff
        // Click viewport row 2 (scroll 0) → the FILE src/main.rs.
        let clicked = app.diff_handle_click(la.x + 1, la.y + 2);
        assert!(clicked, "a click in the list area is consumed");
        assert_eq!(app.diff_selected, 2, "lands on the file row");
        assert_eq!(app.diff_focus, DiffFocus::Files);
        assert!(app.diff_expanded.contains("src"), "a file click must NOT toggle the folder");
        assert_eq!(row_labels(&app), vec!["F:README.md", "D:src", "F:src/main.rs"], "rows unchanged");
        assert_eq!(app.diff_scroll, 0, "selecting a file resets the diff scroll");
    }

    #[test]
    fn diff_click_maps_through_a_non_zero_list_scroll() {
        // Every other click test has scroll 0; this pins the `(row - y) + scroll`
        // hit-test math with the list scrolled. 40 files, a short pane, so the
        // list must scroll to keep the selection in view.
        let paths: Vec<String> = (0..40).map(|i| format!("f{i:02}.txt")).collect();
        let refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
        let mut app = diff_app(&refs);
        // Jump to the last file so the render scrolls the list down, then render
        // to commit `diff_list_scroll`.
        app.diff_selected = app.diff_rows.len() - 1;
        let _ = render_to_string(&mut app, 100, 12);
        let scroll = app.diff_list_scroll;
        assert!(scroll > 0, "the list scrolled to keep the selection in view");
        let la = app.diff_list_area;
        // Click the top visible viewport row → index == scroll (not 0).
        let clicked = app.diff_handle_click(la.x + 1, la.y);
        assert!(clicked, "a click in the list area is consumed");
        assert_eq!(
            app.diff_selected, scroll as usize,
            "the top visible row maps to `scroll`, not row 0"
        );
        // Sanity: the selected row is the file the scroll offset points at.
        let want = format!("F:f{:02}.txt", scroll);
        assert_eq!(row_labels(&app)[app.diff_selected], want);
    }

    #[test]
    fn diff_click_in_body_focuses_the_diff_pane() {
        let mut app = diff_app(&["a.txt"]);
        let _ = render_to_string(&mut app, 100, 30);
        let ba = app.diff_body_area;
        assert!(app.diff_handle_click(ba.x + 1, ba.y + 1));
        assert_eq!(app.diff_focus, DiffFocus::Diff);
    }

    #[test]
    fn cli_short_circuit_handles_version_and_help() {
        assert!(
            cli_short_circuit(&["--version".to_string()]).unwrap().starts_with("kommand0 "),
            "--version prints the name + version"
        );
        assert!(cli_short_circuit(&["-V".to_string()]).is_some());
        assert!(cli_short_circuit(&["--help".to_string()]).unwrap().contains("Usage"));
        assert!(
            cli_short_circuit(&["--help".to_string()]).unwrap().contains("--profile"),
            "help documents --profile"
        );
        assert!(cli_short_circuit(&[]).is_none(), "no args launches the TUI");
        assert!(
            cli_short_circuit(&["anything-else".to_string()]).is_none(),
            "unknown args just launch the TUI"
        );
    }

    #[test]
    fn tmux_delivers_csi_u_option_table() {
        // Raw `tmux show -sv` captures carry a trailing newline.
        assert!(tmux_delivers_csi_u(Some("on\n"), Some("csi-u\n")));
        assert!(tmux_delivers_csi_u(Some("always\n"), Some("csi-u\n")));
        // tmux 3.7 defaults (off/xterm): both must be configured.
        assert!(!tmux_delivers_csi_u(Some("off\n"), Some("csi-u\n")));
        assert!(!tmux_delivers_csi_u(Some("on\n"), Some("xterm\n")));
        // An older tmux without the options (query fails) → not delivering.
        assert!(!tmux_delivers_csi_u(None, Some("csi-u\n")));
        assert!(!tmux_delivers_csi_u(Some("on\n"), None));
        assert!(!tmux_delivers_csi_u(None, None));
    }

    #[test]
    fn parse_profile_arg_table() {
        let args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_profile_arg(&args(&[])), Ok(None), "absent");
        assert_eq!(parse_profile_arg(&args(&["--profile", "work"])), Ok(Some("work".into())));
        assert_eq!(parse_profile_arg(&args(&["--profile=work"])), Ok(Some("work".into())));
        assert!(parse_profile_arg(&args(&["--profile"])).is_err(), "missing value");
        assert!(parse_profile_arg(&args(&["--profile="])).is_err(), "empty equals value");
        // …but the space form takes even an empty next arg verbatim —
        // validation rejects it downstream (mirror of the `--profile=` row).
        assert_eq!(parse_profile_arg(&args(&["--profile", ""])), Ok(Some(String::new())));
        // Any position: the whole vector is scanned.
        assert_eq!(
            parse_profile_arg(&args(&["--other", "x", "--profile", "late"])),
            Ok(Some("late".into()))
        );
        // The space form takes the next arg verbatim — unreachable for --help
        // in main() (cli_short_circuit runs first and wins), and validation
        // rejects any leading-'-' name downstream anyway.
        assert_eq!(
            parse_profile_arg(&args(&["--profile", "--help"])),
            Ok(Some("--help".into()))
        );
        // Duplicate flag: first wins (kmd/clap errors instead — deliberate
        // divergence).
        assert_eq!(
            parse_profile_arg(&args(&["--profile", "a", "--profile", "b"])),
            Ok(Some("a".into()))
        );
    }

    #[tokio::test]
    async fn colon_while_filtering_types_a_colon_not_palette() {
        let mut app = test_app();
        app.rebuild_tree();
        press(&mut app, KeyCode::Char('/')).await; // enter the filter box
        assert!(app.filter_input);
        press(&mut app, KeyCode::Char(':')).await;
        assert!(app.palette.is_none(), "`:` while filtering must not open the palette");
        assert_eq!(app.filter_query, ":", "`:` edits the filter query instead");
    }

    async fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            press(app, KeyCode::Char(c)).await;
        }
    }

    /// Read the JSON the settings page wrote for this test's App.
    fn written_config(app: &App) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&app.config_path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn comma_opens_settings_and_esc_closes() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await;
        assert!(app.settings.is_some(), "`,` opens the settings page");
        press(&mut app, KeyCode::Esc).await;
        assert!(app.settings.is_none(), "Esc closes it");
        // The open binding closes too (round-trips through the keymap).
        press(&mut app, KeyCode::Char(',')).await;
        press(&mut app, KeyCode::Char(',')).await;
        assert!(app.settings.is_none());
    }

    #[tokio::test]
    async fn comma_while_filtering_types_a_comma_not_settings() {
        let mut app = test_app();
        app.rebuild_tree();
        press(&mut app, KeyCode::Char('/')).await; // enter the filter box
        assert!(app.filter_input);
        press(&mut app, KeyCode::Char(',')).await;
        assert!(app.settings.is_none(), "`,` while filtering must not open settings");
        assert_eq!(app.filter_query, ",", "`,` edits the filter query instead");
    }

    #[tokio::test]
    async fn settings_edit_commits_to_file_and_config() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await;
        press(&mut app, KeyCode::Char('j')).await; // claude_args -> claude_bin
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "claude-dev").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.config.claude_bin.as_deref(), Some("claude-dev"));
        assert_eq!(written_config(&app)["claude_bin"], "claude-dev");
        let s = app.settings.as_ref().unwrap();
        assert!(s.edit.is_none() && s.error.is_none(), "commit closes the edit");
    }

    #[tokio::test]
    async fn settings_esc_cancels_edit_without_writing() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await;
        press(&mut app, KeyCode::Char('j')).await;
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "nope").await;
        press(&mut app, KeyCode::Esc).await;
        assert!(app.settings.is_some(), "Esc in edit mode only cancels the edit");
        assert_eq!(app.config.claude_bin, None);
        assert!(!app.config_path.exists(), "nothing written on cancel");
    }

    #[tokio::test]
    async fn settings_blank_commit_removes_the_key() {
        let mut app = test_app();
        std::fs::write(&app.config_path, r#"{ "claude_bin": "x", "future_knob": 1 }"#).unwrap();
        app.config.claude_bin = Some("x".into());
        press(&mut app, KeyCode::Char(',')).await;
        press(&mut app, KeyCode::Char('j')).await;
        press(&mut app, KeyCode::Enter).await; // edit seeded with "x"
        press(&mut app, KeyCode::Backspace).await; // now blank
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.config.claude_bin, None);
        let raw = written_config(&app);
        assert!(raw.get("claude_bin").is_none(), "blank removes the key");
        assert_eq!(raw["future_knob"], 1, "unknown keys survive");
    }

    #[tokio::test]
    async fn settings_commit_write_failure_keeps_config_and_shows_error() {
        let mut app = test_app();
        // A directory as the config path: reading it errors (not NotFound), so
        // the commit must fail cleanly — error shown, memory untouched.
        app.config_path = std::env::temp_dir();
        press(&mut app, KeyCode::Char(',')).await;
        press(&mut app, KeyCode::Char('j')).await;
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "claude-dev").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.config.claude_bin, None, "failed write must not touch memory");
        let s = app.settings.as_ref().unwrap();
        assert!(s.error.is_some(), "error surfaces on the page");
        assert!(s.edit.is_some(), "edit stays open to fix/retry");
    }

    #[tokio::test]
    async fn settings_invalid_number_keeps_edit_open_with_error() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await;
        for _ in 0..13 {
            press(&mut app, KeyCode::Char('j')).await; // -> status_refresh_secs
        }
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "fast").await;
        press(&mut app, KeyCode::Enter).await;
        let s = app.settings.as_ref().unwrap();
        assert!(s.error.is_some());
        assert!(s.edit.is_some());
        assert!(!app.config_path.exists(), "invalid input writes nothing");
        // Fixing the value clears the error and commits.
        for _ in 0..4 {
            press(&mut app, KeyCode::Backspace).await; // clear "fast"
        }
        type_str(&mut app, "5").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.config.status_refresh_secs, Some(5));
        assert_eq!(written_config(&app)["status_refresh_secs"], 5);
        assert!(app.settings.as_ref().unwrap().error.is_none());
    }

    #[tokio::test]
    async fn settings_tree_width_commit_applies_and_clamps() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await;
        for _ in 0..14 {
            press(&mut app, KeyCode::Char('j')).await; // -> tree_width_pct (last row)
        }
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "45").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.tree_width_pct, 45, "applies live");
        // Out-of-range input is clamped before it's written.
        press(&mut app, KeyCode::Enter).await; // re-edit, seeded "45"
        press(&mut app, KeyCode::Backspace).await;
        press(&mut app, KeyCode::Backspace).await;
        type_str(&mut app, "999").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(written_config(&app)["tree_width_pct"], 60, "file holds the clamped value");
        assert_eq!(app.tree_width_pct, TREE_WIDTH_MAX);
    }

    #[tokio::test]
    async fn settings_claude_args_respect_quotes_and_roundtrip() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char(',')).await; // claude_args is the first row
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, r#"--append-system-prompt "be terse""#).await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(
            app.config.claude_args,
            vec!["--append-system-prompt".to_string(), "be terse".to_string()],
            "quoted arg stays one argv element"
        );
        // Reopen the seeded edit and commit unchanged: still exactly 2 args
        // (current() re-quotes, so open->Enter must not corrupt the value).
        press(&mut app, KeyCode::Enter).await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(
            written_config(&app)["claude_args"],
            serde_json::json!(["--append-system-prompt", "be terse"])
        );
    }

    #[tokio::test]
    async fn settings_theme_commit_applies_live_and_keeps_overrides() {
        let mut app = test_app();
        // A hand-edited role override must survive a theme change from the page.
        app.config.theme_colors.insert("accent".into(), "#ff8800".into());
        press(&mut app, KeyCode::Char(',')).await;
        for _ in 0..12 {
            press(&mut app, KeyCode::Char('j')).await; // -> theme
        }
        press(&mut app, KeyCode::Enter).await;
        type_str(&mut app, "high-contrast").await;
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.config.theme.as_deref(), Some("high-contrast"));
        assert_eq!(written_config(&app)["theme"], "high-contrast");
        assert_eq!(
            app.theme.error,
            ratatui::style::Color::LightRed,
            "high-contrast base actually applied live (default is Red)"
        );
        assert_eq!(
            app.theme.accent,
            theme::parse_color("#ff8800").unwrap(),
            "theme_colors override survives the live re-apply"
        );
    }

    #[tokio::test]
    async fn palette_jumps_to_an_archived_workspace() {
        let mut app = test_app();
        // An archived (inactive) workspace is still listed; r1 stays collapsed.
        app.workspaces = vec![mk_ws("w1", "ws-one", "r1", None)];
        app.workspaces[0].active = false;
        app.rebuild_tree();

        press(&mut app, KeyCode::Char(':')).await;
        for c in "ws-one".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;

        // The jump lands on the archived row (rebuild_tree lists archived
        // workspaces), not a stale previously-selected one.
        assert!(app.expanded.contains("r1"));
        assert_eq!(
            app.selected_workspace().map(|w| w.id.as_str()),
            Some("w1"),
            "jump reaches an archived workspace"
        );
    }

    #[test]
    fn normalize_stale_running_heals_running_sessions() {
        let mut app = test_app();
        let mk = |id: &str, status| kommand0_core::Session {
            id: id.into(),
            workspace_id: "w1".into(),
            claude_session_id: None,
            pid: None,
            status,
            created_at: 0,
            ended_at: None,
            log_file: format!("{id}.log"),
        };
        app.state.sessions.push(mk("s1", SessionStatus::Running));
        app.state.sessions.push(mk("s2", SessionStatus::Stopped));

        // A persisted Running (crash/SIGKILL leftover) is flipped to Stopped.
        assert_eq!(app.normalize_stale_running(), 1, "one stale Running normalized");
        assert!(
            app.state.sessions.iter().all(|s| s.status != SessionStatus::Running),
            "no Running remains"
        );
        // Idempotent — a second pass finds nothing.
        assert_eq!(app.normalize_stale_running(), 0);
    }

    #[tokio::test]
    async fn capital_a_toggles_archive() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        assert!(app.selected_workspace().unwrap().active);

        press(&mut app, KeyCode::Char('A')).await;
        assert!(
            !app.workspaces.iter().find(|w| w.id == "w1").unwrap().active,
            "A archives an active workspace"
        );

        press(&mut app, KeyCode::Char('A')).await;
        assert!(
            app.workspaces.iter().find(|w| w.id == "w1").unwrap().active,
            "A re-activates an archived workspace"
        );
    }

    #[tokio::test]
    async fn j_k_and_arrows_navigate_tree() {
        let mut app = test_app();
        assert_eq!(app.selected_index, 0);
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(app.selected_index, 1);
        press(&mut app, KeyCode::Char('k')).await;
        assert_eq!(app.selected_index, 0);
        press(&mut app, KeyCode::Down).await;
        assert_eq!(app.selected_index, 1);
        press(&mut app, KeyCode::Up).await;
        assert_eq!(app.selected_index, 0);
    }

    #[tokio::test]
    async fn l_expands_repo_and_h_collapses() {
        let mut app = test_app();
        assert_eq!(app.tree_items.len(), 2);
        press(&mut app, KeyCode::Char('l')).await;
        assert!(app.expanded.contains("r1"));
        assert_eq!(app.tree_items.len(), 3);
        // l on an expanded repo steps into its first child
        press(&mut app, KeyCode::Char('l')).await;
        assert_eq!(app.selected_index, 1);
        // h on a workspace jumps back to the parent repo
        press(&mut app, KeyCode::Char('h')).await;
        assert_eq!(app.selected_index, 0);
        // h on an expanded repo collapses it
        press(&mut app, KeyCode::Char('h')).await;
        assert!(!app.expanded.contains("r1"));
        assert_eq!(app.tree_items.len(), 2);
    }

    #[tokio::test]
    async fn gg_and_shift_g_jump_to_first_and_last() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char('G')).await;
        assert_eq!(app.selected_index, app.tree_items.len() - 1);
        press(&mut app, KeyCode::Char('g')).await;
        assert!(app.pending_g);
        press(&mut app, KeyCode::Char('g')).await;
        assert_eq!(app.selected_index, 0);
        assert!(!app.pending_g);
    }

    #[tokio::test]
    async fn pending_g_is_cancelled_by_other_keys() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char('G')).await;
        press(&mut app, KeyCode::Char('g')).await;
        press(&mut app, KeyCode::Esc).await; // any other key cancels the pending g
        press(&mut app, KeyCode::Char('g')).await;
        // gg never completed: still at the bottom, g is re-armed
        assert_eq!(app.selected_index, app.tree_items.len() - 1);
        assert!(app.pending_g);
    }

    #[tokio::test]
    async fn help_overlay_toggles_and_scrolls() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char('?')).await;
        assert!(app.show_help);
        press(&mut app, KeyCode::Char('j')).await;
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(app.help_scroll, 2);
        press(&mut app, KeyCode::Char('k')).await;
        assert_eq!(app.help_scroll, 1);
        press(&mut app, KeyCode::Esc).await;
        assert!(!app.show_help);
        // Reopening resets scroll
        press(&mut app, KeyCode::Char('?')).await;
        assert_eq!(app.help_scroll, 0);
    }

    #[tokio::test]
    async fn q_quits() {
        let mut app = test_app();
        assert!(press(&mut app, KeyCode::Char('q')).await == KeyOutcome::Quit);
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area();
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            // Trim trailing blanks so snapshots aren't sensitive to right-pad.
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('\n');
        }
        out
    }

    /// The foreground colour of the first cell of `needle` in a fresh render.
    fn fg_of(app: &mut App, w: u16, h: u16, needle: &str) -> ratatui::style::Color {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| render::ui(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        for y in 0..h {
            let from = |x| (x..w).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            if let Some(x) = (0..w).find(|&x| from(x).starts_with(needle)) {
                return buffer[(x, y)].fg;
            }
        }
        panic!("{needle:?} isn't rendered");
    }

    /// Render the app at a fixed size to the full-buffer string (for snapshots).
    fn render_to_string(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| render::ui(frame, app)).unwrap();
        buffer_text(&terminal)
    }

    #[tokio::test]
    async fn renders_repo_tree() {
        let mut app = test_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("alpha"),
            "tree should list repo alpha:\n{text}"
        );
        assert!(text.contains("beta"), "tree should list repo beta:\n{text}");
    }

    #[tokio::test]
    async fn tree_title_shows_a_non_default_profile() {
        let mut app = test_app();
        app.profile_label = Some("work".into());
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Repos · work"), "tree title carries the profile:\n{text}");
    }

    #[test]
    fn profile_delete_candidates_exclude_own_profile() {
        let profiles = vec!["default".to_string(), "work".to_string()];
        let cands = profile_delete_candidates(&profiles, "work");
        assert_eq!(cands.len(), 1, "own profile excluded");
        assert_eq!(cands[0].label, "Delete profile: default");
        assert_eq!(cands[0].detail, "profile");
        assert_eq!(cands[0].match_text, "delete profile default");
        assert_eq!(
            cands[0].action,
            palette::PaletteAction::DeleteProfile { name: "default".into() }
        );
    }

    #[test]
    fn dispatch_delete_profile_preview_error_sets_notice() {
        // Under the unit harness (KOMMAND0_STATE_DIR set) the ambient preview
        // bails, so the dispatch lands on the Err arm: a notice, no modal.
        let mut app = test_app();
        app.dispatch_palette_action(palette::PaletteAction::DeleteProfile {
            name: "ghost".into(),
        });
        let (msg, is_error) = app.profile_notice.clone().expect("notice set");
        assert!(msg.starts_with("Can't delete profile 'ghost'"), "prefix only: {msg}");
        assert!(is_error);
        assert!(!app.modal.is_active(), "no confirm modal on a failed preview");
    }

    #[tokio::test]
    async fn profile_notice_renders_in_tree_border() {
        let mut app = test_app();
        app.profile_notice = Some(("Deleted profile 'work'".into(), false));
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Deleted profile 'work'"), "notice in the tree border:\n{text}");
    }

    #[test]
    fn start_profile_delete_inflight_and_tx_guards() {
        let mut app = test_app();
        // Unwired channel (unit tests): never flips inflight, since nothing
        // would ever clear it.
        app.start_profile_delete("work");
        assert!(!app.profile_delete_inflight, "unwired tx leaves inflight false");
        // Wired but already inflight: the start path must bail BEFORE its
        // notice-clear + spawn. A surviving sentinel notice proves it
        // synchronously (the real path clears the notice before spawning).
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.profile_delete_tx = Some(tx);
        app.profile_delete_inflight = true;
        app.profile_notice = Some(("sentinel".into(), false));
        app.start_profile_delete("work");
        assert_eq!(
            app.profile_notice.as_ref().map(|(m, _)| m.as_str()),
            Some("sentinel"),
            "an inflight start must bail before touching the notice"
        );
    }

    #[test]
    fn profile_delete_notice_covers_all_variants() {
        let s = kommand0_core::ProfileDeleteSummary {
            workspaces: 2,
            worktrees_removed: 1,
            sessions: 3,
        };
        let (msg, is_error) = profile_delete_notice("work", &Ok((s, vec![])));
        assert_eq!(
            msg,
            "Deleted profile 'work' (2 workspace(s), 1 worktree(s) removed, 3 session(s))"
        );
        assert!(!is_error);
        let (msg, is_error) =
            profile_delete_notice("work", &Ok((s, vec!["w1".into(), "w2".into()])));
        assert_eq!(
            msg,
            "Deleted profile 'work' with 2 warning(s), see kommand0.log (1 worktree(s) removed)"
        );
        assert!(!is_error);
        let (msg, is_error) = profile_delete_notice("work", &Err("boom".into()));
        assert_eq!(msg, "Couldn't delete profile 'work': boom");
        assert!(is_error);
    }

    #[test]
    fn profile_delete_target_maps_preview_fields() {
        // Distinct values so any silently swapped pair fails.
        let target = profile_delete_target(
            "work".into(),
            kommand0_core::ProfileDeleteSummary {
                workspaces: 2,
                worktrees_removed: 1,
                sessions: 3,
            },
        );
        match target {
            modal::DeleteTarget::Profile { name, workspaces, worktrees, sessions } => {
                assert_eq!(
                    (name.as_str(), workspaces, worktrees, sessions),
                    ("work", 2, 1, 3)
                );
            }
            _ => panic!("expected a Profile target"),
        }
    }

    #[tokio::test]
    async fn any_key_clears_the_profile_notice() {
        let mut app = test_app();
        app.profile_notice = Some(("Deleted profile 'work'".into(), false));
        press(&mut app, KeyCode::Down).await;
        assert!(app.profile_notice.is_none(), "next tree key clears the notice");

        // A key while an embedded pane owns the keyboard is FORWARDED, not
        // seen by the tree: it must not wipe an unseen result.
        app.profile_notice = Some(("Deleted profile 'work'".into(), false));
        app.focus = Focus::Embedded;
        press(&mut app, KeyCode::Char('x')).await;
        assert!(
            app.profile_notice.is_some(),
            "an embedded-focused key must not clear the notice"
        );
    }

    #[tokio::test]
    async fn profile_notice_takes_precedence_over_config_warning() {
        let mut app = test_app();
        app.config_warning = Some("bad config".into());
        app.profile_notice = Some(("Deleted profile 'work'".into(), false));
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Deleted profile 'work'"), "notice shown:\n{text}");
        assert!(
            !text.contains("bad config"),
            "config warning hidden while the notice is up:\n{text}"
        );
    }

    #[tokio::test]
    async fn quit_is_blocked_while_a_profile_delete_runs() {
        let mut app = test_app();
        app.profile_delete_inflight = true;
        // A Running session pins the guard's position: it must fire BEFORE
        // the quit arm's session-stopping side effects.
        app.state.sessions.push(kommand0_core::Session {
            id: "s1".into(),
            workspace_id: "w1".into(),
            claude_session_id: None,
            pid: None,
            status: SessionStatus::Running,
            created_at: 0,
            ended_at: None,
            log_file: "/tmp/s1.log".into(),
        });
        let out = press(&mut app, KeyCode::Char('q')).await;
        assert_eq!(out, KeyOutcome::Continue, "q must not quit mid-delete");
        let (msg, _) = app.profile_notice.clone().expect("notice set");
        assert!(msg.contains("Profile delete in progress"), "{msg}");
        assert_eq!(
            app.state.sessions[0].status,
            SessionStatus::Running,
            "a blocked quit must not stop sessions"
        );
    }

    #[tokio::test]
    async fn ctrl_a_q_quit_is_blocked_while_a_profile_delete_runs() {
        // Pins the SECOND quit site's guard call (the embedded prefix `q`).
        let mut app = test_app();
        app.profile_delete_inflight = true;
        app.focus = Focus::Embedded;
        app.prefix_armed = true;
        let out = press(&mut app, KeyCode::Char('q')).await;
        assert_eq!(out, KeyOutcome::Continue, "prefix q must not quit mid-delete");
        let (msg, _) = app.profile_notice.clone().expect("notice set");
        assert!(msg.contains("Profile delete in progress"), "{msg}");
    }

    #[tokio::test]
    async fn confirm_profile_delete_dispatches_the_background_delete() {
        // Pins the ConfirmDelete match arm: a `_ =>` fallback would compile
        // and ship the feature dead.
        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.profile_delete_tx = Some(tx);
        app.modal = modal::ModalState::ConfirmDelete {
            target: modal::DeleteTarget::Profile {
                name: "work".into(),
                workspaces: 0,
                worktrees: 0,
                sessions: 0,
            },
        };
        press(&mut app, KeyCode::Char('y')).await;
        assert!(app.profile_delete_inflight, "y on the confirm starts the delete");
    }

    #[test]
    fn jump_repo_moves_between_repo_headers_and_clamps() {
        let mut app = test_app(); // repos alpha (r1, ws-one under it) and beta (r2)
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        // tree: [Repo r1, Workspace w1, Repo r2]
        app.selected_index = 1; // the workspace row
        app.jump_repo(true);
        assert_eq!(app.selected_index, 2, "}} skips the workspace row to the next repo");
        app.jump_repo(true);
        assert_eq!(app.selected_index, 2, "clamps at the last repo (no wrap)");
        app.jump_repo(false);
        assert_eq!(app.selected_index, 0, "{{ jumps back over the workspace row");
        app.jump_repo(false);
        assert_eq!(app.selected_index, 0, "clamps at the first repo");

        // Under an active filter the jumps operate on the filtered rows.
        app.filter_query = "beta".to_string();
        app.rebuild_tree();
        app.selected_index = 0; // only [Repo r2] remains
        app.jump_repo(true);
        assert_eq!(app.selected_index, 0, "single filtered repo: nowhere to jump");
        app.jump_repo(false);
        assert_eq!(app.selected_index, 0);
    }

    #[tokio::test]
    async fn status_line_shows_the_armed_ctrl_a_prefix() {
        let mut app = test_app();
        app.focus = Focus::Embedded;
        app.prefix_armed = true;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Ctrl+A …"), "armed indicator shown:\n{text}");
        assert!(text.contains("d detach"), "hint lists detach:\n{text}");
        assert!(text.contains("x close"), "the pane's hint lists close:\n{text}");

        // Disarmed (the very next key clears the prefix): back to the
        // resting hint, no armed marker.
        app.prefix_armed = false;
        let text = render_to_string(&mut app, 100, 30);
        assert!(!text.contains("Ctrl+A …"), "indicator gone when disarmed:\n{text}");
        assert!(text.contains("Ctrl+] tree"), "resting hint back:\n{text}");

        app.focus = Focus::Tree;
        app.prefix_armed = true;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Ctrl+A …"), "armed indicator shown from the tree:\n{text}");
        assert!(!text.contains("x close"), "close is pane only, not offered from the tree:\n{text}");
        app.prefix_armed = false;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Enter open"), "resting tree hint back:\n{text}");
    }

    async fn ctrl_a(app: &mut App) -> KeyOutcome {
        handle_key(app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)).await.unwrap()
    }

    /// w1 selected in tree focus with two live tabs `a` and `b` (both
    /// persisted), `b` active.
    fn app_with_two_background_tabs() -> App {
        let mut app = app_with_pane("sleep 30");
        app.embedded.get_mut("w1").unwrap().push(tab("b", &["-c", "sleep 30"]));
        app.state.add_embedded_session("w1", "a");
        app.state.add_embedded_session("w1", "b");
        app.focus = Focus::Tree;
        app
    }

    #[tokio::test]
    async fn tree_ctrl_a_s_opens_a_shell_tab_not_a_sort() {
        let mut app = app_with_pinned_bins();
        let sorts = (app.state.repo_sort, app.state.workspace_sort);

        ctrl_a(&mut app).await;
        assert!(app.prefix_armed, "Ctrl+A arms the prefix in the tree");
        press(&mut app, KeyCode::Char('s')).await;

        let s = app.embedded.get("w1").expect("a tab was opened");
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].kind, TabKind::Shell);
        assert_eq!(app.focus, Focus::Embedded);
        assert_eq!((app.state.repo_sort, app.state.workspace_sort), sorts, "no sort");
        assert!(!app.prefix_armed);
    }

    #[tokio::test]
    async fn tree_ctrl_a_runs_the_shared_actions() {
        for c in ['a', 'w', 'q'] {
            let mut app = app_with_pinned_bins();
            ctrl_a(&mut app).await;
            assert!(app.prefix_armed, "{c}: Ctrl+A arms the prefix");
            let out = press(&mut app, KeyCode::Char(c)).await;
            assert!(!app.prefix_armed, "{c}: the key consumes it");
            let ran = match c {
                'a' => matches!(app.modal, modal::ModalState::AddRepo { .. }),
                'w' => matches!(&app.modal, modal::ModalState::AddWorkspace { repo_id, .. } if repo_id == "r1"),
                _ => out == KeyOutcome::Quit,
            };
            assert!(ran, "{c}: its action ran");
            assert_eq!(app.focus, Focus::Tree, "{c}");
        }
    }

    #[tokio::test]
    async fn tree_prefix_pane_only_keys_are_noops_without_a_pane() {
        let mut app = app_with_pinned_bins();
        app.state.add_embedded_session("w1", "shell:keep");
        for c in ['1', '[', ']', 'l', 'r', 'x', 'd', 't'] {
            ctrl_a(&mut app).await;
            assert!(app.prefix_armed, "{c}: armed");
            press(&mut app, KeyCode::Char(c)).await;
            assert!(!app.modal.is_active(), "{c}: no modal");
            assert!(!app.embedded.contains_key("w1"), "{c}: no pane opened");
            assert_eq!(app.focus, Focus::Tree, "{c}");
            assert!(!app.prefix_armed, "{c}: prefix consumed");
            assert_eq!(app.state.embedded_session_ids("w1"), ["shell:keep"], "{c}");
        }
    }

    #[tokio::test]
    async fn tree_ctrl_a_2_switches_a_background_tab() {
        let mut app = app_with_two_background_tabs();
        app.embedded.get_mut("w1").unwrap().switch_to(0);
        ctrl_a(&mut app).await;
        press(&mut app, KeyCode::Char('2')).await;
        assert_eq!(app.embedded["w1"].active, 1);
        assert_eq!(app.focus, Focus::Tree, "the switch stays in the background");
    }

    #[tokio::test]
    async fn tree_ctrl_a_x_closes_nothing() {
        let mut app = app_with_two_background_tabs();
        ctrl_a(&mut app).await;
        press(&mut app, KeyCode::Char('x')).await;
        assert_eq!(ids(&app.embedded["w1"]), ["a", "b"]);
        assert_eq!(app.state.embedded_session_ids("w1"), ["a", "b"], "resume ids kept");
        assert!(!app.prefix_armed);
    }

    #[tokio::test]
    async fn tree_ctrl_a_d_detaches_background_tabs_and_keeps_ids() {
        let mut app = app_with_two_background_tabs();
        ctrl_a(&mut app).await;
        press(&mut app, KeyCode::Char('d')).await;
        assert!(!app.embedded.contains_key("w1"), "the live panes are gone");
        assert_eq!(app.state.embedded_session_ids("w1"), ["a", "b"], "ids kept");
        assert_eq!(app.focus, Focus::Tree);
    }

    #[tokio::test]
    async fn tree_ctrl_a_ctrl_a_sends_nothing_to_a_background_pane() {
        let mut app = app_with_two_background_tabs();
        ctrl_a(&mut app).await;
        ctrl_a(&mut app).await;
        let s = &app.embedded["w1"];
        assert!(s.tabs.iter().all(|t| t.pane.last_input_at().is_none()), "nothing typed");
        assert!(!app.prefix_armed);
    }

    #[tokio::test]
    async fn prefix_is_dropped_when_an_overlay_takes_the_next_key() {
        let overlays: [fn(&mut App); 4] = [
            |app| app.open_add_repo_modal(),
            |app| app.show_help = true,
            |app| app.palette = Some(palette::Palette::new(app.palette_candidates())),
            |app| app.settings = Some(settings::SettingsState::default()),
        ];
        for (i, open) in overlays.iter().enumerate() {
            let mut app = app_with_pinned_bins();
            let sorts = (app.state.repo_sort, app.state.workspace_sort);
            ctrl_a(&mut app).await;
            assert!(app.prefix_armed, "overlay {i}: armed");
            open(&mut app);
            press(&mut app, KeyCode::Char('s')).await;
            assert!(!app.embedded.contains_key("w1"), "overlay {i}: no tab");
            assert_eq!((app.state.repo_sort, app.state.workspace_sort), sorts, "overlay {i}");
            assert!(!app.prefix_armed, "overlay {i}: prefix dropped");
            assert!(app.overlay_active(), "overlay {i}: still up, the key was its own");
            if let modal::ModalState::AddRepo { input, .. } = &app.modal {
                assert_eq!(input, "s", "the modal got the key");
            }
            if let Some(p) = &app.palette {
                assert_eq!(p.query, "s", "the palette got the key");
            }
        }
    }

    #[tokio::test]
    async fn a_mouse_down_drops_a_tree_prefix() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        for button in [MouseButton::Left, MouseButton::Right] {
            let mut app = app_with_pinned_bins();
            app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
            app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 20);
            let sort = app.state.workspace_sort;
            ctrl_a(&mut app).await;
            // A click on the empty detail pane: no button, no tree row.
            let down = MouseEvent {
                kind: MouseEventKind::Down(button),
                column: 60,
                row: 15,
                modifiers: KeyModifiers::NONE,
            };
            if !mouse::handle_selection(&mut app, down, &mut Vec::new()) {
                mouse::handle_mouse(&mut app, down);
            }
            assert!(!app.prefix_armed, "{button:?}: the click drops the prefix");
            press(&mut app, KeyCode::Char('s')).await;
            assert_ne!(app.state.workspace_sort, sort, "{button:?}: s is the tree's sort again");
            assert!(!app.embedded.contains_key("w1"), "{button:?}: no tab opened");
        }
    }

    #[tokio::test]
    async fn a_tree_scroll_drops_the_prefix() {
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
        // Workspace row to workspace row, so nothing but the scroll's own
        // clear can drop the prefix.
        let mut app = app_with_pinned_bins();
        app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
        app.state.workspaces = app.workspaces.clone();
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
        ctrl_a(&mut app).await;
        assert!(app.prefix_armed);
        mouse::handle_mouse(
            &mut app,
            MouseEvent { kind: MouseEventKind::ScrollDown, column: 5, row: 2, modifiers: KeyModifiers::NONE },
        );
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w2"));
        assert!(!app.prefix_armed, "the prefix must not retarget to w2");
    }

    #[tokio::test]
    async fn a_divider_grab_drops_the_prefix() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = app_with_pinned_bins();
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 20);
        ctrl_a(&mut app).await;
        let grab = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 29, // the tree's right border
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert!(mouse::handle_divider_drag(&mut app, grab), "the grab starts a drag");
        assert!(!app.prefix_armed);
    }

    #[tokio::test]
    async fn a_reap_in_another_workspace_keeps_the_prefix() {
        // Every prefix action targets the selected workspace (w1), so w2's
        // tab dying retargets nothing: the next key is still a command.
        let mut app = app_with_pane("sleep 30");
        app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
        app.state.workspaces = app.workspaces.clone();
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.embedded.insert(
            "w2".to_string(),
            WorkspaceSessions { tabs: vec![tab("z", &["-c", "exit 0"])], active: 0, last_active: None },
        );
        app.focus = Focus::Embedded;
        ctrl_a(&mut app).await;
        wait_exit(&mut app.embedded.get_mut("w2").unwrap().tabs[0].pane);
        app.reap_embedded(Instant::now());
        assert!(!app.embedded.contains_key("w2"), "w2's tab was reaped");
        assert!(app.prefix_armed, "w1's prefix survives");
        press(&mut app, KeyCode::Char('t')).await;
        assert_eq!(app.focus, Focus::Tree, "t ran as the command, not typed into the pane");
    }

    #[tokio::test]
    async fn a_tree_prefix_survives_a_reap_in_the_selected_workspace() {
        // From the tree `x` closes nothing, so a sibling dying keeps the
        // prefix: dropping it would run `x` as the tree's close, detaching
        // every pane.
        let mut app = app_with_two_background_tabs();
        app.embedded.get_mut("w1").unwrap().push(tab("c", &["-c", "exit 0"]));
        ctrl_a(&mut app).await;
        wait_exit(&mut app.embedded.get_mut("w1").unwrap().tabs[2].pane);
        app.reap_embedded(Instant::now());
        assert!(app.prefix_armed, "still armed");
        press(&mut app, KeyCode::Char('x')).await;
        assert_eq!(ids(&app.embedded["w1"]), ["a", "b"], "nothing closed, nothing detached");
    }

    #[tokio::test]
    async fn an_armed_prefix_does_not_close_a_sibling_after_a_reap() {
        let mut app = app_with_pane("sleep 30");
        app.embedded.get_mut("w1").unwrap().push(tab("b", &["-c", "exit 0"]));
        app.focus = Focus::Embedded;
        ctrl_a(&mut app).await;
        wait_exit(&mut app.embedded.get_mut("w1").unwrap().tabs[1].pane);
        app.reap_embedded(Instant::now());
        press(&mut app, KeyCode::Char('x')).await;
        assert_eq!(ids(&app.embedded["w1"]), ["a"], "the surviving tab is not closed");
    }

    #[tokio::test]
    async fn forgetting_or_following_the_selected_row_drops_the_prefix() {
        // Each changes what the selection (and so the prefix) points at.
        let forget_ws: fn(&mut App) = |app| app.forget_workspace("w1");
        let forget_repo: fn(&mut App) = |app| app.forget_repo("r1");
        let follow: fn(&mut App) = |app| {
            app.cleanup_inflight.insert("w1".into());
            app.on_cleanup_done("w1".into(), Ok(Cleaned::Followed { branch: "elsewhere".into() }));
        };
        for (what, run) in [("forget workspace", forget_ws), ("forget repo", forget_repo), ("follow", follow)] {
            // Other workspaces to land on, so the selection stays on a
            // workspace row and only the method's own clear drops the prefix.
            let mut app = test_app();
            app.workspaces[0].worktree_path = Some("/nonexistent/kommand0-w1".into());
            app.workspaces[0].branch_name = Some("feat".into());
            app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
            app.workspaces.push(mk_ws("w3", "ws-three", "r2", None));
            app.state.workspaces = app.workspaces.clone();
            app.expanded.insert("r1".to_string());
            app.expanded.insert("r2".to_string());
            app.rebuild_tree();
            app.select_workspace_row("w1");
            ctrl_a(&mut app).await;
            assert!(app.prefix_armed, "{what}: armed");
            run(&mut app);
            assert!(app.selected_workspace().is_some(), "{what}: still on a workspace row");
            assert!(!app.prefix_armed, "{what}: dropped");
        }
    }

    // Golden full-screen snapshots of key layouts (geometry/position/borders that
    // the substring `contains` checks above can't catch). A repo is kept selected
    // so the detail pane never renders a workspace's local-timezone timestamp,
    // which would make the snapshot machine-dependent.
    #[tokio::test]
    async fn snapshot_tree_collapsed() {
        let mut app = test_app();
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn snapshot_tree_expanded() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.selected_index = 0; // repo selected (no timestamp in the detail pane)
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn snapshot_palette_overlay() {
        let mut app = test_app();
        app.workspaces = vec![mk_ws("w1", "ws-one", "r1", None)];
        app.rebuild_tree();
        let candidates = app.palette_candidates();
        app.palette = Some(palette::Palette::new(candidates));
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn snapshot_settings_overlay() {
        let mut app = test_app();
        // The page renders config_path in the footer — pin it so the snapshot
        // doesn't churn on the per-test temp path (render-only, never written).
        app.config_path = "/home/user/.config/kommand0/config.json".into();
        app.config.claude_args = vec!["--model".into(), "opus".into()];
        app.settings = Some(settings::SettingsState::default());
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn snapshot_add_repo_modal() {
        let mut app = test_app();
        app.modal = modal::ModalState::AddRepo {
            input: "/some/path".to_string(),
            cursor: "/some/path".len(),
            error: None,
            completions: Vec::new(),
            completion_index: None,
        };
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn snapshot_add_workspace_modal() {
        let mut app = test_app();
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "r1".to_string(),
            repo_name: "demo".to_string(),
            input: "review".to_string(),
            cursor: "review".len(),
            branch: "origin/feat/x".to_string(),
            branch_cursor: "origin/feat/x".len(),
            field: modal::AddWorkspaceField::Branch,
            error: None,
        };
        insta::assert_snapshot!(render_to_string(&mut app, 100, 30));
    }

    #[tokio::test]
    async fn add_workspace_modal_wraps_long_error() {
        let mut app = test_app();
        // Mirrors the real chain for a branch already checked out elsewhere;
        // the informative tail is the worktree path. Sized to wrap well past one
        // line while leaving a row of slack in the flex region at 100x30.
        let error = "couldn't check out branch \"feat/x\": git worktree add failed: \
            fatal: 'feat/x' is already used by worktree at '/Users/u/Library/Application \
            Support/kommand0/worktrees/feat-x'";
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "r1".to_string(),
            repo_name: "demo".to_string(),
            input: String::new(),
            cursor: 0,
            branch: "feat/x".to_string(),
            branch_cursor: "feat/x".len(),
            field: modal::AddWorkspaceField::Branch,
            error: Some(error.to_string()),
        };
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("feat-x'"), "wrapped error shows the path tail:\n{text}");
        assert!(text.contains("Enter: submit"), "footer still renders:\n{text}");

        // Squeeze: on a short terminal the flex region shrinks and the error
        // bottom-clips, but the fields and footer must survive.
        let text = render_to_string(&mut app, 100, 20);
        assert!(text.contains("couldn't check out"), "error head visible when squeezed:\n{text}");
        assert!(text.contains("Enter: submit"), "footer survives the squeeze:\n{text}");
    }

    #[tokio::test]
    async fn the_resolving_modal_names_its_target_and_keeps_its_footer() {
        // The modal is 55% wide and 20% high, so both axes bite at the small
        // end: at 80 columns the first line (41 chars) wraps into a 40-wide
        // paragraph and would push the remote-write notice out, and at 24 rows
        // the inner area is 2-3 rows, where a fixed-height message would eat
        // the footer. The footer is the only thing telling the user Esc does
        // not undo the remote write, so it must survive everywhere.
        // (width, height, repo, whether the modal is tall enough to warn)
        let rows = [
            (100u16, 30u16, "real", true),
            (80, 30, "kommand0", true),
            (80, 24, "kommand0", false),
        ];
        for (w, h, repo, expect_warning) in rows {
            let mut app = test_app();
            app.modal = modal::ModalState::ResolvingIssue {
                repo_id: "real".into(),
                repo_name: repo.into(),
                input: "123".into(),
                branch: None,
            };
            let text = render_to_string(&mut app, w, h);
            let at = format!("at {w}x{h}");
            // The full sentence, not just the repo name: a bare `contains(repo)`
            // is satisfied by the block title alone.
            assert!(
                text.contains(&format!("Resolving issue 123 on {repo}'s")),
                "{at}: names the issue and the repo whose origin is targeted:\n{text}"
            );
            assert!(text.contains("stop waiting"), "{at}: footer survives:\n{text}");
            // The pre-hoc notice that this writes to origin. At 24 rows the
            // modal is too short for it; the footer is what must not go.
            assert_eq!(
                text.contains("may create a new linked branch"),
                expect_warning,
                "{at}: warning presence:\n{text}"
            );
        }
    }

    #[tokio::test]
    async fn the_creating_modal_keeps_its_footer_and_never_names_the_branch() {
        // The issue e2e waits for the branch name to appear in the tree, so
        // the note must not show it first.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "linked-77");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.create_tx = Some(tx);
        app.modal = modal::ModalState::AddWorkspace {
            repo_id: "real".into(),
            repo_name: "real".into(),
            input: String::new(),
            cursor: 0,
            branch: "linked-77".into(),
            branch_cursor: 9,
            field: modal::AddWorkspaceField::Branch,
            error: None,
        };
        press(&mut app, KeyCode::Enter).await;

        for (w, h) in [(80u16, 30u16), (80, 24), (100, 30)] {
            let text = render_to_string(&mut app, w, h);
            let at = format!("at {w}x{h}");
            assert!(text.contains("Add Workspace to real"), "{at}: names the repo:\n{text}");
            assert!(text.contains("Making the git worktree"), "{at}: says what runs:\n{text}");
            assert!(text.contains("Esc hide; it still gets created"), "{at}: footer survives:\n{text}");
            assert!(!text.contains("linked-77"), "{at}: never names the branch:\n{text}");
        }
        let _ = recv(&mut rx).await;
    }

    #[tokio::test]
    async fn add_workspace_label_fits_80_columns() {
        // The modal is 55% wide, so 80 columns is the floor: the label has no
        // wrap and would clip.
        let mut app = test_app();
        app.modal = add_workspace_modal_for("r1", "");
        let text = render_to_string(&mut app, 80, 30);
        assert!(
            text.contains("Name/#issue/URL (blank = from branch):"),
            "the full label fits at 80 columns:\n{text}"
        );
    }

    #[tokio::test]
    async fn confirm_delete_profile_message_wraps() {
        // The profile message carries the workspace/worktree/session counts;
        // it exceeds the modal's inner width and must wrap, not clip.
        let mut app = test_app();
        app.modal = modal::ModalState::ConfirmDelete {
            target: modal::DeleteTarget::Profile {
                name: "personal".to_string(),
                workspaces: 2,
                worktrees: 1,
                sessions: 3,
            },
        };
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("session(s))?"), "wrapped message shows the counts tail:\n{text}");
    }

    #[tokio::test]
    async fn add_repo_modal_wraps_long_error() {
        let mut app = test_app();
        app.modal = modal::ModalState::AddRepo {
            input: "/bad/path".to_string(),
            cursor: 0,
            error: Some(
                "path does not exist or is not a directory: /Users/u/projects/some/missing-dir"
                    .to_string(),
            ),
            completions: Vec::new(),
            completion_index: None,
        };
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("missing-dir"), "wrapped error shows the path tail:\n{text}");
    }

    #[tokio::test]
    async fn add_repo_completions_fill_the_error_region() {
        // Completions reuse the error's flex region when there is no error,
        // one row taller than before (the always-blank error row is gone).
        let mut app = test_app();
        app.modal = modal::ModalState::AddRepo {
            input: "/tmp/".to_string(),
            cursor: "/tmp/".len(),
            error: None,
            completions: vec!["/tmp/one".into(), "/tmp/two".into(), "/tmp/three".into()],
            completion_index: Some(0),
        };
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("/tmp/three"), "last completion visible:\n{text}");
        assert!(text.contains("Tab: complete"), "footer coexists with completions:\n{text}");
    }

    #[tokio::test]
    async fn snapshot_narrow_terminal() {
        let mut app = test_app();
        insta::assert_snapshot!(render_to_string(&mut app, 50, 12));
    }

    #[tokio::test]
    async fn embed_error_only_shows_for_its_workspace() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        // tree: [Repo alpha, Workspace ws-one, Repo beta]
        app.embed_error = Some((
            "w1".to_string(),
            "Failed to start claude in ws-one: boom".to_string(),
        ));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

        // On the failing workspace's own row, the error is shown.
        app.selected_index = 1;
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let on_ws = buffer_text(&terminal);
        assert!(
            on_ws.contains("Failed to start claude"),
            "error should show on its own workspace:\n{on_ws}"
        );

        // On an unrelated node (the beta repo) it must NOT bleed through.
        app.selected_index = 2;
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let on_other = buffer_text(&terminal);
        assert!(
            !on_other.contains("Failed to start claude"),
            "error must not show under an unrelated entity:\n{on_other}"
        );
    }

    #[tokio::test]
    async fn status_line_shows_mode_context_and_hints() {
        let mut app = test_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("TREE"), "status line should show TREE mode:\n{text}");
        assert!(text.contains("q quit"), "status line should show hints:\n{text}");
        assert!(
            text.contains("no live sessions"),
            "status line should show the live-session count:\n{text}"
        );
    }

    #[tokio::test]
    async fn status_line_keeps_mode_badge_on_narrow_terminal() {
        // The hints half is sized by display width (not byte length), so the mode
        // badge isn't starved off a narrow terminal.
        let mut app = test_app();
        let mut terminal = Terminal::new(TestBackend::new(50, 10)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("TREE"),
            "mode badge must survive on a 50-col terminal:\n{text}"
        );
    }

    #[test]
    fn pane_activity_debounces_arms_and_decays() {
        let mut app = test_app();
        let t = Instant::now();

        // One tick of new output: held pending by the debounce, not yet active.
        app.apply_pane_activity(t, &[("w1".to_string(), 1, None)]);
        assert!(
            !app.waiting_response.contains("w1"),
            "a single output tick must not arm (debounce)"
        );

        // A second consecutive tick of new output arms it.
        app.apply_pane_activity(t, &[("w1".to_string(), 2, None)]);
        assert!(
            app.waiting_response.contains("w1"),
            "two consecutive output ticks should mark the pane active"
        );

        // A gap shorter than the window keeps it active (bridges bursty output
        // so the spinner reads as continuous, not flickering).
        app.apply_pane_activity(t + Duration::from_millis(800), &[("w1".to_string(), 2, None)]);
        assert!(
            app.waiting_response.contains("w1"),
            "a sub-window output gap must not drop the spinner"
        );

        // No new output past the active window: decays to idle.
        app.apply_pane_activity(t + Duration::from_millis(2100), &[("w1".to_string(), 2, None)]);
        assert!(
            !app.waiting_response.contains("w1"),
            "a stale pane should decay to idle"
        );

        // A pane that disappears is pruned from all bookkeeping.
        app.apply_pane_activity(t, &[]);
        assert!(app.waiting_response.is_empty());
        assert!(app.pane_seen.is_empty());
        assert!(app.pane_pending.is_empty());
        assert!(app.pane_active_until.is_empty());
        assert!(app.last_output_at.is_empty());
    }

    #[test]
    fn input_driven_output_does_not_arm_or_stamp() {
        let mut app = test_app();
        let t = Instant::now();

        // Output ticks arriving right after user input (scroll-driven redraws)
        // are swallowed: no spinner, no last-output stamp, however long the
        // scrolling goes on.
        for seq in 1..=4 {
            app.apply_pane_activity(t, &[("w1".to_string(), seq, Some(t))]);
        }
        assert!(
            !app.waiting_response.contains("w1"),
            "scroll-driven redraws must not arm the spinner"
        );
        assert!(
            !app.last_output_at.contains_key("w1"),
            "input-driven output must not count for the settle/shell-busy checks"
        );

        // The same cadence with the input grace lapsed arms normally.
        let old_input = Some(t - Duration::from_secs(1));
        app.apply_pane_activity(t, &[("w1".to_string(), 5, old_input)]);
        app.apply_pane_activity(t, &[("w1".to_string(), 6, old_input)]);
        assert!(
            app.waiting_response.contains("w1"),
            "output past the input grace must arm the spinner"
        );
    }

    #[test]
    fn apply_shell_busy_overrides_waiting_response_per_tristate() {
        let mut app = test_app();
        let now = Instant::now();

        // `Some(true)` (foreground command running) marks a shell active when it
        // also produced output recently — even though the output-based pass, with
        // its shorter window, may already have dropped it.
        app.last_output_at.insert("sh1".to_string(), now);
        app.apply_shell_busy(now, &[("sh1".to_string(), Some(true))]);
        assert!(
            app.waiting_response.contains("sh1"),
            "a foreground-busy shell with recent output must spin"
        );

        // Same foreground-busy signal, but the command has gone quiet past the
        // idle window (an open editor / pager just sitting there) — must NOT spin.
        app.last_output_at
            .insert("sh1".to_string(), now - Duration::from_secs(10));
        app.apply_shell_busy(now, &[("sh1".to_string(), Some(true))]);
        assert!(
            !app.waiting_response.contains("sh1"),
            "a quiet foreground process (nvim/less) must not spin"
        );

        // `Some(false)` clears it (the command returned to the prompt).
        app.waiting_response.insert("sh1".to_string());
        app.apply_shell_busy(now, &[("sh1".to_string(), Some(false))]);
        assert!(
            !app.waiting_response.contains("sh1"),
            "an idle shell must stop spinning"
        );

        // `None` ("can't tell") must leave the output-based result untouched —
        // neither clearing an active tab nor adding an idle one.
        app.waiting_response.insert("sh2".to_string());
        app.apply_shell_busy(now, &[("sh2".to_string(), None), ("sh3".to_string(), None)]);
        assert!(
            app.waiting_response.contains("sh2"),
            "None must not clear an output-active tab"
        );
        assert!(!app.waiting_response.contains("sh3"), "None must not add a tab");
    }

    #[test]
    fn apply_shell_busy_ignores_a_foreground_process_that_never_emitted() {
        // The commit's headline case: a shell with a live foreground command
        // (an open nvim/less/pager) that has produced *no* output — so there is
        // no `last_output_at` entry at all — must not spin. `is_some_and` on the
        // missing entry is false, so `Some(true)` takes the clear branch.
        let mut app = test_app();
        let now = Instant::now();
        assert!(
            !app.last_output_at.contains_key("sh1"),
            "precondition: the shell has never emitted output"
        );
        app.apply_shell_busy(now, &[("sh1".to_string(), Some(true))]);
        assert!(
            !app.waiting_response.contains("sh1"),
            "a foreground-busy shell that never produced output must not spin"
        );
    }

    #[test]
    fn shell_busy_override_does_not_leak_into_attention() {
        // A foreground-busy shell spins (waiting_response) but must never raise the
        // "needs you" flag: attention is output-based, the override is not. This
        // guards the decoupling against a future refactor that reads
        // `waiting_response` from the attention path.
        let mut app = test_app();
        let t = Instant::now();

        // Mark the shell foreground-busy with recent output so the override spins it.
        app.last_output_at.insert("sh1".to_string(), t);
        app.apply_shell_busy(t, &[("sh1".to_string(), Some(true))]);
        assert!(app.waiting_response.contains("sh1"), "shell shows active");

        // The attention path (seq-based) never flags it: with no *unseen* output
        // (seq 0), the override's waiting_response entry stays decoupled.
        let later = t + Duration::from_millis(2000);
        let newly = app.recompute_attention(later, &[("sh1".to_string(), 0)]);
        assert!(
            newly.is_empty(),
            "a foreground-busy shell fires no attention notification"
        );
        assert!(
            !app.attention.contains("sh1"),
            "no 'needs you' dot for a busy shell"
        );
        assert!(app.waiting_response.contains("sh1"), "and it keeps spinning");
    }

    #[test]
    fn attention_latches_on_unseen_quiet_and_sticks() {
        let mut app = test_app(); // focus Tree -> nothing is "viewed"
        let t = Instant::now();

        // Fresh output isn't attention until it has gone quiet (settled).
        app.apply_pane_activity(t, &[("s1".to_string(), 1, None)]);
        let newly = app.recompute_attention(t, &[("s1".to_string(), 1)]);
        assert!(!app.attention.contains("s1"), "fresh output isn't attention yet");
        assert!(newly.is_empty(), "no rising edge before settle");

        // Unseen + quiet past the settle window -> latched (rising edge reported).
        let later = t + Duration::from_millis(3000);
        let newly = app.recompute_attention(later, &[("s1".to_string(), 1)]);
        assert!(app.attention.contains("s1"), "unseen + settled => needs you");
        assert_eq!(newly, vec!["s1".to_string()], "rising edge reported once");

        // Resumed output must NOT clear it (no mid-turn strobe) — only viewing does,
        // and a still-latched session is NOT a rising edge (no repeat notification).
        app.apply_pane_activity(later, &[("s1".to_string(), 2, None)]);
        let newly = app.recompute_attention(later, &[("s1".to_string(), 2)]);
        assert!(
            app.attention.contains("s1"),
            "latched attention survives resumed output"
        );
        assert!(newly.is_empty(), "no repeat rising edge while latched");

        // A gone pane is forgotten.
        app.recompute_attention(later, &[]);
        assert!(app.attention.is_empty());
        assert!(app.viewed_seq.is_empty());
    }

    #[test]
    fn viewing_the_active_tab_clears_its_attention() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("s1", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        app.attention.insert("s1".to_string());
        app.focus = Focus::Embedded;

        app.mark_active_viewed();
        assert!(
            !app.attention.contains("s1"),
            "viewing the active tab clears its attention"
        );
        assert!(app.viewed_seq.contains_key("s1"), "viewed_seq is seeded on view");
        assert!(!app.ws_needs_attention("w1"));
    }

    #[test]
    fn attention_clears_per_tab_not_per_workspace() {
        // A workspace stays flagged while a *sibling* tab has unseen output, even
        // while you're viewing another of its tabs — it clears only when you open
        // that specific session.
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"]), tab("b", &["-c", "sleep 30"])],
                active: 0, // viewing tab "a"
                last_active: None,
            },
        );
        app.attention.insert("b".to_string()); // sibling tab "b" came back
        app.focus = Focus::Embedded;

        app.mark_active_viewed(); // marks "a" seen, leaves "b" latched
        assert!(app.ws_needs_attention("w1"), "sibling tab keeps the workspace flagged");
        assert!(app.attention.contains("b"));

        // Switch to "b" and view it -> now it clears.
        app.embedded.get_mut("w1").unwrap().active = 1;
        app.mark_active_viewed();
        assert!(!app.ws_needs_attention("w1"), "viewing the sibling clears it");
    }

    #[test]
    fn attention_relatches_after_view_then_new_output() {
        let mut app = test_app(); // focus Tree
        let t = Instant::now();
        app.apply_pane_activity(t, &[("s1".to_string(), 1, None)]);
        app.recompute_attention(t + Duration::from_millis(3000), &[("s1".to_string(), 1)]);
        assert!(app.attention.contains("s1"), "first latch");

        // Simulate viewing it (seen up to seq 1, cleared).
        app.viewed_seq.insert("s1".to_string(), 1);
        app.attention.remove("s1");

        // New output after viewing, still fresh -> not yet.
        let t2 = t + Duration::from_millis(2000);
        app.apply_pane_activity(t2, &[("s1".to_string(), 2, None)]);
        app.recompute_attention(t2, &[("s1".to_string(), 2)]);
        assert!(!app.attention.contains("s1"), "fresh post-view output isn't attention yet");

        // ...once it settles, it re-latches.
        app.recompute_attention(t2 + Duration::from_millis(3000), &[("s1".to_string(), 2)]);
        assert!(app.attention.contains("s1"), "unseen output after a view re-latches");
    }

    #[test]
    fn visible_pane_seq_follows_selection_tab_and_workspace() {
        let mut app = test_app();
        app.workspaces.push(mk_ws("w2", "docs", "r1", None));
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        assert_eq!(app.visible_pane_seq(), None, "no embedded sessions: no visible pane");

        // w1: tab "a" prints (its seq advances), tab "b" stays silent (seq 0).
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![
                    tab("a", &["-c", "printf X; sleep 30"]),
                    tab("b", &["-c", "sleep 30"]),
                ],
                active: 0,
                last_active: None,
            },
        );
        app.embedded.insert(
            "w2".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("c", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.embedded["w1"].tabs[0].pane.output_seq() == 0 {
            assert!(Instant::now() < deadline, "pane never produced output");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Stable now: "X" was the only output, sleep produces nothing more.
        let a_seq = app.embedded["w1"].tabs[0].pane.output_seq();
        assert_eq!(app.visible_pane_seq(), Some(a_seq), "selected ws: the active tab's seq");

        // Selecting another workspace retargets to ITS active tab while w1's
        // is still the noisy one: every wrong candidate differs from the
        // expected value (an always-w1 mutant would return a_seq here).
        app.select_workspace_row("w2");
        assert_eq!(app.visible_pane_seq(), Some(0), "tracks the workspace selection");
        app.select_workspace_row("w1");
        assert_eq!(app.visible_pane_seq(), Some(a_seq), "and back");

        // A tab switch retargets to the newly active (silent) tab.
        app.embedded.get_mut("w1").unwrap().active = 1;
        assert_eq!(app.visible_pane_seq(), Some(0), "tracks the tab switch");
    }

    #[test]
    fn an_idle_tick_asks_for_no_redraw() {
        let mut app = test_app();
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        let t0 = Instant::now();
        // Six ticks cover a spinner advance (every fifth) with nothing spinning.
        for i in 1..=6 {
            assert!(!app.tick(t0 + Duration::from_millis(50 * i)), "tick {i}");
        }
    }

    #[test]
    fn a_visible_spinner_redraws_once_per_frame() {
        let t0 = Instant::now();
        let redraws = |app: &mut App| {
            (1..=10).filter(|&i| app.tick(t0 + Duration::from_millis(50 * i))).count()
        };
        let mut app = test_app();
        app.cleanup_inflight.insert("w1".into());
        assert_eq!(redraws(&mut app), 2, "a workspace cleanup spinner");
        let mut app = test_app();
        app.repo_cleanup_inflight = Some("r1".into());
        assert_eq!(redraws(&mut app), 2, "a repo cleanup spinner");
        let mut app = test_app();
        app.delete_inflight.insert("w1".into());
        assert_eq!(redraws(&mut app), 2, "a delete spinner");
    }

    #[test]
    fn a_reaped_tab_asks_for_a_redraw() {
        let mut app = test_app();
        let mut s = WorkspaceSessions {
            tabs: vec![tab("a", &["-c", "exit 0"])],
            active: 0,
            last_active: None,
        };
        wait_exit(&mut s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);
        let t0 = Instant::now();
        assert!(app.tick(t0), "the reap drops the tab");
        assert!(!app.embedded.contains_key("w1"));
        assert!(!app.tick(t0 + Duration::from_millis(50)), "nothing left to change");
    }

    #[test]
    fn a_reap_that_only_moves_focus_asks_for_a_redraw() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.focus = Focus::Embedded; // w1 has no live pane
        assert!(app.tick(Instant::now()));
        assert_eq!(app.focus, Focus::Tree);
    }

    #[test]
    fn activity_changes_ask_for_a_redraw() {
        let mut app = test_app();
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "while :; do echo x; sleep 0.02; done"])],
                active: 0,
                last_active: None,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let redraw = app.tick(Instant::now());
            if app.waiting_response.contains("a") {
                assert!(redraw, "the tick that starts the spinner redraws");
                break;
            }
            assert!(Instant::now() < deadline, "the pane never armed the spinner");
        }
    }

    #[test]
    fn a_quiet_session_raises_attention_on_the_tick() {
        let mut app = test_app(); // focus Tree: nobody is viewing the session
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "echo hi; sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.embedded["w1"].tabs[0].pane.output_seq() == 0 {
            assert!(Instant::now() < deadline, "pane never produced output");
            std::thread::sleep(Duration::from_millis(20));
        }
        let t0 = Instant::now();
        app.tick(t0);
        assert!(app.tick(t0 + Duration::from_millis(3100)), "the attention dot redraws");
        assert!(app.attention.contains("a"));
    }

    #[test]
    fn a_pointer_move_repaints_only_on_a_hover_change() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut draw = |app: &mut App| {
            terminal.draw(|frame| render::ui(frame, app)).unwrap();
            terminal.backend().buffer().clone()
        };
        draw(&mut app);
        let i = app
            .hit_regions
            .iter()
            .position(|r| r.action == buttons::HitAction::StartSession)
            .expect("the first detail button is drawn");
        let area = app.hit_regions[i].area;

        app.mouse_pos = Some((area.x, area.y));
        assert_eq!(app.hovered_region(), Some(i));
        let hovered = draw(&mut app);
        app.mouse_pos = Some((area.right() - 1, area.y));
        assert_eq!(app.hovered_region(), Some(i));
        assert!(draw(&mut app) == hovered, "a move inside the button changes nothing");

        // The gap before [Shell], the next button on the row.
        app.mouse_pos = Some((area.right(), area.y));
        assert_eq!(app.hovered_region(), None);
        assert!(draw(&mut app) != hovered, "leaving the button drops its hover style");
    }

    #[test]
    fn a_wake_with_nothing_new_does_nothing() {
        let mut p = Pacer::default();
        p.drew(Some(3));
        assert!(!p.on_wake(Instant::now(), Some(3), false));
        assert_eq!((p.wake_draw_at, p.withheld_since), (None, None));
    }

    #[test]
    fn background_output_during_an_open_frame_does_not_start_the_stall_timer() {
        let mut p = Pacer::default();
        p.drew(Some(3));
        // The visible pane is mid-frame; the output came from another pane.
        assert!(!p.on_wake(Instant::now(), Some(3), true));
        assert_eq!(p.withheld_since, None);
    }

    #[test]
    fn a_mid_frame_wake_waits_for_the_closing_wake() {
        let t0 = Instant::now();
        let mut p = Pacer::default();
        p.drew(Some(1));
        assert!(!p.on_wake(t0, Some(2), true), "the frame is still open");
        assert!(p.on_wake(t0 + Duration::from_millis(5), Some(3), false), "its close draws");
    }

    #[test]
    fn a_deferred_wake_draws_at_its_deadline() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut p = Pacer::default();
        assert!(p.on_wake(t0, Some(1), false));
        p.drew(Some(1));
        assert!(!p.on_wake(ms(5), Some(2), false), "inside the cap");
        assert_eq!(p.wake_draw_at, Some(ms(15)));
        assert!(p.on_deadline(ms(15), Some(3), false));
    }

    #[test]
    fn a_withheld_frame_redraws_on_the_tick_only_after_100_ms() {
        let base = Instant::now();
        let mut p = Pacer::default();
        assert!(p.on_wake(base, Some(1), false));
        p.drew(Some(1));
        let t0 = base + Duration::from_secs(1);
        let ms = |n| t0 + Duration::from_millis(n);
        assert!(!p.on_wake(t0, Some(2), true));
        assert!(!p.on_tick(ms(10), Some(2), true, false));
        assert!(!p.on_tick(ms(50), Some(2), true, false));
        // More output into the same frame doesn't restart the clock.
        assert!(!p.on_wake(ms(60), Some(3), true));
        assert!(p.on_tick(ms(100), Some(3), true, false), "a frame that never closes still shows");
    }

    #[test]
    fn undrawn_output_outside_a_frame_is_drawn_by_the_next_tick() {
        let t0 = Instant::now();
        let mut p = Pacer::default();
        assert!(p.on_wake(t0, Some(1), false));
        p.drew(Some(1));
        // Deferred inside the cap, and the tick comes before the deadline.
        assert!(!p.on_wake(t0 + Duration::from_millis(5), Some(2), false));
        assert!(p.on_tick(t0 + Duration::from_millis(6), Some(2), false, false));
        p.drew(Some(2));
        // Its deadline then finds nothing new, and disarms.
        assert!(!p.on_deadline(t0 + Duration::from_millis(15), Some(2), false));
        assert_eq!(p.wake_draw_at, None);
        assert!(!p.on_tick(t0 + Duration::from_millis(56), Some(2), false, false), "all drawn");
    }

    #[test]
    fn back_to_back_frames_cannot_starve() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut p = Pacer::default();
        assert!(p.on_wake(t0, Some(1), false));
        p.drew(Some(1));
        assert!(!p.on_wake(ms(10), Some(2), true), "a frame opens");
        assert!(!p.on_wake(ms(11), Some(3), false), "it closes inside the cap");
        assert_eq!(p.wake_draw_at, Some(ms(15)));
        assert!(!p.on_wake(ms(14), Some(4), true), "the next frame opens");
        assert!(!p.on_deadline(ms(15), Some(4), true), "the deadline lands mid-frame");
        assert_eq!(p.wake_draw_at, None, "and is spent");
        let close = ms(15) + Duration::from_micros(500);
        assert!(p.on_wake(close, Some(5), false), "the next close draws at once");
    }

    #[test]
    fn user_caused_output_keeps_seen_session_seen_but_not_unseen() {
        // Hover-scroll provokes child redraws while the tree keeps focus, so
        // mark_active_viewed (Embedded-only) never runs; without the advance
        // in apply_pane_activity the scrolled session would latch a false
        // "needs you" 3s later.
        let mut app = test_app(); // focus Tree
        let t = Instant::now();
        // "seen" is fully viewed at seq 1; "unseen" has a backlog (viewed 0 < 5).
        app.apply_pane_activity(
            t,
            &[("seen".to_string(), 1, None), ("unseen".to_string(), 5, None)],
        );
        app.viewed_seq.insert("seen".to_string(), 1);
        // Both bump their seq within INPUT_GRACE of user input (a wheel tick).
        let t2 = t + Duration::from_millis(100);
        app.apply_pane_activity(
            t2,
            &[("seen".to_string(), 2, Some(t2)), ("unseen".to_string(), 6, Some(t2))],
        );
        assert_eq!(app.viewed_seq.get("seen"), Some(&2), "fully-seen session stays seen");
        assert!(
            !app.viewed_seq.contains_key("unseen"),
            "a backlog is never marked seen by a scroll"
        );
        // After the settle window, only the backlog latches.
        let later = t2 + Duration::from_millis(3000);
        app.recompute_attention(later, &[("seen".to_string(), 2), ("unseen".to_string(), 6)]);
        assert!(!app.attention.contains("seen"), "no false latch for scroll-provoked output");
        assert!(app.attention.contains("unseen"), "genuinely unseen output still latches");
    }

    #[test]
    fn attention_count_shows_in_status_bar() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("s1", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        app.attention.insert("s1".to_string());

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("1 waiting"),
            "status bar shows the waiting count:\n{text}"
        );
        assert!(app.ws_needs_attention("w1"), "workspace flagged for attention");
    }

    #[test]
    fn resize_embedded_panes_covers_all_workspaces_and_tabs() {
        let mut app = test_app();
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"]), tab("b", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        app.embedded.insert(
            "w2".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("c", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        // Every pane starts at the tab() helper's 24x80.
        app.resize_embedded_panes(ratatui::layout::Rect::new(31, 2, 50, 20));
        for sessions in app.embedded.values() {
            for t in &sessions.tabs {
                assert_eq!(t.pane.size(), (20, 50), "every tab of every workspace is resized");
            }
        }
    }

    #[tokio::test]
    async fn render_sizes_background_tabs_too() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"]), tab("b", &["-c", "sleep 30"])],
                active: 0, // "a" is visible; "b" is a background tab
                last_active: None,
            },
        );
        app.focus = Focus::Embedded;

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();

        let content = pane_content_rect(app.right_pane_area);
        assert!(content.width > 0 && content.height > 0);
        for t in &app.embedded["w1"].tabs {
            assert_eq!(
                t.pane.size(),
                (content.height, content.width),
                "a render sizes background tabs to the pane, not just the active one"
            );
        }
    }

    #[test]
    fn status_due_schedules_by_activity_selection_and_age() {
        let s = Duration::from_secs;
        // (age since the last check, active, selected) -> due
        let cases = [
            (None, false, false, Some(1)),
            (None, false, true, Some(0)),
            (Some(s(2)), true, false, Some(0)),
            (Some(s(1)), true, false, None),
            (Some(s(9)), false, true, None),
            (Some(s(10)), false, true, Some(0)),
            (Some(s(240)), false, false, None),
            (Some(s(300)), false, false, Some(1)),
        ];
        for (age, active, selected, want) in cases {
            assert_eq!(
                status_due(age, s(2), active, selected),
                want,
                "age {age:?}, active {active}, selected {selected}"
            );
        }
    }

    /// `test_app` with worktree rows `w1`..`wn` under an expanded r1. Their
    /// dirs don't exist, so a check finds no status.
    fn worktree_rows_app(n: usize) -> App {
        let mut app = test_app();
        app.workspaces = (1..=n)
            .map(|i| {
                let dir = format!("/nonexistent/kommand0-w{i}");
                Workspace {
                    worktree_path: Some(dir.clone()),
                    working_dir: dir,
                    ..mk_ws(&format!("w{i}"), &format!("ws-{i}"), "r1", None)
                }
            })
            .collect();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app
    }

    #[test]
    fn apply_branch_status_merges_and_prunes() {
        let mut app = worktree_rows_app(1);
        let on = |branch: &str| kommand0_core::BranchStatus {
            branch: Some(branch.into()),
            ..Default::default()
        };
        assert!(app.apply_branch_status(vec![("w1".into(), Some(on("a")))]), "a new status");
        assert_eq!(app.branch_status["w1"], on("a"));

        // "gone" was deleted while its check ran.
        app.status_checked.insert("gone".into(), Instant::now());
        let changed = app.apply_branch_status(vec![
            ("w1".into(), Some(on("a"))),
            ("gone".into(), Some(on("b"))),
        ]);
        assert!(!changed, "the same status plus a deleted row is no change");
        assert!(!app.branch_status.contains_key("gone"), "a deleted row is not re-inserted");
        assert!(!app.status_checked.contains_key("gone"), "nor is its stamp kept");

        assert!(app.apply_branch_status(vec![("w1".into(), None)]), "a failed check clears w1");
        assert!(app.branch_status.is_empty());
    }

    #[tokio::test]
    async fn a_pass_takes_every_urgent_row_and_at_most_four_background_ones() {
        let mut app = worktree_rows_app(10);
        app.select_workspace_row("w9");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);

        let now = Instant::now();
        app.dispatch_branch_status(now);
        let mut stamped: Vec<&str> = app.status_checked.keys().map(String::as_str).collect();
        stamped.sort();
        assert_eq!(stamped, ["w1", "w2", "w3", "w4", "w9"]);
        app.dispatch_branch_status(now);
        assert_eq!(app.status_checked.len(), 5, "a pass in flight blocks the next");

        let results = recv(&mut rx).await;
        let ids: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["w9", "w1", "w2", "w3", "w4"]);
        assert!(results.iter().all(|(_, s)| s.is_none()), "no status for a missing dir");
    }

    #[tokio::test]
    async fn back_to_back_passes_only_take_what_is_due() {
        let mut app = worktree_rows_app(3);
        app.select_workspace_row("w3");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);

        let now = Instant::now();
        app.dispatch_branch_status(now);
        let first = recv(&mut rx).await;
        assert_eq!(first.len(), 3, "every row starts unchecked");
        app.apply_branch_status(first);
        app.status_inflight = false;

        app.status_checked.remove("w2");
        app.dispatch_branch_status(now + Duration::from_secs(30));
        let ids: Vec<String> = recv(&mut rx).await.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["w3", "w2"]);
    }

    #[tokio::test]
    async fn an_explicit_refresh_survives_a_pass_in_flight() {
        let mut app = worktree_rows_app(1);
        app.select_workspace_row("w1");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);
        app.dispatch_branch_status(Instant::now());

        app.detach_selected_workspace();
        let results = recv(&mut rx).await;
        app.apply_branch_status(results);
        app.status_inflight = false;
        assert!(!app.status_checked.contains_key("w1"), "the landed pass doesn't re-stamp w1");

        app.dispatch_branch_status(Instant::now());
        assert!(app.status_inflight, "w1 is due at once");
        assert_eq!(recv(&mut rx).await[0].0, "w1");
    }

    #[tokio::test]
    async fn typing_into_a_pane_makes_its_workspace_due() {
        let mut app = worktree_rows_app(1);
        app.select_repo_row("r1");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);
        let now = Instant::now();
        app.status_checked.insert("w1".into(), now - Duration::from_secs(3));
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );

        app.dispatch_branch_status(now);
        assert!(!app.status_inflight, "an idle row checked 3s ago isn't due");

        app.embedded.get_mut("w1").unwrap().tabs[0].pane.send(b"x").unwrap();
        app.dispatch_branch_status(now);
        assert!(app.status_inflight, "typed into since the check: due");
        assert_eq!(recv(&mut rx).await[0].0, "w1");
    }

    #[tokio::test]
    async fn a_session_busy_during_a_pass_is_checked_after_it_goes_quiet() {
        let mut app = worktree_rows_app(1);
        app.select_repo_row("r1");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        // A pass checked w1 at t0 and is still running while the session works.
        let t0 = Instant::now();
        app.status_checked.insert("w1".into(), t0);
        app.status_inflight = true;
        app.pane_active_until.insert("a".into(), t0 + Duration::from_secs(1));
        app.tick(t0);
        assert!(app.waiting_response.contains("a"), "the session is busy");

        // The pass lands after the spinner is gone.
        app.status_inflight = false;
        app.tick(t0 + Duration::from_secs(3));
        assert!(app.waiting_response.is_empty(), "the session went quiet");
        assert!(app.status_inflight, "w1 was busy since its check: due");
        assert_eq!(recv(&mut rx).await[0].0, "w1");

        // Quiet since that check, it waits for its idle interval again.
        app.status_inflight = false;
        app.tick(t0 + Duration::from_secs(6));
        assert!(!app.status_inflight, "taken once");
    }

    #[test]
    fn a_finished_teardown_makes_its_workspace_due_again() {
        let mut app = worktree_rows_app(1);
        app.select_workspace_row("w1");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );

        app.close_active_session();
        // A pass checks w1 while its session is still dying, and runs on.
        app.dispatch_branch_status(Instant::now());
        assert!(app.status_checked.contains_key("w1"), "checked during the kill");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.teardowns.iter().all(|(_, h)| h.is_finished()) {
            assert!(Instant::now() < deadline, "the kill never finished");
            std::thread::sleep(Duration::from_millis(20));
        }
        app.tick(Instant::now());
        assert!(!app.status_checked.contains_key("w1"), "due again once the session is gone");
    }

    #[tokio::test]
    async fn branch_status_shows_in_detail_and_tree() {
        let mut app = test_app();
        // Give w1 an own worktree/branch so the status surfaces (test_app's
        // default workspace has no worktree_path). The branch value must be
        // DISTINCT from the workspace name ("ws-one" renders in the tree row,
        // so asserting on it would prove nothing about the detail pane).
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("billing-work".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.branch_status.insert(
            "w1".to_string(),
            kommand0_core::BranchStatus {
                branch: Some("billing-work".into()),
                ahead: 2,
                behind: 1,
                dirty: true,
                has_upstream: true,
            },
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);

        // Detail pane.
        assert!(text.contains("Branch:"), "detail shows a Branch line:\n{text}");
        assert!(text.contains("billing-work"), "detail shows the branch name");
        assert!(text.contains("↑2 ↓1"), "detail shows ahead/behind");
        assert!(text.contains("uncommitted changes"), "detail shows dirty state");
        // Tree row segment (compact, no spaces): " ↑2↓1*".
        assert!(text.contains("↑2↓1*"), "tree row shows the compact status segment:\n{text}");
    }

    #[tokio::test]
    async fn pr_status_shows_in_detail_and_tree() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.pr_status.insert(
            "w1".to_string(),
            kommand0_core::PrStatus {
                number: 42,
                state: kommand0_core::PrState::Open,
                checks: kommand0_core::PrChecks::Passing,
                review: kommand0_core::PrReview::Approved,
                url: "https://github.com/x/y/pull/42".into(),
            },
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);

        // Detail pane: the label line + the URL.
        assert!(
            text.contains("PR #42 · open · CI passing · approved"),
            "detail shows the PR status line:\n{text}"
        );
        assert!(text.contains("pull/42"), "detail shows the PR url:\n{text}");
        // Tree row: assert the passing glyph `✓`, which ONLY the tree row emits
        // (the detail label spells "passing") — so this proves the `#N <glyph>`
        // segment actually reached the row, not just the detail pane.
        assert!(text.contains('\u{2713}'), "tree row shows the passing glyph:\n{text}");
    }

    #[tokio::test]
    async fn c_opens_cleanup_modal_for_own_branch_and_noops_for_fallback() {
        // Own-branch workspace: `c` opens the confirmation modal.
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        press(&mut app, KeyCode::Char('c')).await;
        assert!(
            matches!(app.modal, modal::ModalState::ConfirmCleanup { .. }),
            "c opens the cleanup modal"
        );
        let text = render_to_string(&mut app, 80, 24);
        let rule = "Only if merged into the default branch.";
        assert!(text.contains(rule), "the whole rule fits at 80 cols:\n{text}");

        // Fallback workspace (no own branch): `c` is a no-op.
        let mut app = test_app(); // w1 has worktree_path: None
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        press(&mut app, KeyCode::Char('c')).await;
        assert!(!app.modal.is_active(), "no cleanup modal for a branchless workspace");
    }

    #[tokio::test]
    async fn cleanup_modal_hints_when_the_worktree_is_on_another_branch() {
        // The cached status saw the worktree on another branch: the modal says
        // the dir stays, in place of the dirty/unpushed warnings (they describe
        // that checkout, not the branch being deleted).
        async fn modal_text(worktree_on: &str) -> String {
            let mut app = test_app();
            app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
            app.workspaces[0].branch_name = Some("ws-one".into());
            app.expanded.insert("r1".to_string());
            app.rebuild_tree();
            app.select_workspace_row("w1");
            app.branch_status.insert(
                "w1".to_string(),
                kommand0_core::BranchStatus {
                    branch: Some(worktree_on.into()),
                    ahead: 0,
                    behind: 0,
                    dirty: true,
                    has_upstream: false,
                },
            );
            press(&mut app, KeyCode::Char('c')).await;
            render_to_string(&mut app, 80, 24)
        }
        let text = modal_text("elsewhere").await;
        assert!(text.contains("Worktree is on elsewhere"), "{text}");
        assert!(text.contains("Only branch ws-one"), "{text}");
        assert!(!text.contains("Uncommitted changes will block"), "{text}");
        assert!(text.contains(": clean up"), "the footer is still visible:\n{text}");
        // On its own branch there is nothing to hint: the dirty warning stands.
        let text = modal_text("ws-one").await;
        assert!(!text.contains("Worktree is on"), "{text}");
        assert!(text.contains("Uncommitted changes will block"), "{text}");
    }

    #[tokio::test]
    async fn cleanup_affordance_and_states_render() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");

        let draw = |app: &mut App| {
            let mut t = Terminal::new(TestBackend::new(100, 40)).unwrap();
            t.draw(|frame| render::ui(frame, app)).unwrap();
            buffer_text(&t)
        };

        assert!(draw(&mut app).contains("[Clean up]"), "idle offers the button");

        app.cleanup_inflight.insert("w1".to_string());
        let text = draw(&mut app);
        assert!(text.contains("Cleaning up"), "in-flight shows progress");
        assert!(!text.contains("[Clean up]"), "button hidden while in flight");
        app.cleanup_inflight.remove("w1");

        app.cleanup_result
            .insert("w1".to_string(), ("uncommitted changes".to_string(), true));
        let text = draw(&mut app);
        assert!(
            text.contains("Cleanup blocked:") && text.contains("uncommitted"),
            "shows the refusal reason:\n{text}"
        );
    }

    /// A failed-refresh note in core's exact format.
    const STALE_NOTE: &str = "origin/main not refreshed: couldn't fetch main from origin: fatal: \
         '/tmp/kommand0-test/gone' does not appear to be a git repository";

    #[tokio::test]
    async fn a_workspace_refusal_shows_its_note_on_a_line_of_its_own() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let refusal = "the branch isn't merged into origin/main; not cleaning up";
        app.cleanup_result.insert("w1".to_string(), (format!("{refusal}\n{STALE_NOTE}"), true));
        let text = render_to_string(&mut app, 80, 24);
        assert!(text.contains("Cleanup blocked: the branch"), "{text}");
        let note = text
            .lines()
            .find(|l| l.contains("origin/main not refreshed"))
            .unwrap_or_else(|| panic!("the note is visible at 80x24:\n{text}"));
        assert!(!note.contains("Cleanup blocked"), "the note has its own line: {note}");
        let th = app.theme;
        assert_eq!(fg_of(&mut app, 80, 24, "the branch isn't"), th.error, "the refusal");
        assert_eq!(fg_of(&mut app, 80, 24, "origin/main not refreshed"), th.dirty, "a warning");
    }

    /// The workspace pane with a long refusal under its `[Clean up]` button.
    fn app_with_a_long_refusal() -> App {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let refusal = "work.txt is flagged assume-unchanged, which hides its edits from git; \
                       clear it with `git update-index --no-assume-unchanged -- work.txt`, then \
                       commit or discard them";
        app.cleanup_result.insert("w1".to_string(), (refusal.to_string(), true));
        app
    }

    #[tokio::test]
    async fn a_spawn_error_shows_above_a_wrapped_refusal() {
        // First below the buttons, so the refusal can't push it off the pane.
        let mut app = app_with_a_long_refusal();
        app.embed_error = Some(("w1".to_string(), "Couldn't start claude: boom".to_string()));
        let text = render_to_string(&mut app, 80, 24);
        let row = |needle: &str| text.lines().position(|l| l.contains(needle));
        let (err, refusal) = (row("Couldn't start claude"), row("Cleanup blocked"));
        assert!(err.is_some() && err < refusal, "the spawn error shows, above it:\n{text}");
    }

    #[tokio::test]
    async fn a_button_the_pane_cannot_show_is_not_clickable() {
        let mut app = app_with_a_long_refusal();
        for rows in 8..=24u16 {
            render_to_string(&mut app, 100, rows);
            let pane = app.right_pane_area;
            let off = app
                .hit_regions
                .iter()
                .find(|r| r.area.x >= pane.x && r.area.y >= pane.bottom().saturating_sub(1));
            let off = off.map(|r| r.area);
            assert!(off.is_none(), "a hit region below the pane at 100x{rows}: {off:?}");
        }
    }

    #[tokio::test]
    async fn a_long_cleanup_refusal_wraps_below_the_buttons() {
        // What to do sits at the end of the refusal; below the last button the
        // pane wraps instead of clipping it, in the workspace and the repo pane.
        let mut app = app_with_a_long_refusal();
        let text = render_to_string(&mut app, 80, 24);
        for word in ["assume-unchanged,", "--no-assume-unchanged", "discard"] {
            assert!(text.contains(word), "{word:?} visible at 80x24:\n{text}");
        }
        app.select_repo_row("r1");
        let failed = "Cleanup failed: couldn't find the default branch to compare against (no \
                      origin/HEAD, origin/main, origin/master, main or master); if origin has \
                      one, `git fetch origin` and then `git remote set-head origin -a` set \
                      origin/HEAD";
        app.repo_cleanup_result.insert("r1".to_string(), (failed.to_string(), true));
        let text = render_to_string(&mut app, 80, 24);
        assert!(text.contains("set-head"), "the remedy is visible at 80x24:\n{text}");
        assert!(text.contains("[Clean up branches]"), "the button still renders:\n{text}");
    }

    /// One worker message, bounded: a hang must fail this test, not wedge the run.
    async fn recv<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("worker message within 10s")
            .expect("channel open")
    }

    fn delete_item(branch: &str) -> RepoCleanupItem {
        RepoCleanupItem::Delete { branch: branch.into(), tip: "t".into() }
    }

    fn skip_item(branch: &str, reason: &str) -> RepoCleanupItem {
        RepoCleanupItem::Skip { branch: branch.into(), reason: reason.into() }
    }

    /// A routed scan with `notes` and no base (so its plain deletes refuse).
    fn scan_of(items: Vec<RepoCleanupItem>, notes: &[&str]) -> RepoScan {
        let notes = notes.iter().map(|n| n.to_string()).collect();
        RepoScan { items, notes, base: kommand0_core::Base::default() }
    }

    /// Point w1 at the real repo as an own-branch workspace on `branch`.
    fn route_w1_to_real(app: &mut App, wt: &std::path::Path, branch: &str) {
        app.workspaces[0].repo_id = "real".into();
        app.workspaces[0].worktree_path = Some(wt.to_string_lossy().into_owned());
        app.workspaces[0].branch_name = Some(branch.into());
    }

    #[tokio::test]
    async fn c_on_repo_row_starts_a_scan_and_reports_over_the_channel() {
        let mut app = test_app();
        let tmp = tempfile::TempDir::new().unwrap();
        app.repos[0].path = tmp.path().join("missing").to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(tx);
        app.select_repo_row("r1");

        press(&mut app, KeyCode::Char('c')).await;
        assert_eq!(app.repo_cleanup_inflight.as_deref(), Some("r1"));
        assert!(
            !matches!(app.modal, modal::ModalState::ConfirmCleanup { .. }),
            "a repo row never opens the workspace modal"
        );

        let msg = recv(&mut rx).await;
        app.repo_cleanup_inflight = None;
        match msg {
            RepoCleanupMsg::Scanned(id, Err(e)) => {
                assert_eq!(id, "r1");
                assert_ne!(e, "the scan was interrupted", "the worker ran, not just the drop guard");
            }
            other => panic!("expected a failed scan of a missing repo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn scan_result_parks_the_plan_while_input_is_owned_elsewhere() {
        // (i) A modal owns the keyboard: the plan is parked and announced; the
        // next `c` on that repo row reviews it without rescanning.
        let mut app = test_app();
        app.modal = modal::ModalState::ConfirmCleanup {
            ws_id: "w1".into(),
            ws_name: "ws-one".into(),
            branch: "b".into(),
            dirty: false,
            unpushed: false,
            worktree_on: None,
        };
        app.on_repo_cleanup_scanned("r1".into(), Ok(scan_of(vec![delete_item("stale")], &[])));
        assert!(
            matches!(app.modal, modal::ModalState::ConfirmCleanup { .. }),
            "the open modal is not replaced"
        );
        assert!(matches!(&app.repo_cleanup_pending, Some((id, _)) if id == "r1"));
        assert!(app.repo_cleanup_result["r1"].0.starts_with("Press c to review"));

        press(&mut app, KeyCode::Char('n')).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(tx);
        app.select_repo_row("r1");
        press(&mut app, KeyCode::Char('c')).await;
        assert!(
            matches!(app.modal, modal::ModalState::ConfirmRepoCleanup { .. }),
            "c reviews the parked plan"
        );
        assert!(app.repo_cleanup_pending.is_none());
        assert!(app.repo_cleanup_inflight.is_none(), "no rescan");

        // (ii) Every other input owner parks the plan too.
        type Owner = fn(&mut App);
        let owners: [(&str, Owner); 6] = [
            ("embedded focus", |app| app.focus = Focus::Embedded),
            ("help", |app| app.show_help = true),
            ("diff", |app| app.show_diff = true),
            ("filter input", |app| app.filter_input = true),
            ("palette", |app| {
                let candidates = app.palette_candidates();
                app.palette = Some(palette::Palette::new(candidates));
            }),
            ("settings", |app| app.settings = Some(settings::SettingsState::default())),
        ];
        for (owner, own) in owners {
            let mut app = test_app();
            own(&mut app);
            app.on_repo_cleanup_scanned("r1".into(), Ok(scan_of(vec![delete_item("stale")], &[])));
            assert!(!app.modal.is_active(), "{owner}: parked, not opened over it");
            assert!(app.repo_cleanup_pending.is_some(), "{owner}: the plan is kept");
        }

        // (iii) `c` on another repo drops the parked plan, and its "press c to
        // review" line with it, then scans that repo.
        let mut app = test_app();
        let tmp = tempfile::TempDir::new().unwrap();
        app.repos[1].path = tmp.path().join("missing").to_string_lossy().into_owned();
        app.repo_cleanup_pending = Some(("r1".into(), scan_of(vec![delete_item("stale")], &[])));
        app.repo_cleanup_result.insert("r1".into(), ("Press c to review: 1 to delete".into(), false));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(tx);
        app.select_repo_row("r2");
        press(&mut app, KeyCode::Char('c')).await;
        assert!(app.repo_cleanup_pending.is_none());
        assert!(!app.repo_cleanup_result.contains_key("r1"), "the stale review hint is gone");
        assert_eq!(app.repo_cleanup_inflight.as_deref(), Some("r2"));
    }

    #[tokio::test]
    async fn repo_cleanup_scan_result_opens_the_modal_or_reports_idle() {
        let mut app = test_app();
        let idle = vec![skip_item("main", "default branch")];
        app.on_repo_cleanup_scanned("r1".into(), Ok(scan_of(idle, &[])));
        assert!(!app.modal.is_active(), "nothing actionable opens no modal");
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Nothing to clean up (1 skipped)"), "{text}");

        let mut app = test_app();
        app.on_repo_cleanup_scanned(
            "r1".into(),
            Ok(scan_of(
                vec![
                    delete_item("stale"),
                    RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: "ws-one".into() },
                    skip_item("wip", "not merged into main"),
                ],
                &[STALE_NOTE],
            )),
        );
        assert!(app.modal.is_active());
        let text = render_to_string(&mut app, 100, 30);
        for needle in [
            " Clean Up Repo alpha ",
            "1 to delete, 1 via workspace cleanup, 1 skipped",
            "stale",
            "workspace ws-one",
            "skip: not merged into main",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }
        assert_eq!(text.matches("origin/main not refreshed").count(), 1, "the note, once:\n{text}");
        press(&mut app, KeyCode::Char('n')).await;
        assert!(!app.modal.is_active(), "n closes the preview");
    }

    #[tokio::test]
    async fn repo_cleanup_reports_a_stale_base_once() {
        // Two lines, the first short enough that the second, glued onto it,
        // would still show on the same row.
        let notes = ["origin/main not refreshed: timed out", "squash merges not detected"];
        let unmerged = || skip_item("wip", "not merged into origin/main");
        // Each note line sits on a detail-pane row of its own.
        let marks = ["Nothing to clean up", "Press c to review", "not refreshed", "squash merges"];
        let note_rows = |text: &str, size: &str| {
            for line in ["not refreshed", "squash merges"] {
                let row = text
                    .lines()
                    .find(|l| l.contains(line))
                    .unwrap_or_else(|| panic!("{line:?} is visible at {size}:\n{text}"));
                let shared = marks.iter().find(|m| **m != line && row.contains(**m));
                assert_eq!(shared, None, "{line:?} has a row of its own at {size}: {row}");
            }
        };
        for (cols, rows) in [(80u16, 24u16), (100, 30)] {
            let size = format!("{cols}x{rows}");
            // Nothing actionable: the idle line, and the note under it.
            let mut app = test_app();
            app.on_repo_cleanup_scanned("r1".into(), Ok(scan_of(vec![unmerged()], &notes)));
            assert!(!app.repo_cleanup_result["r1"].1, "notes don't make the outcome an error");
            let text = render_to_string(&mut app, cols, rows);
            assert!(text.contains("Nothing to clean up (1 skipped)"), "{size}:\n{text}");
            note_rows(&text, &size);
            let th = app.theme;
            assert_eq!(fg_of(&mut app, cols, rows, "Nothing to clean up"), th.text, "{size}");
            assert_eq!(fg_of(&mut app, cols, rows, "not refreshed"), th.dirty, "{size}");

            // Parked while help owned the keyboard, shown once it closes.
            let mut app = test_app();
            app.show_help = true;
            let plan = vec![delete_item("stale"), unmerged()];
            app.on_repo_cleanup_scanned("r1".into(), Ok(scan_of(plan, &notes)));
            app.show_help = false;
            let (line, is_error) = &app.repo_cleanup_result["r1"];
            assert!(line.starts_with("Press c to review") && !*is_error, "{line}");
            let text = render_to_string(&mut app, cols, rows);
            assert!(text.contains("Press c to review"), "{size}:\n{text}");
            note_rows(&text, &size);

            // `c` reviews it: every note under the summary, rows plain.
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.repo_cleanup_tx = Some(tx);
            app.select_repo_row("r1");
            press(&mut app, KeyCode::Char('c')).await;
            let text = render_to_string(&mut app, cols, rows);
            let lines: Vec<&str> = text.lines().collect();
            let summary = lines
                .iter()
                .position(|l| l.contains("1 to delete, 0 via workspace cleanup, 1 skipped"))
                .unwrap_or_else(|| panic!("the preview opened at {size}:\n{text}"));
            assert!(
                lines[summary + 1].contains("origin/main not refreshed")
                    && lines[summary + 2].contains("squash merges not detected"),
                "both notes, in order, under the summary at {size}:\n{text}"
            );
            assert_eq!(fg_of(&mut app, cols, rows, "squash merges"), th.dirty, "{size}");
            let row = lines
                .iter()
                .find(|l| l.contains("skip: not merged into origin/main"))
                .unwrap_or_else(|| panic!("the skip row at {size}:\n{text}"));
            assert!(!row.contains("refreshed"), "the row doesn't repeat the note: {row}");
        }
    }

    #[tokio::test]
    async fn repo_cleanup_modal_rows_fit_at_80_100_and_40_cols() {
        let long_branch = format!("feature/{}", "x".repeat(33)); // 41 chars
        let cjk_branch = "\u{6f22}".repeat(20); // 20 chars, 40 cells
        let action = "workspace w1 [dirty] [unpushed] [live]";
        let open = || {
            let mut app = test_app();
            app.workspaces[0].name = "w1".into();
            app.branch_status.insert(
                "w1".into(),
                kommand0_core::BranchStatus { dirty: true, ahead: 1, ..Default::default() },
            );
            app.embedded.insert(
                "w1".to_string(),
                WorkspaceSessions {
                    tabs: vec![tab("s1", &["-c", "sleep 30"])],
                    active: 0,
                    last_active: None,
                },
            );
            app.open_repo_cleanup_modal(
                "r1".into(),
                scan_of(
                    vec![
                        delete_item("stale"),
                        RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: long_branch.clone() },
                        skip_item("wip", "not merged into main"),
                        RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: cjk_branch.clone() },
                    ],
                    &[],
                ),
            );
            app
        };

        for (cols, rows) in [(100u16, 30u16), (80, 24)] {
            let mut app = open();
            let text = render_to_string(&mut app, cols, rows);
            // The modal geometry: 80% wide, border + 1 col of padding on each side.
            let width = cols as usize * 80 / 100;
            let inner_x = (cols as usize - width) / 2 + 2;
            let inner_w = width - 4;
            let branch_w = inner_w.saturating_sub(1 + action.len()).clamp(10, 30);
            let line = text
                .lines()
                .find(|l| l.contains(action))
                .unwrap_or_else(|| panic!("full action visible at {cols} cols:\n{text}"));
            let cell: String = line.chars().skip(inner_x).take(branch_w).collect();
            assert!(cell.ends_with('…'), "branch truncated with an ellipsis at {cols} cols: {cell:?}");
            assert_eq!(
                line.chars().nth(inner_x + branch_w),
                Some(' '),
                "the branch cell is exactly {branch_w} cells at {cols} cols:\n{line}"
            );
            let after: String = line.chars().skip(inner_x + branch_w + 1).collect();
            assert!(after.starts_with(action), "the action follows the branch cell:\n{line}");
            // A wide branch is padded by display width (one cell per char in
            // the buffer text), so the action is not pushed off the row.
            let cjk = text
                .lines()
                .find(|l| l.contains('\u{6f22}'))
                .unwrap_or_else(|| panic!("CJK row visible at {cols} cols:\n{text}"));
            let action_at = cjk.find(action).expect("the action survives a wide branch");
            assert_eq!(
                cjk[..action_at].chars().count(),
                inner_x + branch_w + 1,
                "the CJK branch cell is exactly {branch_w} cells at {cols} cols:\n{cjk}"
            );
        }

        let mut app = open();
        let text = render_to_string(&mut app, 40, 12);
        assert!(text.contains("cancel"), "does not panic on a tiny terminal:\n{text}");
    }

    #[tokio::test]
    async fn repo_cleanup_modal_caps_rows_with_an_exact_more_marker() {
        let mut app = test_app();
        let mut items = vec![delete_item("stale")];
        items.extend((0..40).map(|i| skip_item(&format!("skip-{i:02}"), "not merged into main")));
        app.open_repo_cleanup_modal("r1".into(), scan_of(items, &[]));

        // 41 rows + 5 = 46 > 22 (24 - 2): height 22, interior 20, rows area 17,
        // so 16 rows show and the marker takes the last line.
        let text = render_to_string(&mut app, 100, 24);
        assert!(text.contains("skip-14"), "{text}");
        assert!(!text.contains("skip-15"), "{text}");
        assert!(text.contains("+25 more: kmd repo cleanup alpha --dry-run lists all"), "{text}");

        // A second note takes a row from the list, and the marker stays exact.
        let mut items = vec![delete_item("stale")];
        items.extend((0..40).map(|i| skip_item(&format!("skip-{i:02}"), "not merged into main")));
        app.open_repo_cleanup_modal("r1".into(), scan_of(items, &["one", "two"]));
        let text = render_to_string(&mut app, 100, 24);
        assert!(text.contains("skip-13") && !text.contains("skip-14"), "{text}");
        assert!(text.contains("+26 more: kmd repo cleanup alpha --dry-run lists all"), "{text}");
    }

    #[tokio::test]
    async fn y_after_the_default_branch_was_rewound_deletes_no_plain_branch() {
        let mut app = test_app();
        let repo = add_real_repo(&mut app, "stale");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // The scan pins a commit main then loses.
        git(&["commit", "--allow-empty", "-m", "pinned"]);
        let path = repo.path().to_string_lossy().into_owned();
        let base = kommand0_core::scan_merged_branches(&path, &[]).unwrap().base;
        git(&["reset", "--hard", "HEAD~1"]);
        let tip = git(&["rev-parse", "refs/heads/stale"]);
        let (repo_tx, mut repo_rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(repo_tx);
        let items = vec![RepoCleanupItem::Delete { branch: "stale".into(), tip }];
        app.open_repo_cleanup_modal("real".into(), RepoScan { items, notes: vec![], base });

        press(&mut app, KeyCode::Char('y')).await;
        let msg = recv(&mut repo_rx).await;
        app.repo_cleanup_inflight = None;
        let RepoCleanupMsg::Scanned(id, Err(e)) = msg else { panic!("the refusal, not {msg:?}") };
        assert!(e.starts_with("scan again: main was rewound"), "{e}");
        app.on_repo_cleanup_scanned(id, Err(e));
        let (line, is_error) = &app.repo_cleanup_result["real"];
        assert!(line.starts_with("Cleanup failed: scan again:") && *is_error, "{line}");
        git(&["rev-parse", "--verify", "refs/heads/stale"]);
    }

    #[tokio::test]
    async fn y_in_repo_cleanup_modal_routes_workspaces_and_spawns_the_delete() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "release");
        let wt = tempfile::TempDir::new().unwrap();
        route_w1_to_real(&mut app, &wt.path().join("wt"), "main");
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);
        let (repo_tx, mut repo_rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(repo_tx);
        // A real base, so the delete gets as far as the stale tip.
        let path = app.repos.iter().find(|r| r.id == "real").unwrap().path.clone();
        let base = kommand0_core::scan_merged_branches(&path, &[]).unwrap().base;
        let items = vec![
            RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: "main".into() },
            RepoCleanupItem::Delete {
                branch: "stale".into(),
                tip: "0000000000000000000000000000000000000000".into(),
            },
        ];
        app.open_repo_cleanup_modal("real".into(), RepoScan { items, notes: vec![], base });

        press(&mut app, KeyCode::Char('y')).await;

        assert!(app.cleanup_inflight.contains("w1"), "the workspace row is routed");
        let (ws_id, result) = recv(&mut cleanup_rx).await;
        assert_eq!(ws_id, "w1");
        assert!(
            result.unwrap_err().contains("default branch"),
            "the workspace gate fires before the merged check"
        );

        assert_eq!(app.repo_cleanup_inflight.as_deref(), Some("real"));
        let msg = recv(&mut repo_rx).await;
        app.repo_cleanup_inflight = None;
        match msg {
            RepoCleanupMsg::Deleted(id, results, skipped) => {
                assert_eq!(id, "real");
                let moved = Err("moved since it was checked".to_string());
                assert_eq!(results, vec![("stale".to_string(), moved)]);
                assert_eq!(skipped, 0, "the row still tracked its branch");
                app.on_repo_cleanup_deleted(id, results, skipped);
            }
            other => panic!("expected the delete results, got {other:?}"),
        }
        assert_eq!(
            app.repo_cleanup_result["real"],
            ("Deleted 0 of 1 branches; failed: stale (moved since it was checked)".to_string(), true)
        );
        app.on_repo_cleanup_deleted("real".into(), vec![("a".into(), Ok(())), ("b".into(), Ok(()))], 0);
        assert_eq!(app.repo_cleanup_result["real"], ("Deleted 2 branches".to_string(), false));
        // A skipped row is appended and makes the line an error on its own.
        app.on_repo_cleanup_deleted("real".into(), vec![("a".into(), Ok(()))], 1);
        assert_eq!(
            app.repo_cleanup_result["real"],
            ("Deleted 1 branch; 1 skipped: scan again".to_string(), true)
        );
    }

    #[tokio::test]
    async fn y_skips_a_routed_workspace_whose_branch_moved_since_the_scan() {
        // A follow re-pointed the row after the plan was made: confirming the
        // old preview must not clean up a branch it never showed.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "release");
        let wt = tempfile::TempDir::new().unwrap();
        route_w1_to_real(&mut app, &wt.path().join("wt"), "main");
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);
        let (repo_tx, mut repo_rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(repo_tx);
        let path = app.repos.iter().find(|r| r.id == "real").unwrap().path.clone();
        let base = kommand0_core::scan_merged_branches(&path, &[]).unwrap().base;
        let items = vec![
            RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: "feat".into() },
            RepoCleanupItem::Delete {
                branch: "stale".into(),
                tip: "0000000000000000000000000000000000000000".into(),
            },
        ];
        app.open_repo_cleanup_modal(
            "real".into(),
            RepoScan { items, notes: vec![], base: base.clone() },
        );

        press(&mut app, KeyCode::Char('y')).await;

        assert!(!app.cleanup_inflight.contains("w1"), "the stale row is not routed");
        assert!(cleanup_rx.try_recv().is_err(), "no workspace cleanup was spawned");
        assert_eq!(app.repo_cleanup_inflight.as_deref(), Some("real"), "the plain delete still runs");
        // Reported right away, next to the spinner.
        assert_eq!(app.repo_cleanup_result["real"], ("1 skipped: scan again".to_string(), true));
        let msg = recv(&mut repo_rx).await;
        app.repo_cleanup_inflight = None; // the event loop's job, not the handler's
        let RepoCleanupMsg::Deleted(id, results, skipped) = msg else {
            panic!("expected the delete results, got {msg:?}");
        };
        assert_eq!(skipped, 1);
        app.on_repo_cleanup_deleted(id, results, skipped);
        let (line, is_error) = &app.repo_cleanup_result["real"];
        assert!(line.ends_with("; 1 skipped: scan again") && *is_error, "{line}");

        // With nothing to delete the skipped line stands alone and no delete runs.
        app.open_repo_cleanup_modal(
            "real".into(),
            RepoScan {
                items: vec![RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: "feat".into() }],
                notes: vec![],
                base,
            },
        );
        press(&mut app, KeyCode::Char('y')).await;
        assert_eq!(app.repo_cleanup_result["real"], ("1 skipped: scan again".to_string(), true));
        assert!(app.repo_cleanup_inflight.is_none(), "no delete phase");
        assert!(repo_rx.try_recv().is_err(), "no worker spawned");
    }

    #[tokio::test]
    async fn a_followed_cleanup_repoints_the_row_instead_of_dropping_it() {
        // The worktree was switched to another branch: core deletes only the
        // merged branch, and the row tracks the one checked out there.
        let mut app = test_app();
        let repo = add_real_repo(&mut app, "feat");
        let tmp = tempfile::TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(repo.path(), &["worktree", "add", wt.to_str().unwrap(), "feat"]);
        std::fs::write(wt.join("work.txt"), "work").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-m", "work"]);
        git(repo.path(), &["merge", "--squash", "--ff", "feat"]);
        git(repo.path(), &["commit", "-m", "squash feat"]);
        git(&wt, &["switch", "-c", "elsewhere"]);
        route_w1_to_real(&mut app, &wt, "feat");
        app.state.workspaces = app.workspaces.clone(); // the arm edits `state`
        app.expanded.insert("real".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);

        app.start_cleanup("w1");
        let (ws_id, result) = recv(&mut cleanup_rx).await;
        assert_eq!(result, Ok(Cleaned::Followed { branch: "elsewhere".to_string() }));
        app.pr_status.insert(
            "w1".to_string(),
            kommand0_core::PrStatus {
                number: 42,
                state: kommand0_core::PrState::Open,
                checks: kommand0_core::PrChecks::Passing,
                review: kommand0_core::PrReview::Approved,
                url: "https://github.com/x/y/pull/42".into(),
            },
        );
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 1), dragging: false });
        app.pr_status_inflight = true; // a refresh that may still land feat's PR
        app.on_cleanup_done(ws_id, result);

        assert!(!app.pr_status.contains_key("w1"), "the old branch's PR is dropped");
        assert!(app.pane_selection.is_none(), "no stale highlight");
        assert!(app.pr_status_rerun, "the in-flight refresh is followed by another");
        assert_eq!(app.workspaces.len(), 1, "the row survives");
        assert_eq!(app.workspaces[0].branch_name.as_deref(), Some("elsewhere"));
        assert_eq!(
            app.state_baseline.workspaces[0].branch_name.as_deref(),
            Some("elsewhere"),
            "persisted: the baseline moves only after a successful save"
        );
        assert!(wt.exists(), "the dir is kept");
        let feat = std::process::Command::new("git")
            .args(["-C", repo.path().to_str().unwrap(), "rev-parse", "--verify", "refs/heads/feat"])
            .output()
            .unwrap();
        assert!(!feat.status.success(), "the merged branch is deleted");
        let text = render_to_string(&mut app, 100, 40);
        assert!(text.contains("Cleaned up: ") && text.contains("now tracks"), "{text}");
        assert!(!text.contains("Cleanup blocked"), "{text}");
        let th = app.theme;
        assert_eq!(fg_of(&mut app, 100, 40, "Cleaned up:"), th.text, "not an error");
    }

    #[tokio::test]
    async fn a_cleanup_kills_its_panes_off_the_loop() {
        let (mut app, repo, _tmp, wt) = app_with_a_real_worktree();
        std::fs::write(wt.join("work.txt"), "work").unwrap();
        git_ok(&wt, &["add", "."]);
        git_ok(&wt, &["commit", "-m", "work"]);
        git_ok(repo.path(), &["merge", "--squash", "--ff", "feat"]);
        git_ok(repo.path(), &["commit", "-m", "squash feat"]);
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);
        // Until it dies the child keeps recreating a dir under its cwd, so a
        // removal that ran first would be undone.
        let script = "trap '' HUP; echo UP $$ OK; while :; do mkdir -p \"$PWD/x\"; sleep 0.02; done";
        let t = tab_in("a", &wt, &["-c", script]);
        let pid = pane::tests::wait_for_pid(&t.pane);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![t], active: 0, last_active: None },
        );

        app.start_cleanup("w1");
        let left = !app.embedded.contains_key("w1");
        let queued = queued_teardowns(&app);
        let alive_after_start = alive(pid);
        let (ws_id, result) = recv(&mut cleanup_rx).await;
        app.join_teardowns();
        let removed = !wt.exists();
        let died = pane::tests::wait_for_death(pid, Duration::from_secs(5));
        if !died {
            pane::tests::kill_leftovers(pid);
        }

        assert!(left, "the tab left at once");
        assert_eq!(queued, [vec!["w1".to_string()]], "its kill runs in the background");
        assert!(alive_after_start, "the cleanup started before the process died");
        assert_eq!((ws_id.as_str(), result), ("w1", Ok(Cleaned::Removed)));
        assert!(removed, "nothing recreated the worktree after its removal");
        assert!(died, "the join waited for the kill");
    }

    #[test]
    fn the_follow_up_runs_once_the_workspaces_panes_are_dead() {
        // A real cleanup's git checks outlast the kill's grace, which hides a
        // wrong order; this follow-up looks at once. The panes are its own, or
        // an earlier teardown's (a detach, then a cleanup with no tabs left).
        for earlier in [false, true] {
            let mut app = test_app();
            let t = tab("a", &["-c", HUP_IGNORING]);
            let pid = pane::tests::wait_for_pid(&t.pane);
            let mut tabs = vec![t];
            if earlier {
                app.spawn_teardown(vec!["w1".to_string()], std::mem::take(&mut tabs), None);
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let follow_up = move || {
                let _ = tx.send(alive(pid));
            };
            app.spawn_teardown(vec!["w1".to_string()], tabs, Some(Box::new(follow_up)));
            let seen_alive = rx.recv_timeout(Duration::from_secs(5));
            app.join_teardowns();
            if seen_alive != Ok(false) {
                pane::tests::kill_leftovers(pid);
            }
            assert_eq!(seen_alive, Ok(false), "earlier teardown: {earlier}");
        }
    }

    #[test]
    fn a_teardown_waits_for_the_kills_an_earlier_one_joined() {
        // A repo delete kills w1's and w2's panes; a w2 teardown joins that
        // kill, and a w1 follow-up after it must still wait for it.
        let mut app = test_app();
        let t = tab("a", &["-c", HUP_IGNORING]);
        let pid = pane::tests::wait_for_pid(&t.pane);
        app.spawn_teardown(vec!["w1".to_string(), "w2".to_string()], vec![t], None);
        app.spawn_teardown(vec!["w2".to_string()], Vec::new(), Some(Box::new(|| {})));
        let (tx, rx) = std::sync::mpsc::channel();
        let follow_up = move || {
            let _ = tx.send(alive(pid));
        };
        app.spawn_teardown(vec!["w1".to_string()], Vec::new(), Some(Box::new(follow_up)));
        let seen_alive = rx.recv_timeout(Duration::from_secs(5));
        app.join_teardowns();
        // A reaped pid may be reused: kill only one not seen dead.
        if seen_alive != Ok(false) {
            pane::tests::kill_leftovers(pid);
        }
        assert_eq!(seen_alive, Ok(false), "w1's pane was dead first");
    }

    #[tokio::test]
    async fn a_removed_cleanup_drops_the_row_and_its_leftovers() {
        let mut app = test_app();
        // Under a TempDir: the arm clears the absent path's empty parent,
        // which for `/tmp/alpha/gone` is the developer's `/tmp/alpha`.
        let tmp = tempfile::TempDir::new().unwrap();
        let parent = tmp.path().join("worktrees").join("r1");
        std::fs::create_dir_all(&parent).unwrap();
        app.workspaces[0].worktree_path =
            Some(parent.join("gone").to_string_lossy().into_owned());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.state.workspaces = app.workspaces.clone();
        app.cleanup_result.insert("w1".to_string(), ("stale refusal".to_string(), true));
        app.expanded_icon_rows.insert("w1".to_string());
        // Selected, so the highlight on its pane goes with the row.
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 1), dragging: false });
        // In flight, as when the worker's message lands: the arm must clear it
        // before the delete, whose guard refuses a row with a cleanup running.
        app.cleanup_inflight.insert("w1".into());

        app.on_cleanup_done("w1".into(), Ok(Cleaned::Removed));

        assert!(!app.cleanup_inflight.contains("w1"), "no longer in flight");
        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "the row is gone");
        assert!(app.state.workspaces.iter().all(|w| w.id != "w1"), "from the state too");
        assert!(!app.cleanup_result.contains_key("w1"), "its outcome line is gone");
        assert!(!app.expanded_icon_rows.contains("w1"), "its icon-row entry is gone");
        assert!(app.pane_selection.is_none(), "no stale highlight");
        assert!(
            app.state_baseline.workspaces.iter().all(|w| w.id != "w1"),
            "persisted with a merge-save: the baseline moves only after a successful save"
        );
        assert!(!parent.exists(), "the emptied worktrees/<repo-id>/ is gone");
    }

    #[test]
    fn deleting_a_workspace_created_this_session_drops_it_from_disk() {
        // A baseline without the new row would make a later merge-save read
        // it as a concurrent add and keep it.
        let mut app = test_app();
        app.create = Some(creating("r1"));

        app.finish_create(Ok((mk_ws("w9", "ws-nine", "r1", None), None)));
        assert!(
            app.state_baseline.workspaces.iter().any(|w| w.id == "w9"),
            "the baseline tracks the saved row"
        );

        // The merge the delete's save performs: disk holds what the create
        // plain-saved, against the baseline as it stands at delete time.
        let disk = app.state.clone();
        let baseline = app.state_baseline.clone();
        app.delete_workspace("w9");
        let merged = app.state.merged_over(&baseline, disk);
        assert!(
            merged.workspaces.iter().all(|w| w.id != "w9"),
            "the merge-save drops the row from disk"
        );
    }

    #[tokio::test]
    async fn deleting_a_repo_added_this_session_drops_it_from_disk() {
        let mut app = test_app();
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        app.modal = modal::ModalState::AddRepo {
            input: path.clone(),
            cursor: path.len(),
            error: None,
            completions: Vec::new(),
            completion_index: None,
        };
        press(&mut app, KeyCode::Enter).await;

        let id = app
            .state
            .repos
            .iter()
            .find(|r| r.id != "r1" && r.id != "r2")
            .expect("repo was added")
            .id
            .clone();
        assert!(
            app.state_baseline.repos.iter().any(|r| r.id == id),
            "the baseline tracks the plain-saved repo"
        );

        let disk = app.state.clone();
        let baseline = app.state_baseline.clone();
        app.delete_repo(&id);
        let merged = app.state.merged_over(&baseline, disk);
        assert!(
            merged.repos.iter().all(|r| r.id != id),
            "the merge-save drops the repo from disk"
        );
    }

    #[test]
    fn repo_delete_targets_the_id_not_a_same_named_repo() {
        let mut app = test_app();
        // beta is NAMED alpha's id: a name-first lookup would delete beta.
        app.repos[1].name = "r1".into();
        app.state.repos[1].name = "r1".into();

        app.delete_repo("r1");

        assert!(app.repos.iter().all(|r| r.id != "r1"), "the repo with id r1 is gone");
        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "and its row with it");
        assert!(app.repos.iter().any(|r| r.id == "r2"), "the repo NAMED r1 survives");
        assert!(
            app.state_baseline.repos.iter().all(|r| r.id != "r1"),
            "persisted with a merge-save"
        );
    }

    #[test]
    fn repo_delete_clears_its_cleanup_leftovers() {
        let mut app = test_app();
        app.repo_cleanup_result.insert("r1".into(), ("Cleanup failed: x".into(), true));
        app.repo_cleanup_pending = Some(("r1".into(), scan_of(vec![delete_item("stale")], &[])));

        app.delete_repo("r1");

        assert!(!app.repo_cleanup_result.contains_key("r1"), "its outcome line is gone");
        assert!(app.repo_cleanup_pending.is_none(), "its parked scan is gone");
    }

    #[tokio::test]
    async fn delete_is_ignored_while_the_rows_cleanup_runs() {
        let mut app = test_app();
        // Under a TempDir, like the Removed test: the accept side's delete
        // runs `remove_worktree` on the path.
        let wt = tempfile::TempDir::new().unwrap();
        app.workspaces[0].worktree_path =
            Some(wt.path().join("wt").to_string_lossy().into_owned());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.workspaces.push(mk_ws("w2", "ws-two", "r1", None)); // a fallback row
        app.state.workspaces = app.workspaces.clone();
        app.state.sessions.push(kommand0_core::Session {
            id: "s1".into(),
            workspace_id: "w1".into(),
            claude_session_id: None,
            pid: None,
            status: SessionStatus::Running,
            created_at: 0,
            ended_at: None,
            log_file: String::new(),
        });
        // No PTY: pins that the delete drops the pane entry.
        app.embedded.insert("w1".into(), WorkspaceSessions::default());
        // The baseline holds both rows, so the baseline checks below bite.
        app.state_baseline = app.state.clone();
        app.expanded.insert("r1".into());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        assert!(matches!(app.tree_items[app.selected_index], TreeNode::Workspace { .. }));
        app.cleanup_inflight.insert("w1".into());

        // Refused while the cleanup owns the row: `d` opens nothing, `D` and a
        // confirmed modal change nothing (the handler clears the modal before
        // dispatch either way, so the modal is not the signal there).
        press(&mut app, KeyCode::Char('d')).await;
        assert!(matches!(app.modal, modal::ModalState::None), "d opens no modal");
        press(&mut app, KeyCode::Char('D')).await;
        assert_eq!(app.workspaces.len(), 2, "D is ignored");
        assert!(app.embedded.contains_key("w1"), "the pane entry survives");
        app.modal = modal::ModalState::ConfirmDelete {
            target: modal::DeleteTarget::Workspace {
                id: "w1".into(),
                name: "ws-one".into(),
                repo: "alpha".into(),
            },
        };
        press(&mut app, KeyCode::Char('y')).await;
        assert_eq!(app.workspaces.len(), 2, "a confirmed delete is ignored");
        assert_eq!(app.state.sessions[0].status, SessionStatus::Running, "session untouched");

        // Per row: a sibling with no cleanup in flight still deletes.
        app.select_workspace_row("w2");
        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.workspaces.iter().all(|w| w.id != "w2"), "w2 is gone");
        assert!(app.workspaces.iter().any(|w| w.id == "w1"), "w1 stays");
        assert!(app.state_baseline.workspaces.iter().all(|w| w.id != "w2"), "w2's delete saved");
        assert!(app.state_baseline.workspaces.iter().any(|w| w.id == "w1"), "w1 still persisted");

        // Once the cleanup is done the same keys delete. `D` is the same path
        // as the [Delete] button, whose arm is event-loop only.
        app.cleanup_inflight.remove("w1");
        app.select_workspace_row("w1");
        press(&mut app, KeyCode::Char('d')).await;
        assert!(matches!(
            &app.modal,
            modal::ModalState::ConfirmDelete {
                target: modal::DeleteTarget::Workspace { id, .. }
            } if id == "w1"
        ));
        press(&mut app, KeyCode::Char('y')).await;
        assert!(app.workspaces.is_empty());
        assert!(app.state.workspaces.is_empty());
        assert!(!app.embedded.contains_key("w1"), "the pane entry is dropped");
        assert!(
            app.state_baseline.workspaces.iter().all(|w| w.id != "w1"),
            "persisted with one merge-save"
        );
        let s1 = &app.state.sessions[0];
        assert_eq!(s1.status, SessionStatus::Stopped, "its legacy session is stopped");
        assert_eq!(app.repos.len(), 2, "nothing deleted the repo");
    }

    #[tokio::test]
    async fn repo_delete_is_ignored_while_a_row_is_busy() {
        for deleting in [false, true] {
            let busy = if deleting { "delete" } else { "cleanup" };
            let mark = |app: &mut App, on: bool| {
                let set =
                    if deleting { &mut app.delete_inflight } else { &mut app.cleanup_inflight };
                if on {
                    set.insert("w1".to_string());
                } else {
                    set.remove("w1");
                }
            };
            let mut app = test_app();
            mark(&mut app, true);
            app.select_repo_row("r1");

            // Refused while a row's cleanup or delete owns its worktree: `d`
            // opens nothing, `D` and a confirmed modal change nothing.
            press(&mut app, KeyCode::Char('d')).await;
            assert!(matches!(app.modal, modal::ModalState::None), "{busy}: d opens no modal");
            press(&mut app, KeyCode::Char('D')).await;
            assert_eq!(app.repos.len(), 2, "{busy}: D is ignored");
            assert_eq!(app.workspaces.len(), 1);
            app.modal = modal::ModalState::ConfirmDelete {
                target: modal::DeleteTarget::Repo {
                    id: "r1".into(),
                    name: "alpha".into(),
                    workspace_count: 1,
                },
            };
            press(&mut app, KeyCode::Char('y')).await;
            assert_eq!(app.repos.len(), 2, "{busy}: a confirmed delete is ignored");
            assert!(app.workspaces.iter().any(|w| w.id == "w1"));

            // Per repo: another repo still deletes.
            app.select_repo_row("r2");
            press(&mut app, KeyCode::Char('D')).await;
            assert!(app.repos.iter().all(|r| r.id != "r2"), "{busy}: r2 is gone");
            assert!(app.repos.iter().any(|r| r.id == "r1"), "{busy}: r1 stays");
            assert!(app.workspaces.iter().any(|w| w.id == "w1"), "{busy}: w1 stays");

            // The repo's own branch-delete phase owns its branches: refused too.
            mark(&mut app, false);
            app.repo_cleanup_inflight = Some("r1".into());
            app.select_repo_row("r1");
            press(&mut app, KeyCode::Char('D')).await;
            assert_eq!(app.repos.len(), 1, "{busy}: D is ignored while the branch delete runs");
            app.repo_cleanup_inflight = None;

            // And a delete of the repo already running.
            app.delete_inflight.insert("r1".into());
            press(&mut app, KeyCode::Char('D')).await;
            assert_eq!(app.repos.len(), 1, "{busy}: D is ignored while the repo's delete runs");
            app.delete_inflight.remove("r1");

            // Once the cleanups are done the same keys delete.
            app.select_repo_row("r1");
            press(&mut app, KeyCode::Char('d')).await;
            assert!(matches!(
                &app.modal,
                modal::ModalState::ConfirmDelete {
                    target: modal::DeleteTarget::Repo { id, workspace_count: 1, .. }
                } if id == "r1"
            ));
            press(&mut app, KeyCode::Char('y')).await;
            assert!(app.repos.is_empty());
            assert!(app.workspaces.is_empty());
        }
    }

    /// Run git in `dir`, failing the test on an error.
    fn git_ok(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// w1 on a real worktree (`feat`) of the real repo, selected, in the
    /// state and its baseline. Returns the app, the repo and worktree-parent
    /// guards, and the worktree.
    fn app_with_a_real_worktree(
    ) -> (App, tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let mut app = test_app();
        let repo = add_real_repo(&mut app, "feat");
        let tmp = tempfile::TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        git_ok(repo.path(), &["worktree", "add", wt.to_str().unwrap(), "feat"]);
        route_w1_to_real(&mut app, &wt, "feat");
        app.state.workspaces = app.workspaces.clone();
        app.state_baseline = app.state.clone();
        app.expanded.insert("real".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        (app, repo, tmp, wt)
    }

    /// Keeps recreating a dir under its cwd until it dies, and appends to
    /// `mark` whenever it finds that cwd gone (it outlived a removal).
    fn cwd_keeper(mark: &std::path::Path) -> String {
        format!(
            "trap '' HUP; echo UP $$ OK; while :; do [ -d \"$PWD\" ] || echo gone >> '{}'; \
             mkdir -p \"$PWD/x\"; sleep 0.02; done",
            mark.display()
        )
    }

    #[tokio::test]
    async fn a_delete_keeps_the_row_until_its_worktree_is_gone() {
        let (mut app, _repo, _tmp, wt) = app_with_a_real_worktree();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);

        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.workspaces.iter().any(|w| w.id == "w1"), "still listed");
        assert!(app.state.workspaces.iter().any(|w| w.id == "w1"), "still in state");
        assert!(app.delete_inflight.contains("w1"), "in flight");

        let (target, outcome) = recv(&mut rx).await;
        assert_eq!(outcome, DeleteOutcome::Done);
        assert!(!wt.exists(), "the worktree is gone");
        app.on_delete_done(target, outcome);
        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "the row is gone");
        assert!(app.state.workspaces.iter().all(|w| w.id != "w1"), "from the state too");
        assert!(
            app.state_baseline.workspaces.iter().all(|w| w.id != "w1"),
            "persisted: the baseline moves only after a successful save"
        );
        assert!(app.profile_notice.is_none(), "a clean delete needs no notice");
    }

    #[tokio::test]
    async fn a_late_delete_report_keeps_the_cursor_and_focus() {
        // A cursor kept by index would slide off w2 when the deleted rows go:
        // w2 sits under w1 and above beta's row, or above w3 in beta when all
        // of alpha goes.
        let cases = [
            (Deleted::Workspace("w1".into()), vec![mk_ws("w2", "ws-two", "r1", None)]),
            (
                Deleted::Repo("r1".into()),
                vec![mk_ws("w2", "aa-two", "r2", None), mk_ws("w3", "zz-three", "r2", None)],
            ),
        ];
        for (target, rows) in cases {
            let mut app = test_app();
            app.workspaces.extend(rows);
            app.state.workspaces = app.workspaces.clone();
            app.expanded.extend(["r1".to_string(), "r2".to_string()]);
            app.rebuild_tree();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            app.delete_tx = Some(tx);

            match &target {
                Deleted::Workspace(id) => app.delete_workspace(id), // the row's ✕
                Deleted::Repo(id) => app.delete_repo(id),
            }
            app.select_workspace_row("w2");
            app.embedded.insert(
                "w2".to_string(),
                WorkspaceSessions {
                    tabs: vec![tab("a", &["-c", "sleep 30"])],
                    active: 0,
                    last_active: None,
                },
            );
            app.focus = Focus::Embedded;
            app.pane_selection =
                Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 1), dragging: false });
            let (done, outcome) = recv(&mut rx).await;
            app.on_delete_done(done, outcome);

            assert!(app.workspaces.iter().all(|w| w.id != "w1"), "{target:?}: w1 is gone");
            let selected = app.selected_workspace().map(|w| w.id.as_str());
            assert_eq!(selected, Some("w2"), "{target:?}: the cursor stays");
            assert_eq!(app.focus, Focus::Embedded, "{target:?}: so does the focus");
            assert!(app.pane_selection.is_some(), "{target:?}: and w2's highlight");
        }
    }

    #[tokio::test]
    async fn a_removed_cleanup_keeps_the_cursor_on_its_row() {
        let mut app = test_app();
        let wt = tempfile::TempDir::new().unwrap();
        app.workspaces[0].worktree_path =
            Some(wt.path().join("gone").to_string_lossy().into_owned());
        app.workspaces[0].branch_name = Some("ws-one".into());
        // As in the late delete report: w2 under w1, above beta's row.
        app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
        app.state.workspaces = app.workspaces.clone();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w2");
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 1), dragging: false });
        app.cleanup_inflight.insert("w1".into());

        app.on_cleanup_done("w1".into(), Ok(Cleaned::Removed));

        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "w1 is gone");
        let selected = app.selected_workspace().map(|w| w.id.as_str());
        assert_eq!(selected, Some("w2"), "the cursor stays");
        assert!(app.pane_selection.is_some(), "and w2's highlight");
    }

    #[tokio::test]
    async fn a_removed_cleanup_leaves_other_dirs_alone() {
        // w1's dir is back (a create reused it before this late reply), and a
        // sibling shares its parent.
        let (mut app, _repo, tmp, wt) = app_with_a_real_worktree();
        let sibling = tmp.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        std::fs::write(sibling.join("keep.txt"), "mine").unwrap();
        app.cleanup_inflight.insert("w1".into());

        app.on_cleanup_done("w1".into(), Ok(Cleaned::Removed));

        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "the row is gone");
        let kept = std::fs::read_to_string(sibling.join("keep.txt"));
        assert_eq!(kept.ok().as_deref(), Some("mine"), "the sibling's file is intact");
        assert!(wt.exists(), "no git ran on the reused dir");
    }

    #[tokio::test]
    async fn a_followed_cleanup_keeps_another_rows_highlight() {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/nonexistent/kommand0-w1".into());
        app.workspaces[0].branch_name = Some("feat".into());
        app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
        app.state.workspaces = app.workspaces.clone();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w2");
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 1), dragging: false });
        app.cleanup_inflight.insert("w1".into());

        app.on_cleanup_done("w1".into(), Ok(Cleaned::Followed { branch: "elsewhere".into() }));

        assert_eq!(app.workspaces[0].branch_name.as_deref(), Some("elsewhere"), "w1 follows");
        let selected = app.selected_workspace().map(|w| w.id.as_str());
        assert_eq!(selected, Some("w2"), "the cursor stays");
        assert!(app.pane_selection.is_some(), "and w2's highlight");
    }

    #[tokio::test]
    async fn a_busy_row_ignores_delete_open_new_tab_diff_archive_and_cleanup() {
        for deleting in [false, true] {
            let busy = if deleting { "delete" } else { "cleanup" };
            let mut app = test_app();
            app.config.claude_bin = Some("sh".to_string());
            // Openable and own-branch, so each refusal below is the guard's.
            app.workspaces[0].working_dir = "/tmp".into();
            app.workspaces[0].worktree_path = Some("/nonexistent/kommand0-w1".into());
            app.workspaces[0].branch_name = Some("feat".into());
            app.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
            app.state.workspaces = app.workspaces.clone();
            app.expanded.insert("r1".to_string());
            app.rebuild_tree();
            app.select_workspace_row("w1");
            if deleting {
                app.delete_inflight.insert("w1".into());
            } else {
                app.cleanup_inflight.insert("w1".into());
            }

            press(&mut app, KeyCode::Char('d')).await;
            assert!(matches!(app.modal, modal::ModalState::None), "{busy}: d opens no modal");
            press(&mut app, KeyCode::Char('D')).await;
            assert!(app.workspaces.iter().any(|w| w.id == "w1"), "{busy}: D leaves the row");
            press(&mut app, KeyCode::Enter).await;
            assert!(!app.embedded.contains_key("w1"), "{busy}: Enter spawns nothing");
            app.new_tab(TabKind::Claude, "w1");
            assert!(!app.embedded.contains_key("w1"), "{busy}: no new tab");
            press(&mut app, KeyCode::Char('v')).await;
            assert!(!app.show_diff, "{busy}: v opens no diff");
            press(&mut app, KeyCode::Char('A')).await;
            let active = app.workspaces.iter().any(|w| w.id == "w1" && w.active);
            assert!(active, "{busy}: A doesn't archive it");
            press(&mut app, KeyCode::Char('c')).await;
            assert!(matches!(app.modal, modal::ModalState::None), "{busy}: c opens nothing");
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.cleanup_tx = Some(tx);
            // A cleanup that starts clears the row's last result.
            app.cleanup_result.insert("w1".into(), ("earlier".into(), false));
            app.start_cleanups(&["w1"]);
            assert!(app.cleanup_result.contains_key("w1"), "{busy}: no cleanup starts");

            app.select_workspace_row("w2");
            press(&mut app, KeyCode::Enter).await;
            assert!(app.embedded.contains_key("w2"), "{busy}: the sibling still opens");
        }
    }

    #[tokio::test]
    async fn repo_delete_keeps_its_rows_until_every_worktree_is_gone() {
        let (mut app, repo, tmp, wt1) = app_with_a_real_worktree();
        let wt2 = tmp.path().join("wt2");
        git_ok(repo.path(), &["branch", "feat2"]);
        git_ok(repo.path(), &["worktree", "add", wt2.to_str().unwrap(), "feat2"]);
        app.workspaces.push(Workspace {
            working_dir: wt2.to_string_lossy().into_owned(),
            worktree_path: Some(wt2.to_string_lossy().into_owned()),
            ..mk_ws("w2", "ws-two", "real", Some("feat2"))
        });
        app.state.workspaces = app.workspaces.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);
        app.select_repo_row("real");

        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.repos.iter().any(|r| r.id == "real"), "the repo stays listed");
        let rows = app.workspaces.iter().filter(|w| w.repo_id == "real").count();
        assert_eq!(rows, 2, "with its rows");
        let mut marked: Vec<&str> = app.delete_inflight.iter().map(String::as_str).collect();
        marked.sort();
        assert_eq!(marked, ["real", "w1", "w2"]);

        let (target, outcome) = recv(&mut rx).await;
        assert_eq!((&target, &outcome), (&Deleted::Repo("real".into()), &DeleteOutcome::Done));
        app.on_delete_done(target, outcome);
        assert!(app.repos.iter().all(|r| r.id != "real"), "the repo is gone");
        assert!(app.workspaces.iter().all(|w| w.repo_id != "real"), "with its rows");
        assert!(app.delete_inflight.is_empty(), "nothing left in flight");
        assert!(!app.spinner_visible(), "no spinner left behind");
        assert!(!wt1.exists() && !wt2.exists(), "both worktrees are gone");
    }

    #[tokio::test]
    async fn a_live_pane_dies_before_its_worktree_goes() {
        let (mut app, _repo, _tmp, wt) = app_with_a_real_worktree();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);
        // Outside the worktree's parent, which the removal may rmdir.
        let marks = tempfile::TempDir::new().unwrap();
        let mark = marks.path().join("outlived");
        let t = tab_in("a", &wt, &["-c", &cwd_keeper(&mark)]);
        let pid = pane::tests::wait_for_pid(&t.pane);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![t], active: 0, last_active: None },
        );

        press(&mut app, KeyCode::Char('D')).await;
        let left = !app.embedded.contains_key("w1");
        let queued = queued_teardowns(&app);
        let alive_after_delete = alive(pid);
        let (_, outcome) = recv(&mut rx).await;
        app.join_teardowns();
        let removed = !wt.exists();
        let died = pane::tests::wait_for_death(pid, Duration::from_secs(5));
        if !died {
            pane::tests::kill_leftovers(pid);
        }

        assert!(left, "the tab left at once");
        assert_eq!(queued, [vec!["w1".to_string()]], "its kill runs in the background");
        assert!(alive_after_delete, "the delete returned before the process died");
        assert_eq!(outcome, DeleteOutcome::Done);
        assert!(!mark.exists(), "the process was dead before its cwd went");
        assert!(removed, "nothing recreated the worktree after its removal");
        assert!(died, "the join waited for the kill");
    }

    #[tokio::test]
    async fn a_detach_then_delete_waits_for_the_detach_kill() {
        let (mut app, _repo, _tmp, wt) = app_with_a_real_worktree();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);
        let marks = tempfile::TempDir::new().unwrap();
        let mark = marks.path().join("outlived");
        let t = tab_in("a", &wt, &["-c", &cwd_keeper(&mark)]);
        let pid = pane::tests::wait_for_pid(&t.pane);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![t], active: 0, last_active: None },
        );

        app.detach_selected_workspace();
        press(&mut app, KeyCode::Char('D')).await;
        let alive_after_delete = alive(pid);
        let (_, outcome) = recv(&mut rx).await;
        app.join_teardowns();
        let removed = !wt.exists();
        let died = pane::tests::wait_for_death(pid, Duration::from_secs(5));
        if !died {
            pane::tests::kill_leftovers(pid);
        }

        assert!(alive_after_delete, "the delete returned before the detach's kill ended");
        assert_eq!(outcome, DeleteOutcome::Done);
        assert!(!mark.exists(), "the removal waited for the detach's kill");
        assert!(removed, "nothing recreated the worktree after its removal");
        assert!(died, "the join waited for the kill");
    }

    #[tokio::test]
    async fn an_interrupted_delete_keeps_the_row() {
        for target in [Deleted::Workspace("w1".into()), Deleted::Repo("r1".into())] {
            let mut app = test_app();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.delete_tx = Some(tx);
            match &target {
                Deleted::Workspace(id) => app.delete_workspace(id),
                Deleted::Repo(id) => app.delete_repo(id),
            }
            assert!(app.delete_inflight.contains("w1"), "{target:?}: marked");

            app.on_delete_done(target.clone(), DeleteOutcome::Interrupted);

            assert!(app.workspaces.iter().any(|w| w.id == "w1"), "{target:?}: the row stays");
            assert!(app.repos.iter().any(|r| r.id == "r1"), "{target:?}: under its repo");
            assert!(app.delete_inflight.is_empty(), "{target:?}: no longer in flight");
            assert!(!app.spinner_visible(), "{target:?}: no spinner left behind");
            let (msg, is_error) = app.profile_notice.clone().expect("a notice");
            assert!(msg.contains("still listed"), "{target:?}: {msg}");
            assert!(is_error, "{target:?}");
        }
    }

    #[test]
    fn a_delete_note_never_replaces_an_unread_delete_error() {
        // w2's removal failed (a locked worktree) and w1's kept the same dir as
        // w2's: whichever lands second, the actionable error is what stays up.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let failed = || DeleteOutcome::Notes(vec![LeftWorktree::Failed { path: path.clone() }]);
        let kept = || {
            let owner = "ws-two".to_string();
            DeleteOutcome::Notes(vec![LeftWorktree::Alias { path: path.clone(), owner }])
        };
        let ws = |id: &str| Deleted::Workspace(id.into());
        for error_first in [true, false] {
            let mut app = test_app();
            app.state.workspaces.push(mk_ws("w2", "ws-two", "r1", None));
            app.workspaces = app.state.workspaces.clone();
            if error_first {
                app.on_delete_done(ws("w2"), failed());
                app.on_delete_done(ws("w1"), kept());
            } else {
                app.on_delete_done(ws("w1"), kept());
                let shown = app.profile_notice.as_ref().map(|(_, is_error)| *is_error);
                assert_eq!(shown, Some(false), "the note is up first");
                app.on_delete_done(ws("w2"), failed());
            }
            let (msg, is_error) = app.profile_notice.clone().expect("a notice");
            assert!(is_error && msg.contains("by hand"), "error first: {error_first}: {msg}");
        }
    }

    #[test]
    fn a_delete_leaving_files_names_them() {
        let mut app = test_app();
        app.delete_inflight.insert("w1".into());
        let left = vec![LeftWorktree::Failed { path: "/x/y".into() }];

        app.on_delete_done(Deleted::Workspace("w1".into()), DeleteOutcome::Notes(left));

        assert!(app.workspaces.iter().all(|w| w.id != "w1"), "the row is gone");
        assert!(app.delete_inflight.is_empty(), "no longer in flight");
        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert!(msg.contains("/x/y") && msg.contains("by hand"), "{msg}");
        assert!(is_error, "a failed removal is an error");
    }

    #[test]
    fn only_a_failed_removal_asks_for_a_hand_delete() {
        let path = || "/x/y".to_string();
        let cases = [
            (LeftWorktree::Alias { path: path(), owner: "ws-two".into() }, false),
            (LeftWorktree::Unverified { path: path() }, false),
            (LeftWorktree::Failed { path: path() }, true),
        ];
        for (left, by_hand) in cases {
            let note = left_worktree_note(&left);
            assert!(note.contains("/x/y"), "{note}");
            assert_eq!(note.contains("by hand"), by_hand, "{note}");
        }
    }

    #[tokio::test]
    async fn deleting_a_row_aliasing_a_live_worktree_names_the_owner() {
        let (mut app, _repo, tmp, wt) = app_with_a_real_worktree();
        std::fs::write(wt.join("keep.txt"), "mine").unwrap();
        // w2's dir is a symlink to w1's live worktree.
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        app.workspaces.push(Workspace {
            working_dir: alias.to_string_lossy().into_owned(),
            worktree_path: Some(alias.to_string_lossy().into_owned()),
            ..mk_ws("w2", "ws-two", "real", Some("feat2"))
        });
        app.state.workspaces = app.workspaces.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);

        app.delete_workspace("w2");
        let (target, outcome) = recv(&mut rx).await;
        app.on_delete_done(target, outcome);

        assert!(app.workspaces.iter().all(|w| w.id != "w2"), "the row is gone");
        let (msg, is_error) = app.profile_notice.clone().expect("a notice");
        assert!(msg.contains("ws-one"), "names the owner: {msg}");
        assert!(!msg.contains("by hand"), "never asks to delete a live worktree: {msg}");
        assert!(!is_error, "kept on purpose, not a failure");
        let kept = std::fs::read_to_string(wt.join("keep.txt")).unwrap();
        assert_eq!(kept, "mine", "w1's worktree is intact");
    }

    #[tokio::test]
    async fn deleting_two_aliased_rows_removes_the_worktree() {
        let (mut app, _repo, tmp, wt) = app_with_a_real_worktree();
        // w2's dir is a symlink to w1's worktree, and both rows go.
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        app.workspaces.push(Workspace {
            working_dir: alias.to_string_lossy().into_owned(),
            worktree_path: Some(alias.to_string_lossy().into_owned()),
            ..mk_ws("w2", "ws-two", "real", Some("feat2"))
        });
        app.state.workspaces = app.workspaces.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);

        app.delete_workspace("w2");
        app.delete_workspace("w1");
        for _ in 0..2 {
            let (target, outcome) = recv(&mut rx).await;
            app.on_delete_done(target, outcome);
            let notice = app.profile_notice.take().map(|(msg, _)| msg).unwrap_or_default();
            assert!(!notice.contains("ws-two's worktree"), "{notice}");
        }
        assert!(!wt.exists(), "w1's worktree is gone");
    }

    #[tokio::test]
    async fn a_kept_note_never_names_an_owner_being_deleted_too() {
        // w1's removal keeps its dir as w2's (a symlink to it), then w2's
        // delete removes it. w1's report lands while w2's delete runs, or
        // after it removed the dir: neither says "kept".
        for owner_reports_first in [false, true] {
            let (mut app, _repo, tmp, wt) = app_with_a_real_worktree();
            let alias = tmp.path().join("alias");
            std::os::unix::fs::symlink(&wt, &alias).unwrap();
            app.workspaces.push(Workspace {
                working_dir: alias.to_string_lossy().into_owned(),
                worktree_path: Some(alias.to_string_lossy().into_owned()),
                ..mk_ws("w2", "ws-two", "real", Some("feat2"))
            });
            app.state.workspaces = app.workspaces.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            app.delete_tx = Some(tx);
            let deliver = |app: &mut App, (target, outcome): DeleteMsg| {
                app.on_delete_done(target, outcome);
                let notice = app.profile_notice.take().map(|(msg, _)| msg).unwrap_or_default();
                assert!(!notice.contains("kept"), "owner first: {owner_reports_first}: {notice}");
            };

            app.delete_workspace("w1");
            let first = recv(&mut rx).await;
            let path = wt.to_string_lossy().into_owned();
            let kept = LeftWorktree::Alias { path, owner: "ws-two".into() };
            assert_eq!(first.1, DeleteOutcome::Notes(vec![kept]), "w1's dir was kept as w2's");
            app.delete_workspace("w2");
            if owner_reports_first {
                let second = recv(&mut rx).await;
                deliver(&mut app, second);
            }
            // Otherwise delivered at once: w2's removal has not run yet.
            deliver(&mut app, first);
            if !owner_reports_first {
                let second = recv(&mut rx).await;
                deliver(&mut app, second);
            }
            assert!(!wt.exists(), "w2's delete removed the dir");
            let gone = app.workspaces.iter().all(|w| w.id != "w1" && w.id != "w2");
            assert!(gone, "owner first: {owner_reports_first}: both rows are forgotten");
        }
    }

    #[test]
    fn a_kept_note_stays_when_nothing_deletes_its_owner() {
        // The dir still stands and no delete here owns it: a workspace kmd
        // saved after this TUI loaded, or one in another repo named like the
        // deleted row (which is itself being deleted).
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        for owner in ["from-kmd", "ws-one"] {
            let mut app = test_app();
            app.state.workspaces.push(mk_ws("w9", "ws-one", "r2", None));
            app.workspaces = app.state.workspaces.clone();
            app.delete_inflight.insert("w1".into());
            let kept = LeftWorktree::Alias { path: path.clone(), owner: owner.into() };

            app.on_delete_done(Deleted::Workspace("w1".into()), DeleteOutcome::Notes(vec![kept]));

            let (msg, is_error) = app.profile_notice.clone().expect("a notice");
            assert!(msg.contains(&format!("kept {path}: it is {owner}'s worktree")), "{msg}");
            assert!(!is_error, "{owner}: kept on purpose, not a failure");
            assert!(app.workspaces.iter().all(|w| w.id != "w1"), "{owner}: the row is gone");
        }
    }

    #[tokio::test]
    async fn deleting_an_alias_waits_for_the_other_rows_panes() {
        let (mut app, _repo, tmp, wt) = app_with_a_real_worktree();
        // w2's dir is a symlink to w1's worktree, where w1 has a live pane.
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        app.workspaces.push(Workspace {
            working_dir: alias.to_string_lossy().into_owned(),
            worktree_path: Some(alias.to_string_lossy().into_owned()),
            ..mk_ws("w2", "ws-two", "real", Some("feat2"))
        });
        app.state.workspaces = app.workspaces.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.delete_tx = Some(tx);
        let marks = tempfile::TempDir::new().unwrap();
        let mark = marks.path().join("outlived");
        let t = tab_in("a", &wt, &["-c", &cwd_keeper(&mark)]);
        let pid = pane::tests::wait_for_pid(&t.pane);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![t], active: 0, last_active: None },
        );

        app.delete_workspace("w1");
        app.delete_workspace("w2");
        for _ in 0..2 {
            let (target, outcome) = recv(&mut rx).await;
            app.on_delete_done(target, outcome);
        }
        app.join_teardowns();
        let removed = !wt.exists();
        let died = pane::tests::wait_for_death(pid, Duration::from_secs(5));
        if !died {
            pane::tests::kill_leftovers(pid);
        }

        assert!(!mark.exists(), "w1's process was dead before the shared dir went");
        assert!(removed, "nothing recreated the worktree after its removal");
        assert!(app.workspaces.iter().all(|w| w.id != "w1" && w.id != "w2"), "both rows are gone");
        assert!(died, "the join waited for the kill");
    }

    #[tokio::test]
    async fn a_deleting_row_shows_deleting_in_its_detail_pane() {
        let mut app = test_app();
        app.workspaces.push(Workspace {
            worktree_path: Some("/nonexistent/kommand0-w2".into()),
            ..mk_ws("w2", "ws-two", "r1", Some("feat"))
        });
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.delete_inflight.extend(["w1".to_string(), "w2".to_string(), "r2".to_string()]);

        // w1 is a fallback row: no branch, still says so.
        app.select_workspace_row("w1");
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Deleting…"), "a fallback row:\n{text}");
        app.select_workspace_row("w2");
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Deleting…"), "an own-branch row:\n{text}");
        assert!(!text.contains("[Clean up]"), "the button yields to it:\n{text}");
        app.select_repo_row("r2");
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Deleting…"), "a repo:\n{text}");
        assert!(!text.contains("[Clean up branches]"), "the button yields to it:\n{text}");
    }

    #[test]
    fn a_deleting_row_gets_no_status_check() {
        let mut app = worktree_rows_app(2);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.status_tx = Some(tx);
        app.delete_inflight.insert("w1".into());

        app.dispatch_branch_status(Instant::now());

        assert!(!app.status_checked.contains_key("w1"), "its worktree is going");
        assert!(app.status_checked.contains_key("w2"), "the other row is checked");
    }

    #[tokio::test]
    async fn a_repo_being_deleted_starts_no_branch_cleanup() {
        let mut app = test_app();
        let tmp = tempfile::TempDir::new().unwrap();
        app.repos[0].path = tmp.path().join("missing").to_string_lossy().into_owned();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(tx);
        app.delete_inflight.insert("r1".into());
        app.select_repo_row("r1");

        press(&mut app, KeyCode::Char('c')).await;

        assert!(app.repo_cleanup_inflight.is_none(), "no scan of a repo being deleted");
    }

    #[tokio::test]
    async fn a_delete_is_ignored_while_a_create_runs_in_its_repo() {
        let mut app = test_app();
        app.workspaces.push(mk_ws("w2", "ws-two", "r2", None));
        app.state.workspaces = app.workspaces.clone();
        app.expanded.extend(["r1".to_string(), "r2".to_string()]);
        app.rebuild_tree();
        app.create = Some(creating("r1"));
        app.select_workspace_row("w1");

        press(&mut app, KeyCode::Char('d')).await;
        assert!(!app.modal.is_active(), "d opens no modal");
        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.workspaces.iter().any(|w| w.id == "w1"), "D leaves the row");
        assert!(app.delete_inflight.is_empty(), "nothing is being deleted");

        // Per repo: a row in another repo still deletes.
        app.select_workspace_row("w2");
        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.workspaces.iter().all(|w| w.id != "w2"), "w2 is gone");
    }

    #[tokio::test]
    async fn a_repo_delete_is_ignored_while_a_create_runs_in_it() {
        let mut app = test_app();
        app.create = Some(creating("r1"));
        app.select_repo_row("r1");

        press(&mut app, KeyCode::Char('d')).await;
        assert!(!app.modal.is_active(), "d opens no modal");
        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.repos.iter().any(|r| r.id == "r1"), "D leaves the repo");
        assert!(app.delete_inflight.is_empty(), "nothing is being deleted");

        // Per repo: another repo still deletes.
        app.select_repo_row("r2");
        press(&mut app, KeyCode::Char('D')).await;
        assert!(app.repos.iter().all(|r| r.id != "r2"), "r2 is gone");
    }

    #[tokio::test]
    async fn y_routes_workspaces_with_one_shared_capture_grace() {
        // Two routed workspaces, each with a live TERM-ignoring opencode tab
        // (the kind whose exit hint gets captured): the teardown capture must
        // wait ONE grace for the set, not one per workspace.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "release");
        let wt = tempfile::TempDir::new().unwrap();
        route_w1_to_real(&mut app, &wt.path().join("a"), "main");
        app.workspaces.push(Workspace {
            working_dir: wt.path().join("b").to_string_lossy().into_owned(),
            worktree_path: Some(wt.path().join("b").to_string_lossy().into_owned()),
            ..mk_ws("w2", "ws-two", "real", Some("main"))
        });
        for (ws, tab_id) in [("w1", "opencode:tab-1"), ("w2", "opencode:tab-2")] {
            let mut oc = tab(tab_id, &["-c", "trap '' TERM; printf READY; sleep 60"]);
            oc.kind = TabKind::Opencode;
            wait_screen_contains(&oc.pane, "READY");
            app.embedded.insert(
                ws.to_string(),
                WorkspaceSessions { tabs: vec![oc], active: 0, last_active: None },
            );
        }
        let (cleanup_tx, _cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);
        app.open_repo_cleanup_modal(
            "real".into(),
            scan_of(
                vec![
                    RepoCleanupItem::Workspace { ws_id: "w1".into(), branch: "main".into() },
                    RepoCleanupItem::Workspace { ws_id: "w2".into(), branch: "main".into() },
                ],
                &[],
            ),
        );

        let start = Instant::now();
        press(&mut app, KeyCode::Char('y')).await;
        let elapsed = start.elapsed();

        assert!(elapsed >= TEARDOWN_CAPTURE_GRACE, "the grace was paid, so the tabs were in scope ({elapsed:?})");
        assert!(elapsed < 2 * TEARDOWN_CAPTURE_GRACE, "paid once, not per workspace ({elapsed:?})");
        assert!(app.cleanup_inflight.contains("w1") && app.cleanup_inflight.contains("w2"));
        assert!(!app.repo_cleanup_result.contains_key("real"), "nothing skipped, no line");
        app.join_teardowns();
    }

    #[tokio::test]
    async fn repo_cleanup_threads_the_protected_list_from_the_config_file() {
        // A non-default name, so the built-in list cannot mask a missing read.
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "release");
        std::fs::write(&app.config_path, r#"{ "protected_branches": ["release"] }"#).unwrap();
        let (repo_tx, mut repo_rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(repo_tx);

        app.start_repo_cleanup_scan("real");
        let msg = recv(&mut repo_rx).await;
        app.repo_cleanup_inflight = None;
        match msg {
            RepoCleanupMsg::Scanned(_, Ok(scan)) => assert_eq!(
                (scan.items, scan.notes),
                (
                    vec![
                        skip_item("main", "default branch"),
                        skip_item("release", "protected branch"),
                    ],
                    vec![]
                ),
                "gated names never reach the merged check"
            ),
            other => panic!("expected a successful scan, got {other:?}"),
        }

        // The workspace cleanup reads the same file.
        let wt = tempfile::TempDir::new().unwrap();
        route_w1_to_real(&mut app, &wt.path().join("wt"), "release");
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
        app.cleanup_tx = Some(cleanup_tx);
        app.start_cleanup("w1");
        let (_, result) = recv(&mut cleanup_rx).await;
        assert!(result.unwrap_err().contains("protected branch"));

        // An unparseable file blocks the scan instead of degrading to the default list.
        std::fs::write(&app.config_path, "{ bad").unwrap();
        app.start_repo_cleanup_scan("real");
        let msg = recv(&mut repo_rx).await;
        app.repo_cleanup_inflight = None;
        match msg {
            RepoCleanupMsg::Scanned(_, Err(e)) => assert!(e.contains("invalid"), "{e}"),
            other => panic!("expected a blocked scan, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn repo_detail_shows_the_cleanup_spinner_and_result_line() {
        let mut app = test_app();
        app.repo_cleanup_inflight = Some("r1".into());
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Cleaning up"), "in-flight shows progress:\n{text}");

        assert!(!text.contains("[Clean up branches]"), "the button yields to the spinner:\n{text}");

        app.repo_cleanup_inflight = None;
        app.repo_cleanup_result.insert("r1".into(), ("Cleanup failed: boom".into(), true));
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Cleanup failed: boom"), "shows the outcome:\n{text}");
    }

    #[tokio::test]
    async fn palette_clean_up_branches_entry_starts_the_repo_scan() {
        let mut app = test_app();
        let tmp = tempfile::TempDir::new().unwrap();
        app.repos[0].path = tmp.path().join("missing").to_string_lossy().into_owned();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.repo_cleanup_tx = Some(tx);
        app.select_repo_row("r2");
        let candidates = app.palette_candidates();
        app.palette = Some(palette::Palette::new(candidates));

        for ch in "branches alpha".chars() {
            press(&mut app, KeyCode::Char(ch)).await;
        }
        assert_eq!(
            app.palette.as_ref().unwrap().selected_action(),
            Some(&palette::PaletteAction::CleanupRepo { repo_id: "r1".into() }),
            "the verb + repo name narrows to the repo entry, not ws-one's cleanup"
        );

        press(&mut app, KeyCode::Enter).await;
        assert!(app.palette.is_none());
        assert_eq!(app.repo_cleanup_inflight.as_deref(), Some("r1"));
        assert!(
            matches!(app.tree_items.get(app.selected_index), Some(TreeNode::Repo { id, .. }) if id == "r1"),
            "the repo row is selected so the scan's feedback lands on it"
        );
    }

    #[tokio::test]
    async fn clicking_clean_up_branches_queues_the_repo_cleanup() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = test_app(); // the alpha repo row is selected
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("[Clean up branches]"), "{text}");
        let action = buttons::HitAction::CleanupRepoFor { repo_id: "r1".into() };
        let region = app
            .hit_regions
            .iter()
            .find(|r| r.action == action)
            .cloned()
            .expect("the button has a hit region");

        mouse::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: region.area.x,
                row: region.area.y,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.pending_button_action, Some(action));
    }

    /// test_app with w1 an own-branch workspace (no live session), selected.
    fn app_with_own_branch_ws() -> App {
        let mut app = test_app();
        app.workspaces[0].worktree_path = Some("/tmp/alpha".into());
        app.workspaces[0].branch_name = Some("ws-one".into());
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app
    }

    /// The label a detail-pane button draws for its action, `None` for any
    /// other region.
    fn detail_button_label(action: &buttons::HitAction) -> Option<&'static str> {
        use buttons::HitAction::*;
        Some(match action {
            CleanupRepoFor { .. } => "Clean up branches",
            CleanupWorkspaceFor { .. } => "Clean up",
            StartSession => "Claude",
            NewSessionTab { kind: TabKind::Shell, .. } => "Shell",
            NewSessionTab { kind: TabKind::Codex, .. } => "Codex",
            NewSessionTab { kind: TabKind::Gemini, .. } => "Gemini",
            NewSessionTab { kind: TabKind::Opencode, .. } => "Opencode",
            NewSessionTab { kind: TabKind::Pi, .. } => "Pi",
            _ => return None,
        })
    }

    /// Assert every detail-pane button region covers exactly its `[label]`
    /// cells; returns the labels checked, in region order.
    fn check_button_regions(app: &mut App, w: u16, h: u16) -> Vec<&'static str> {
        let text = render_to_string(app, w, h);
        let mut checked = Vec::new();
        for region in &app.hit_regions {
            let Some(label) = detail_button_label(&region.action) else {
                continue;
            };
            let row = text.lines().nth(region.area.y as usize).unwrap_or_default();
            let cells: String = row
                .chars()
                .skip(region.area.x as usize)
                .take(region.area.width as usize)
                .collect();
            assert_eq!(
                cells,
                format!("[{label}]"),
                "{:?} region at x={} on row {}:\n{row}",
                region.action, region.area.x, region.area.y
            );
            checked.push(label);
        }
        checked
    }

    #[tokio::test]
    async fn detail_pane_button_hit_regions_cover_their_labels() {
        // A repo row offers [Clean up branches]; an own-branch workspace with no
        // live session offers one button per tab kind and [Clean up].
        let mut repo_app = test_app();
        let mut ws_app = app_with_own_branch_ws();
        assert_eq!(check_button_regions(&mut repo_app, 100, 30), ["Clean up branches"]);
        assert_eq!(
            check_button_regions(&mut ws_app, 100, 30),
            ["Claude", "Shell", "Codex", "Gemini", "Opencode", "Pi", "Clean up"]
        );
    }

    #[tokio::test]
    async fn detail_pane_open_button_names_saved_tabs_open() {
        // With saved tabs the first button restores them, whatever their
        // kinds, so it can't promise a Claude tab.
        let mut app = app_with_own_branch_ws();
        app.state.add_embedded_session("w1", "codex:tab-x");
        let text = render_to_string(&mut app, 100, 30);
        let r = app
            .hit_regions
            .iter()
            .find(|r| r.action == buttons::HitAction::StartSession)
            .expect("the open button is drawn");
        let row = text.lines().nth(r.area.y as usize).unwrap_or_default();
        let cells: String = row.chars().skip(r.area.x as usize).take(r.area.width as usize).collect();
        assert_eq!(cells, "[Open]", "{row}");
        assert!(!text.contains("[Claude]"), "{text}");
    }

    #[tokio::test]
    async fn detail_pane_kind_buttons_queue_their_kinds() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = app_with_own_branch_ws();
        render_to_string(&mut app, 100, 30);
        let regions: Vec<_> = app
            .hit_regions
            .iter()
            .filter(|r| {
                matches!(
                    r.action,
                    buttons::HitAction::StartSession | buttons::HitAction::NewSessionTab { .. }
                )
            })
            .cloned()
            .collect();
        let mut queued = Vec::new();
        for r in regions {
            mouse::handle_mouse(
                &mut app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.area.x + 1,
                    row: r.area.y,
                    modifiers: KeyModifiers::NONE,
                },
            );
            queued.push(app.pending_button_action.take().expect("the click queues an action"));
        }
        let tab = |kind| buttons::HitAction::NewSessionTab { workspace_id: "w1".into(), kind };
        assert_eq!(
            queued,
            [
                buttons::HitAction::StartSession,
                tab(TabKind::Shell),
                tab(TabKind::Codex),
                tab(TabKind::Gemini),
                tab(TabKind::Opencode),
                tab(TabKind::Pi),
            ]
        );
    }

    #[tokio::test]
    async fn detail_pane_buttons_drop_cleanly_when_narrow() {
        let mut app = app_with_own_branch_ws();
        let checked = check_button_regions(&mut app, 60, 30);
        assert_eq!(checked, ["Claude", "Shell", "Codex", "Gemini", "Clean up"]);
        let text = render_to_string(&mut app, 60, 30);
        assert!(!text.contains("[Opencode"), "a button that doesn't fit isn't drawn:\n{text}");
        assert!(!text.contains("[Pi]"), "nor anything after it:\n{text}");
    }

    #[tokio::test]
    async fn detail_pane_opencode_button_drops_one_column_short() {
        let mut app = app_with_own_branch_ws();
        let opencode = buttons::HitAction::NewSessionTab { workspace_id: "w1".into(), kind: TabKind::Opencode };
        // Terminal widths whose right pane is exactly `right_w` wide (the tree
        // takes a percentage, so search the real layout rather than guess).
        let mut width_for = std::collections::HashMap::new();
        for w in 40..120u16 {
            render_to_string(&mut app, w, 30);
            width_for.entry(app.right_pane_area.width).or_insert(w);
        }
        // Inside the borders, Claude..Gemini plus " [Opencode]" span 44 cells.
        let fit = *width_for.get(&46).expect("some terminal width gives a 46-wide right pane");
        render_to_string(&mut app, fit, 30);
        let inner_right = app.right_pane_area.right() - 1;
        let region = app.hit_regions.iter().find(|r| r.action == opencode).expect("[Opencode] fits");
        assert_eq!(region.area.right(), inner_right, "an exact fit");

        render_to_string(&mut app, *width_for.get(&45).expect("and a 45-wide one"), 30);
        assert!(!app.hit_regions.iter().any(|r| r.action == opencode), "one column short: dropped");
    }

    #[tokio::test]
    async fn detail_pane_hint_follows_the_keymap() {
        let mut app = app_with_own_branch_ws();
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Enter: open · Ctrl+A then c/s/e/g/o/p: new tab"), "{text}");

        let mut cfg = std::collections::HashMap::new();
        cfg.insert("new-shell".to_string(), vec!["z".to_string()]);
        app.keymap = keymap::KeyMap::build(&cfg).0;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Ctrl+A then c/z/e/g/o/p: new tab"), "{text}");

        let mut cfg = std::collections::HashMap::new();
        for name in ["new-claude", "new-shell", "new-codex", "new-gemini", "new-opencode", "new-pi"] {
            cfg.insert(name.to_string(), Vec::new());
        }
        app.keymap = keymap::KeyMap::build(&cfg).0;
        let text = render_to_string(&mut app, 100, 30);
        assert!(text.contains("Enter: open"), "{text}");
        assert!(!text.contains("Ctrl+A then"), "{text}");
    }

    #[tokio::test]
    async fn fallback_workspace_shows_shared_checkout() {
        let mut app = test_app(); // w1 has worktree_path: None
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("shared checkout"),
            "a workspace with no own worktree is labelled shared:\n{text}"
        );
    }

    #[tokio::test]
    async fn render_sizes_panes_even_when_a_repo_row_is_selected() {
        // The resize runs before the right-pane branch, so a live pane is sized
        // even while the selection is a repo row (detail view, no embedded pane
        // shown) — the whole point of "reaches background panes too".
        let mut app = test_app(); // default selection is the first repo row
        assert!(app.selected_workspace().is_none(), "precondition: a repo row is selected");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();

        let content = pane_content_rect(app.right_pane_area);
        assert!(content.width > 0 && content.height > 0);
        assert_eq!(
            app.embedded["w1"].tabs[0].pane.size(),
            (content.height, content.width),
            "panes are sized regardless of what's selected"
        );
    }

    #[test]
    fn session_args_assigns_or_resumes_per_kind() {
        // Claude, no prior id: a fresh --session-id is assigned and returned
        // to persist (bare uuid: claude's prefix is empty).
        let (args, minted) = session_args(TabKind::Claude, None);
        assert_eq!(args[0], "--session-id");
        assert_eq!(minted.as_deref(), Some(args[1].as_str()));

        // Claude, prior uuid: resume that exact id (no new id to store).
        let prior = "12345678-1234-4123-8123-123456789abc";
        let (args, minted) = session_args(TabKind::Claude, Some(prior));
        assert_eq!(args, vec!["--resume".to_string(), prior.to_string()]);
        assert!(minted.is_none());

        // Gemini mints/persists with its prefix but puts the BARE uuid on the
        // argv (gemini's --session-id/--resume take a plain uuid).
        let (args, minted) = session_args(TabKind::Gemini, None);
        assert_eq!(args[0], "--session-id");
        assert_eq!(minted.unwrap(), format!("gemini:{}", args[1]));
        let (args, minted) =
            session_args(TabKind::Gemini, Some("gemini:12345678-1234-4123-8123-123456789abc"));
        assert_eq!(
            args,
            vec!["--resume".to_string(), "12345678-1234-4123-8123-123456789abc".to_string()],
            "the stored prefix is stripped before the argv"
        );
        assert!(minted.is_none());

        // Pi mints like gemini but reopens with --session-id (pi's --resume
        // is an interactive picker; --session-id opens or creates the id).
        let (args, minted) = session_args(TabKind::Pi, None);
        assert_eq!(args[0], "--session-id");
        assert_eq!(minted.unwrap(), format!("pi:{}", args[1]));
        let (args, minted) =
            session_args(TabKind::Pi, Some("pi:12345678-1234-4123-8123-123456789abc"));
        assert_eq!(
            args,
            vec!["--session-id".to_string(), "12345678-1234-4123-8123-123456789abc".to_string()],
            "pi resumes its bare uuid via --session-id, never the --resume picker"
        );
        assert!(minted.is_none());

        // Shell/codex/opencode: no session args; a fresh tab mints its
        // persisted sentinel, a reopen of a non-captured entry keeps the
        // prior one.
        for kind in [TabKind::Shell, TabKind::Codex, TabKind::Opencode] {
            let (args, minted) = session_args(kind, None);
            assert!(args.is_empty(), "{kind:?} spawns bare");
            assert!(minted.unwrap().starts_with(kind.id_prefix()));
            let (args, minted) = session_args(kind, Some("reopened"));
            assert!(args.is_empty() && minted.is_none(), "{kind:?} reopen keeps its entry");
        }

        // Capture kinds resume a captured tool id (prefix stripped; codex's
        // resume is a positional subcommand, opencode's a -s flag).
        let (args, minted) =
            session_args(TabKind::Codex, Some("codex:019f7db3-4810-7213-83c7-58e1e93baded"));
        assert_eq!(
            args,
            vec!["resume".to_string(), "019f7db3-4810-7213-83c7-58e1e93baded".to_string()]
        );
        assert!(minted.is_none());
        let (args, minted) =
            session_args(TabKind::Opencode, Some("opencode:ses_065287c2dffe50qgIn97S9Y0Yf"));
        assert_eq!(args, vec!["-s".to_string(), "ses_065287c2dffe50qgIn97S9Y0Yf".to_string()]);
        assert!(minted.is_none());

        // A capture-kind mint carries the literal `tab-` disambiguator and
        // its bare part is NEVER resume-eligible: a kommand0-minted sentinel
        // must not look like a tool-minted resume target (do not "simplify"
        // the tab- away).
        for (kind, prefix) in
            [(TabKind::Codex, "codex:tab-"), (TabKind::Opencode, "opencode:tab-")]
        {
            let (_, minted) = session_args(kind, None);
            let minted = minted.unwrap();
            assert!(minted.starts_with(prefix), "{kind:?} mints {prefix}: {minted}");
            let bare = minted.strip_prefix(kind.id_prefix()).unwrap();
            assert!(kind.resume_args(bare).is_none(), "a mint never resumes: {minted}");
        }
    }

    #[test]
    fn session_args_refuses_a_non_uuid_resume_target() {
        // A hand-edited state entry must not smuggle flags into the argv:
        // anything but a kommand0-minted uuid falls through to a clean fresh
        // spawn instead of `--resume <junk>`.
        for junk in ["--dangerously-skip-permissions", "sess-1"] {
            let (args, minted) = session_args(TabKind::Claude, Some(junk));
            assert_eq!(args[0], "--session-id", "junk id spawns fresh: {args:?}");
            assert_eq!(
                minted.as_deref(),
                Some(args[1].as_str()),
                "the fresh mint is returned to persist and matches the argv"
            );
        }
        for (kind, junk) in [(TabKind::Gemini, "gemini:--yolo"), (TabKind::Pi, "pi:--yolo")] {
            let (args, minted) = session_args(kind, Some(junk));
            assert_eq!(args[0], "--session-id", "junk {kind:?} id spawns fresh: {args:?}");
            assert_eq!(
                minted.unwrap(),
                format!("{}{}", kind.id_prefix(), args[1]),
                "the mint keeps the kind prefix and its bare uuid is the argv's"
            );
        }
        // Capture kinds: an ineligible entry (a tab- sentinel, a smuggled
        // flag, a non-canonical uuid, a malformed ses_ id) keeps its entry
        // and spawns bare; nothing junk ever reaches the argv.
        for junk in [
            "codex:tab-019f7db3-4810-7213-83c7-58e1e93baded",
            "codex:--yolo",
            "codex:019F7DB3-4810-7213-83C7-58E1E93BADED",
        ] {
            let (args, minted) = session_args(TabKind::Codex, Some(junk));
            assert!(args.is_empty() && minted.is_none(), "{junk} reopens fresh-keep: {args:?}");
        }
        let long = format!("opencode:ses_{}", "a".repeat(61)); // bare part is 65 chars
        for junk in ["opencode:-s", "opencode:ses_", "opencode:ses_-rf", long.as_str()] {
            let (args, minted) = session_args(TabKind::Opencode, Some(junk));
            assert!(args.is_empty() && minted.is_none(), "{junk} reopens fresh-keep: {args:?}");
        }
    }

    #[test]
    fn capture_exit_hint_takes_the_last_valid_hint() {
        let uuid = "019f7db3-4810-7213-83c7-58e1e93baded";
        let old = "019f0000-0000-7000-8000-000000000000";
        // Noise plus two hints: the LAST valid one wins (the close-time hint).
        let screen = format!("chatter\ncodex resume {old}\nmore chatter\ncodex resume {uuid}\n");
        assert_eq!(TabKind::Codex.capture_exit_hint(&screen), Some(format!("codex:{uuid}")));
        // A valid hint followed by an invalid trailing mention: the valid wins.
        let screen = format!("codex resume {uuid}\ncodex resume --last\n");
        assert_eq!(TabKind::Codex.capture_exit_hint(&screen), Some(format!("codex:{uuid}")));
        // A stale anchor at a line end must not grab the next line's first
        // word: split(char::is_whitespace) yields the empty pre-newline token
        // there, where split_whitespace() would skip ahead and capture the
        // next line's (valid) uuid.
        let screen = format!("codex resume {uuid}\r\ncodex resume \n{old}");
        assert_eq!(TabKind::Codex.capture_exit_hint(&screen), Some(format!("codex:{uuid}")));
        // A tool-printed hard newline splitting the token is a miss (vt100's
        // contents() rejoins soft-wrapped rows, so only a hard break splits).
        let (head, tail) = uuid.split_at(12);
        let screen = format!("codex resume {head}\n{tail}\n");
        assert_eq!(TabKind::Codex.capture_exit_hint(&screen), None);
        // Styling glued to the token (a backtick-wrapped hint) is trimmed
        // before validating.
        let screen = format!("run `codex resume {uuid}` to continue\n");
        assert_eq!(TabKind::Codex.capture_exit_hint(&screen), Some(format!("codex:{uuid}")));
        // Empty screen: no hint.
        assert_eq!(TabKind::Codex.capture_exit_hint(""), None);
        // Opencode: its own anchor and ses_ shape; an invalid mention after
        // a valid one is skipped (last-VALID wins here too).
        let ses = "ses_065287c2dffe50qgIn97S9Y0Yf";
        let screen = format!("opencode -s {ses}\nopencode -s ses_\n");
        assert_eq!(
            TabKind::Opencode.capture_exit_hint(&screen),
            Some(format!("opencode:{ses}"))
        );
        // Non-capture kinds never scan, even on a hint-bearing screen.
        let screen = format!("codex resume {uuid}\nopencode -s {ses}\n");
        for kind in [TabKind::Claude, TabKind::Gemini, TabKind::Shell, TabKind::Pi] {
            assert_eq!(kind.capture_exit_hint(&screen), None, "{kind:?} never captures");
        }
    }

    #[test]
    fn from_session_id_classifies_every_kind_and_falls_back_to_claude() {
        // Exhaustiveness canary: a new TabKind variant must extend this list
        // AND the prefix array inside from_session_id (claude's "" prefix
        // keeps that array hand-maintained, so nothing derives it).
        let all = [
            TabKind::Claude,
            TabKind::Shell,
            TabKind::Codex,
            TabKind::Gemini,
            TabKind::Opencode,
            TabKind::Pi,
        ];
        for k in all {
            match k {
                TabKind::Claude
                | TabKind::Shell
                | TabKind::Codex
                | TabKind::Gemini
                | TabKind::Opencode
                | TabKind::Pi => {}
            }
            let id = format!("{}12345678-1234-4123-8123-123456789abc", k.id_prefix());
            assert_eq!(TabKind::from_session_id(&id), k, "roundtrip for {id}");
        }
        // Bare uuids and unknown forms are claude's (legacy tolerance; junk
        // fails fast into the existing forget/heal nets).
        assert_eq!(TabKind::from_session_id("plain-id"), TabKind::Claude);
        assert_eq!(TabKind::from_session_id("foo:123"), TabKind::Claude);
    }

    #[test]
    fn kind_accessors_read_their_own_config_fields() {
        // Distinct sentinels per field: a cross-wired accessor arm (codex
        // reading gemini's bin, say) would pass every spawn test, so pin the
        // field wiring directly.
        let cfg = Config {
            codex_bin: Some("codex-bin".to_string()),
            gemini_bin: Some("gemini-bin".to_string()),
            opencode_bin: Some("opencode-bin".to_string()),
            pi_bin: Some("pi-bin".to_string()),
            codex_args: vec!["codex-arg".to_string()],
            gemini_args: vec!["gemini-arg".to_string()],
            opencode_args: vec!["opencode-arg".to_string()],
            pi_args: vec!["pi-arg".to_string()],
            ..Config::default()
        };
        for (kind, bin, arg, env) in [
            (TabKind::Codex, "codex-bin", "codex-arg", "KOMMAND0_CODEX_BIN"),
            (TabKind::Gemini, "gemini-bin", "gemini-arg", "KOMMAND0_GEMINI_BIN"),
            (TabKind::Opencode, "opencode-bin", "opencode-arg", "KOMMAND0_OPENCODE_BIN"),
            (TabKind::Pi, "pi-bin", "pi-arg", "KOMMAND0_PI_BIN"),
        ] {
            assert_eq!(kind.config_bin(&cfg), Some(bin), "{kind:?} reads its own bin field");
            assert_eq!(kind.config_args(&cfg), &[arg.to_string()], "{kind:?} reads its own args field");
            assert_eq!(kind.bin_env(), env, "{kind:?} names its own env override");
        }
    }

    #[tokio::test]
    async fn prefix_a_and_w_open_the_add_modals_over_the_pane() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.focus = Focus::Embedded;
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);

        handle_key(&mut app, ctrl_a).await.unwrap();
        press(&mut app, KeyCode::Char('w')).await;
        match &app.modal {
            modal::ModalState::AddWorkspace { repo_id, .. } => assert_eq!(repo_id, "r1"),
            _ => panic!("Ctrl+A w opens the add-workspace modal for the shown workspace's repo"),
        }
        assert_eq!(app.focus, Focus::Embedded, "the modal opens over the pane");
        // Typing now goes to the modal, not the pane.
        press(&mut app, KeyCode::Char('n')).await;
        match &app.modal {
            modal::ModalState::AddWorkspace { input, .. } => assert_eq!(input, "n"),
            _ => panic!("the modal stays open while typing"),
        }
        press(&mut app, KeyCode::Esc).await;
        assert!(!app.modal.is_active(), "Esc closes the modal");
        assert_eq!(app.focus, Focus::Embedded, "and leaves the pane focused");

        handle_key(&mut app, ctrl_a).await.unwrap();
        press(&mut app, KeyCode::Char('a')).await;
        assert!(
            matches!(app.modal, modal::ModalState::AddRepo { .. }),
            "Ctrl+A a opens the add-repo modal"
        );
    }

    #[tokio::test]
    async fn rebound_back_to_tree_works_and_the_default_key_is_dead() {
        let mut app = test_app();
        let mut cfg = std::collections::HashMap::new();
        cfg.insert("back-to-tree".to_string(), vec!["ctrl+t".to_string()]);
        let (km, warns) = keymap::KeyMap::build(&cfg);
        assert!(warns.is_empty(), "{warns:?}");
        app.keymap = km;
        app.focus = Focus::Embedded;
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);

        // Ctrl+A then the default `t` no longer leaves the pane (swallowed).
        handle_key(&mut app, ctrl('a')).await.unwrap();
        handle_key(&mut app, key(KeyCode::Char('t'))).await.unwrap();
        assert_eq!(app.focus, Focus::Embedded);
        // Ctrl+A then the rebound chord does.
        handle_key(&mut app, ctrl('a')).await.unwrap();
        handle_key(&mut app, ctrl('t')).await.unwrap();
        assert_eq!(app.focus, Focus::Tree);
    }

    #[tokio::test]
    async fn rebound_quit_works_and_the_default_key_is_dead() {
        let mut app = test_app();
        let mut cfg = std::collections::HashMap::new();
        cfg.insert("quit".to_string(), vec!["ctrl+q".to_string()]);
        let (km, warns) = keymap::KeyMap::build(&cfg);
        assert!(warns.is_empty(), "{warns:?}");
        app.keymap = km;

        // The default `q` no longer quits.
        let out = handle_key(&mut app, key(KeyCode::Char('q'))).await.unwrap();
        assert_eq!(out, KeyOutcome::Continue);
        // The rebound chord does.
        let out = handle_key(&mut app, KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(out, KeyOutcome::Quit);
    }

    #[test]
    fn pick_bin_precedence() {
        // Env wins (tests/e2e rely on this); empty env is ignored.
        assert_eq!(pick_bin(TabKind::Claude, Some("envbin".into()), Some("cfgbin")), "envbin");
        assert_eq!(pick_bin(TabKind::Claude, Some(String::new()), Some("cfgbin")), "cfgbin");
        // No env -> config; nothing -> the kind's tool name.
        assert_eq!(pick_bin(TabKind::Claude, None, Some("cfgbin")), "cfgbin");
        assert_eq!(pick_bin(TabKind::Claude, None, None), "claude");
        assert_eq!(pick_bin(TabKind::Codex, None, None), "codex");
        assert_eq!(pick_bin(TabKind::Gemini, None, None), "gemini");
        assert_eq!(pick_bin(TabKind::Opencode, None, None), "opencode");
        assert_eq!(pick_bin(TabKind::Pi, None, None), "pi");
        // An empty config bin is ignored too (else the spawn would fail on "").
        assert_eq!(pick_bin(TabKind::Claude, None, Some("")), "claude");
        // Shell keeps the same env > config head; its ambient $SHELL then
        // /bin/sh tail stays unasserted (env mutation is unsafe in edition
        // 2024 and racy under the parallel runner).
        assert_eq!(pick_bin(TabKind::Shell, Some("envsh".into()), Some("cfgsh")), "envsh");
        assert_eq!(pick_bin(TabKind::Shell, None, Some("cfgsh")), "cfgsh");
    }

    #[test]
    fn resume_failed_only_for_quick_nonzero_resume() {
        let t = Instant::now();
        let soon = t + Duration::from_millis(500);
        // Resumed pane that died fast with a non-zero code → resume failure.
        assert!(resume_failed(t, true, soon, Some(1)));
        // A clean /exit (code 0) must not be treated as a failure.
        assert!(!resume_failed(t, true, soon, Some(0)));
        // A freshly-created (non-resume) session is never a resume failure.
        assert!(!resume_failed(t, false, soon, Some(1)));
        // Exit past the window (the user used it a while) → not a failure.
        assert!(!resume_failed(t, true, t + Duration::from_millis(3000), Some(1)));
        // Unknown/signal exit (None) → not a failure.
        assert!(!resume_failed(t, true, soon, None));
    }

    fn tab(id: &str, args: &[&str]) -> SessionTab {
        tab_in(id, std::path::Path::new("/tmp"), args)
    }

    fn tab_in(id: &str, dir: &std::path::Path, args: &[&str]) -> SessionTab {
        SessionTab {
            id: id.to_string(),
            pane: pane::Pane::spawn("sh", args, dir, 24, 80).unwrap(),
            was_resume: false,
            spawned: Instant::now(),
            capture_since: None,
            exit_seen: None,
            kind: TabKind::Claude,
        }
    }

    /// Ignores SIGHUP like a Node `claude`, so only the SIGKILL after the grace
    /// ends it; prints its pid for `pane::tests::wait_for_pid`.
    const HUP_IGNORING: &str = "trap '' HUP; echo UP $$ OK; sleep 300";

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    /// The workspace ids of each queued teardown.
    fn queued_teardowns(app: &App) -> Vec<Vec<String>> {
        app.teardowns.iter().map(|(ids, _)| ids.clone()).collect()
    }

    fn ids(s: &WorkspaceSessions) -> Vec<&str> {
        s.tabs.iter().map(|t| t.id.as_str()).collect()
    }

    fn wait_exit(pane: &mut pane::Pane) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while pane.try_wait().is_none() {
            assert!(Instant::now() < deadline, "pane did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Poll until the pane's reader thread finished (EOF = fully drained
    /// grid): after this, a single `reap_embedded` call processes a
    /// capture-kind tab deterministically instead of drain-deferring it.
    fn wait_drained(pane: &pane::Pane) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pane.reader_finished() {
            assert!(Instant::now() < deadline, "pane reader never drained");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Poll until the pane's grid shows `needle`: the reader thread drains
    /// the child's final output asynchronously, so a test that asserts on
    /// exit-time screen contents must wait for the drain, not just the exit.
    fn wait_screen_contains(pane: &pane::Pane, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pane.screen_contents().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "pane never showed {needle:?}:\n{}",
                pane.screen_contents()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn workspace_sessions_navigation_and_close() {
        let mut s = WorkspaceSessions {
            tabs: vec![
                tab("a", &["-c", "sleep 30"]),
                tab("b", &["-c", "sleep 30"]),
                tab("c", &["-c", "sleep 30"]),
            ],
            active: 0,
            last_active: None,
        };
        s.next();
        assert_eq!(s.active, 1);
        s.next();
        s.next();
        assert_eq!(s.active, 0, "next wraps");
        s.prev();
        assert_eq!(s.active, 2, "prev wraps");
        s.select(1);
        assert_eq!(s.active, 1);
        s.select(9);
        assert_eq!(s.active, 1, "out-of-range select is ignored");

        // Close a tab BELOW the active one: the active tab stays the same one.
        // [a,b,c] active=1(b); remove 0(a) -> [b,c] active=0(b).
        assert_eq!(s.remove_tab(0).map(|t| t.id), Some("a".to_string()));
        assert_eq!(ids(&s), vec!["b", "c"]);
        assert_eq!(s.active, 0);
        // Close the active (last) tab: clamp back onto the remaining one.
        s.active = 1;
        assert_eq!(s.remove_tab(1).map(|t| t.id), Some("c".to_string()));
        assert_eq!(ids(&s), vec!["b"]);
        assert_eq!(s.active, 0);
        // Close the final tab -> empty.
        assert_eq!(s.remove_tab(0).map(|t| t.id), Some("b".to_string()));
        assert!(s.tabs.is_empty());
        assert!(s.remove_tab(0).is_none(), "nothing left to remove");
    }

    #[test]
    fn sync_focus_states_composite_targets_the_active_tab_only() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let s = WorkspaceSessions {
            tabs: vec![tab("a", &["-c", "sleep 30"]), tab("b", &["-c", "sleep 30"])],
            active: 0,
            last_active: None,
        };
        s.tabs[0].pane.set_focus_reporting(true);
        s.tabs[1].pane.set_focus_reporting(true);
        app.embedded.insert("w1".to_string(), s);

        // Embedded + terminal focused: only the active tab is "focused".
        app.focus = Focus::Embedded;
        app.terminal_focused = true;
        app.sync_focus_states();
        let s = &app.embedded["w1"];
        assert_eq!(s.tabs[0].pane.focus_sent(), Some(true), "active tab gets focus-in");
        assert_eq!(s.tabs[1].pane.focus_sent(), Some(false), "background tab gets focus-out");

        // Back to the tree: the active tab loses focus too.
        app.focus = Focus::Tree;
        app.sync_focus_states();
        assert_eq!(app.embedded["w1"].tabs[0].pane.focus_sent(), Some(false));

        // Terminal blur while embedded stays unfocused; regaining the
        // terminal restores the active tab.
        app.focus = Focus::Embedded;
        app.terminal_focused = false;
        app.sync_focus_states();
        assert_eq!(app.embedded["w1"].tabs[0].pane.focus_sent(), Some(false));
        app.terminal_focused = true;
        app.sync_focus_states();
        assert_eq!(app.embedded["w1"].tabs[0].pane.focus_sent(), Some(true));
    }

    #[test]
    fn last_active_tab_chord_toggles_and_degrades() {
        let mut s = WorkspaceSessions {
            tabs: vec![
                tab("a", &["-c", "sleep 30"]),
                tab("b", &["-c", "sleep 30"]),
                tab("c", &["-c", "sleep 30"]),
            ],
            active: 0,
            last_active: None,
        };
        // Fresh pane: no history — no-op.
        s.select_last_active();
        assert_eq!(s.active, 0);
        // a -> b, then last-active returns to a, and again toggles back to b.
        s.select(1);
        s.select_last_active();
        assert_eq!(s.tabs[s.active].id, "a", "returns to the tab we left");
        s.select_last_active();
        assert_eq!(s.tabs[s.active].id, "b", "toggles a <-> b");
        // Close the remembered tab: the dangling id degrades to a no-op.
        s.select(2); // now on c; last_active = b
        let b_idx = s.tabs.iter().position(|t| t.id == "b").unwrap();
        assert_eq!(s.remove_tab(b_idx).map(|t| t.id), Some("b".to_string()));
        s.select_last_active();
        assert_eq!(s.tabs[s.active].id, "c", "closed last-active tab: no-op");
    }

    use ratatui::crossterm::event::{MouseButton, MouseEventKind};

    fn m(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    /// `m` with SHIFT held: the shift+wheel tab-switch gesture.
    fn ms(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::SHIFT }
    }

    /// Back-date the trackpad drift/cooldown stamps so the next wheel tick
    /// reads as a fresh gesture — tests fire ticks far faster than fingers.
    /// (`checked_sub` can only fail right after boot; `None` = expired too.)
    fn expire_wheel_windows(app: &mut App) {
        let past = Instant::now().checked_sub(Duration::from_secs(60));
        app.last_vscroll_at = past;
        app.last_tab_switch_at = past;
    }

    /// App with workspace w1 selected and one embedded tab running `cmd`;
    /// right pane at (30,0) 70x30 → content cells start at screen (31, 2).
    fn app_with_pane(cmd: &str) -> App {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 30);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("a", &["-c", cmd])],
                active: 0,
                last_active: None,
            },
        );
        app
    }

    #[test]
    fn pane_drag_selects_and_copies_for_non_mouse_child() {
        let mut app = app_with_pane("printf 'HELLO WORLD'; sleep 30");
        let deadline = Instant::now() + Duration::from_secs(3);
        // Poll for the END of the line: the later assertions need the whole
        // of "HELLO WORLD" on screen, and a split PTY chunk could deliver
        // "HELLO" first.
        while !app.embedded["w1"].tabs[0].pane.screen_contents().contains("WORLD") {
            assert!(Instant::now() < deadline, "stub never printed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out: Vec<u8> = Vec::new();
        // Down at screen (31, 2) = pane cell (row 0, col 0) — the (col, row)
        // → (row, col) swap; expectations written in (row, col).
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Left), 31, 2),
            &mut out
        ));
        assert_eq!(app.focus, Focus::Embedded, "down focuses the pane");
        let sel = app.pane_selection.expect("anchored");
        assert_eq!(sel.anchor, (0, 0), "(row, col) convention");
        assert!(sel.dragging);
        // Drag to screen (35, 2) = cell (0, 4): inclusive head over "HELLO".
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Drag(MouseButton::Left), 35, 2),
            &mut out
        ));
        assert_eq!(app.pane_selection.unwrap().head, (0, 4));
        assert!(out.is_empty(), "no copy before release");
        // Up: OSC 52 copy of exactly the dragged cells.
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Up(MouseButton::Left), 35, 2),
            &mut out
        ));
        assert_eq!(out, pane::encode_osc52_copy("HELLO"), "copied the dragged text");
        let sel = app.pane_selection.expect("highlight persists after Up");
        assert!(!sel.dragging);

        // A drag ending on empty rows below the text: the extraction carries
        // trailing \n per empty row, but the clipboard payload is trimmed
        // (pasting into a shell would otherwise execute the line).
        let mut out: Vec<u8> = Vec::new();
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Left), 31, 2),
            &mut out
        ));
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Drag(MouseButton::Left), 35, 4),
            &mut out
        ));
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Up(MouseButton::Left), 35, 4),
            &mut out
        ));
        assert_eq!(
            out,
            pane::encode_osc52_copy("HELLO WORLD"),
            "trailing empty rows trimmed from the payload"
        );
    }

    #[test]
    fn pane_drag_forwards_untouched_for_mouse_mode_child() {
        let mut app = app_with_pane("printf '\\033[?1002hM'; sleep 30");
        wait_wants_mouse(&app);
        let mut out: Vec<u8> = Vec::new();
        assert!(
            !mouse::handle_selection(
                &mut app,
                m(MouseEventKind::Down(MouseButton::Left), 31, 2),
                &mut out
            ),
            "mouse-mode child: not consumed — routes/forwards exactly as today"
        );
        assert!(app.pane_selection.is_none());
        assert!(out.is_empty());
    }

    #[test]
    fn click_without_drag_copies_nothing() {
        let mut app = app_with_pane("printf X; sleep 30");
        let mut out: Vec<u8> = Vec::new();
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Left), 31, 2),
            &mut out
        ));
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Up(MouseButton::Left), 31, 2),
            &mut out
        ));
        assert!(out.is_empty(), "plain click never touches the clipboard");
        assert!(app.pane_selection.is_none(), "no lingering highlight");
        assert_eq!(app.focus, Focus::Embedded, "click-to-focus preserved");
    }

    #[test]
    fn drag_over_empty_rows_copies_nothing() {
        // The trim guard is all that prevents emitting `\x1b]52;c;\x07`,
        // which would CLEAR the user's clipboard.
        let mut app = app_with_pane("printf 'HELLO WORLD'; sleep 30");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !app.embedded["w1"].tabs[0].pane.screen_contents().contains("WORLD") {
            assert!(Instant::now() < deadline, "stub never printed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out: Vec<u8> = Vec::new();
        // Down at screen (31, 12) = pane cell (row 10, col 0) — an ASYMMETRIC
        // anchor, so a (col, row) transposition at the Down site cannot pass.
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Left), 31, 12),
            &mut out
        ));
        assert_eq!(app.pane_selection.unwrap().anchor, (10, 0), "asymmetric (row, col) anchor");
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Drag(MouseButton::Left), 35, 14),
            &mut out
        ));
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Up(MouseButton::Left), 35, 14),
            &mut out
        ));
        assert!(out.is_empty(), "empty-rows selection trims to nothing: no OSC 52 at all");
        let sel = app.pane_selection.expect("trimmed-to-empty keeps the highlight");
        assert!(!sel.dragging);
    }

    #[test]
    fn down_outside_pane_clears_lingering_highlight() {
        let mut app = app_with_pane("printf X; sleep 30");
        // A Left Down on the tree clears a lingering highlight and routes on.
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (0, 3), dragging: false });
        let mut out: Vec<u8> = Vec::new();
        assert!(
            !mouse::handle_selection(
                &mut app,
                m(MouseEventKind::Down(MouseButton::Left), 5, 5),
                &mut out
            ),
            "tree click is not consumed"
        );
        assert!(app.pane_selection.is_none(), "clear-on-mouse-down is unconditional");
        // A non-left Down clears too (and never anchors).
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (0, 3), dragging: false });
        assert!(!mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Middle), 31, 2),
            &mut out
        ));
        assert!(app.pane_selection.is_none(), "middle-button down clears");
        assert!(out.is_empty());
    }

    #[test]
    fn scroll_mid_drag_ends_grab_and_routes_on() {
        let mut app = app_with_pane("printf X; sleep 30");
        let mut out: Vec<u8> = Vec::new();
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Down(MouseButton::Left), 31, 2),
            &mut out
        ));
        assert!(mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Drag(MouseButton::Left), 35, 2),
            &mut out
        ));
        // A stray wheel event ends the grab and is NOT consumed.
        assert!(!mouse::handle_selection(&mut app, m(MouseEventKind::ScrollUp, 35, 2), &mut out));
        let sel = app.pane_selection.expect("highlight survives the stray event");
        assert!(!sel.dragging, "the grab ended");
        // With the grab gone, a further Drag routes normally (not consumed).
        assert!(!mouse::handle_selection(
            &mut app,
            m(MouseEventKind::Drag(MouseButton::Left), 40, 2),
            &mut out
        ));
        assert!(out.is_empty(), "nothing was ever copied");
    }

    /// Poll until the child has enabled mouse reporting (the reader thread
    /// applies the `?100xh` opt-in asynchronously).
    fn wait_wants_mouse(app: &App) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !app.embedded["w1"].tabs[0].pane.wants_mouse() {
            assert!(Instant::now() < deadline, "child never enabled mouse mode");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn scroll_over_content_without_a_session_is_a_noop() {
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 30);
        let before = app.selected_index;
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollDown, 50, 10));
        assert_eq!(app.focus, Focus::Tree, "no pane: focus stays on the tree");
        assert_eq!(app.selected_index, before, "tree selection unchanged");
    }

    #[test]
    fn scroll_over_content_with_mouseless_child_sends_nothing() {
        // The forward branch is taken; for a mouse-less child send_mouse
        // consumes the wheel LOCALLY (scrolls the pane's view), so no bytes
        // reach the child. ScrollDown at offset 0 is a view no-op; the pin
        // here is that nothing is written to the child's stdin.
        let mut app = app_with_pane("sleep 30");
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollDown, 50, 10));
        assert!(app.embedded["w1"].tabs[0].pane.last_input_at().is_none());
        assert_eq!(app.focus, Focus::Tree);
    }

    #[test]
    fn hover_scroll_forwards_to_pane_without_focusing() {
        let mut app = app_with_pane("printf '\\033[?1000h'; sleep 30");
        wait_wants_mouse(&app);
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        let before = app.selected_index;
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollDown, 50, 10));
        assert!(
            app.embedded["w1"].tabs[0].pane.last_input_at().is_some(),
            "the wheel tick reached the child"
        );
        assert_eq!(app.focus, Focus::Tree, "hover-scroll must not steal focus");
        assert_eq!(app.selected_index, before, "tree selection unchanged");
    }

    #[test]
    fn scroll_over_tree_navigates_even_with_mousey_pane() {
        // Tree priority: the wheel over the tree keeps navigating rows even
        // while a mouse-mode pane is live; nothing leaks to the child.
        let mut app = app_with_pane("printf '\\033[?1000h'; sleep 30");
        wait_wants_mouse(&app);
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        let before = app.selected_index;
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollUp, 5, 3));
        assert_ne!(app.selected_index, before, "tree scroll still navigates");
        assert!(app.embedded["w1"].tabs[0].pane.last_input_at().is_none());
    }

    #[test]
    fn scroll_on_pane_border_forwards_nothing() {
        // (30, 5) is the right pane's left border: translate_mouse rejects it,
        // so even a mouse-mode child receives nothing.
        let mut app = app_with_pane("printf '\\033[?1000h'; sleep 30");
        wait_wants_mouse(&app);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollUp, 30, 5));
        assert!(app.embedded["w1"].tabs[0].pane.last_input_at().is_none());
    }

    #[test]
    fn hover_tilt_switches_tabs_with_wrap() {
        let mut app = app_with_pane("sleep 30");
        let s = app.embedded.get_mut("w1").unwrap();
        s.tabs.push(tab("b", &["-c", "sleep 30"]));
        s.tabs.push(tab("c", &["-c", "sleep 30"]));
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (0, 3), dragging: false });
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 1, "tilt right = next tab");
        assert_eq!(app.focus, Focus::Tree, "the hover gesture must not steal focus");
        assert!(app.pane_selection.is_none(), "a tab switch drops the highlight");
        // The wheel switch went through switch_to, so Ctrl+A l returns to the
        // tab we left, exactly like the key route.
        app.embedded.get_mut("w1").unwrap().select_last_active();
        assert_eq!(app.embedded["w1"].active, 0, "last-active bookkeeping holds");
        expire_wheel_windows(&mut app);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollLeft, 50, 10));
        assert_eq!(app.embedded["w1"].active, 2, "tilt left = prev, wrapping at the start");
        expire_wheel_windows(&mut app);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 0, "next wraps at the end");
    }

    #[test]
    fn tilt_during_vertical_scroll_is_drift_not_a_switch() {
        // A trackpad can't scroll purely vertically: a tilt tick arriving
        // right after a vertical one is finger drift, not a gesture.
        let mut app = app_with_pane("sleep 30");
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", "sleep 30"]));
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollDown, 50, 10));
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 0, "mid-vscroll tilt must not flip tabs");
        // The same tilt once the window has passed is deliberate again.
        expire_wheel_windows(&mut app);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 1, "a quiet-period tilt still switches");
    }

    #[test]
    fn tilt_stream_switches_once_per_cooldown() {
        // A trackpad swipe emits a tick stream; without a cooldown one swipe
        // would spin through every tab (with wrap).
        let mut app = app_with_pane("sleep 30");
        let s = app.embedded.get_mut("w1").unwrap();
        s.tabs.push(tab("b", &["-c", "sleep 30"]));
        s.tabs.push(tab("c", &["-c", "sleep 30"]));
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 1, "one swipe = one switch");
        expire_wheel_windows(&mut app);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 2, "the next swipe advances again");
    }

    #[test]
    fn hover_shift_wheel_switches_instead_of_forwarding() {
        // Tab a is a mouse-mode child: without the gesture a shifted wheel at
        // a content cell would hover-forward to it. Pins the one deliberately
        // removed behavior (a shifted wheel no longer hover-forwards to a
        // mouse-mode child) AND re-pins that the unmodified wheel still
        // forwards. Three tabs, not two: with two, next and prev are congruent
        // mod 2 and a shift-arm direction swap would pass unnoticed.
        let mut app = app_with_pane("printf '\\033[?1000h'; sleep 30");
        wait_wants_mouse(&app);
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", "sleep 30"]));
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("c", &["-c", "sleep 30"]));
        mouse::handle_mouse(&mut app, ms(MouseEventKind::ScrollDown, 50, 10));
        assert_eq!(app.embedded["w1"].active, 1, "shift+down = next tab");
        assert!(
            app.embedded["w1"].tabs[0].pane.last_input_at().is_none(),
            "the shifted wheel was intercepted, not forwarded"
        );
        expire_wheel_windows(&mut app);
        mouse::handle_mouse(&mut app, ms(MouseEventKind::ScrollUp, 50, 10));
        assert_eq!(app.embedded["w1"].active, 0, "shift+up = prev tab");
        assert!(app.embedded["w1"].tabs[0].pane.last_input_at().is_none());
        // Control half: the unmodified wheel still hover-forwards to the child.
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollDown, 50, 10));
        assert!(
            app.embedded["w1"].tabs[0].pane.last_input_at().is_some(),
            "the unmodified vertical wheel still forwards to the content"
        );
    }

    #[test]
    fn gesture_outside_right_pane_is_inert() {
        let mut app = app_with_pane("sleep 30");
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", "sleep 30"]));
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 5, 3)); // tree pane
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 35)); // below both panes
        assert_eq!(app.embedded["w1"].active, 0, "a tilt outside the right pane never flips tabs");
    }

    #[test]
    fn shift_scroll_over_tree_still_navigates() {
        let mut app = app_with_pane("sleep 30");
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", "sleep 30"]));
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        let before = app.selected_index;
        mouse::handle_mouse(&mut app, ms(MouseEventKind::ScrollUp, 5, 3));
        assert_ne!(app.selected_index, before, "shift+wheel over the tree still navigates");
        mouse::handle_mouse(&mut app, ms(MouseEventKind::ScrollDown, 5, 3));
        assert_eq!(app.selected_index, before, "both shifted directions navigate");
        assert_eq!(app.embedded["w1"].active, 0, "tree-area shift never flips tabs");
    }

    #[test]
    fn focused_tilt_intercepts_before_child() {
        let mut app = app_with_pane("printf '\\033[?1000h'; sleep 30");
        wait_wants_mouse(&app);
        app.embedded.get_mut("w1").unwrap().tabs.push(tab("b", &["-c", "sleep 30"]));
        app.focus = Focus::Embedded;
        app.prefix_armed = true; // a half-typed Ctrl+A, mid-gesture
        // (50, 10) is a CONTENT cell (row >= y+2): a forwarded event would
        // pass translate_mouse, so a None below proves interception, not
        // strip/border rejection.
        app.handle_embedded_mouse(m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 1, "focused tilt switches tabs");
        assert!(
            app.embedded["w1"].tabs[0].pane.last_input_at().is_none(),
            "the tilt was intercepted before the mouse-mode child"
        );
        assert!(!app.prefix_armed, "a tab switch drops the half-typed prefix");
        expire_wheel_windows(&mut app);
        app.handle_embedded_mouse(ms(MouseEventKind::ScrollDown, 50, 10));
        assert_eq!(app.embedded["w1"].active, 0, "focused shift+down = next, wrapping");
        assert!(app.embedded["w1"].tabs[0].pane.last_input_at().is_none());
    }

    #[test]
    fn single_tab_wheel_keeps_last_active_none() {
        let mut app = app_with_pane("sleep 30");
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.embedded["w1"].active, 0);
        assert!(
            app.embedded["w1"].last_active.is_none(),
            "a single-tab wheel must not clobber Ctrl+A l history"
        );
    }

    #[test]
    fn wheel_with_no_sessions_is_safe() {
        // The horizontal sibling of scroll_over_content_without_a_session_is_a_noop.
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.pane_areas.tree = ratatui::layout::Rect::new(0, 0, 30, 8);
        app.right_pane_area = ratatui::layout::Rect::new(30, 0, 70, 30);
        let before = app.selected_index;
        mouse::handle_mouse(&mut app, m(MouseEventKind::ScrollRight, 50, 10));
        assert_eq!(app.focus, Focus::Tree, "no sessions: focus untouched");
        assert_eq!(app.selected_index, before, "tree selection unchanged");
    }

    #[test]
    fn reap_clears_pane_selection() {
        let mut app = test_app(); // has workspace "w1"
        let mut s = WorkspaceSessions {
            tabs: vec![tab("a", &["-c", "sleep 30"])],
            active: 0,
            last_active: None,
        };
        s.tabs[0].pane.kill();
        wait_exit(&mut s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (1, 2), dragging: false });
        app.reap_embedded(Instant::now());
        assert!(app.pane_selection.is_none(), "a reaped tab clears the highlight");
    }

    #[tokio::test]
    async fn key_clears_pane_selection() {
        let mut app = test_app();
        app.pane_selection =
            Some(mouse::PaneSelection { anchor: (0, 0), head: (0, 3), dragging: false });
        press(&mut app, KeyCode::Char('j')).await;
        assert!(app.pane_selection.is_none(), "any key dismisses the highlight");
    }

    #[test]
    fn reap_drops_exited_tab_and_keeps_active_by_identity() {
        // On "b" the index alone would slide onto "c" once "a" is gone.
        for (active, active_id) in [(2, "c"), (1, "b")] {
            let mut app = test_app(); // has workspace "w1"
            let mut s = WorkspaceSessions {
                tabs: vec![
                    tab("a", &["-c", "sleep 30"]),
                    tab("b", &["-c", "sleep 30"]),
                    tab("c", &["-c", "sleep 30"]),
                ],
                active,
                last_active: None,
            };
            s.tabs[0].pane.kill(); // a non-active tab exits
            wait_exit(&mut s.tabs[0].pane);
            app.embedded.insert("w1".to_string(), s);

            app.reap_embedded(Instant::now());
            let s = &app.embedded["w1"];
            assert_eq!(ids(s), vec!["b", "c"], "exited tab a dropped");
            assert_eq!(s.tabs[s.active].id, active_id, "active stays on {active_id} by identity");
        }
    }

    #[tokio::test]
    async fn embed_error_banner_renders_over_a_live_pane() {
        // The detail-pane error surface is unreachable while embedded; the error
        // must show in the embedded view (here, the bottom border banner).
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        // tree: [Repo alpha, Workspace ws-one (w1), Repo beta]; select w1.
        app.selected_index = 1;
        let s = WorkspaceSessions {
            tabs: vec![tab("a", &["-c", "sleep 30"])],
            active: 0,
            last_active: None,
        };
        app.embedded.insert("w1".to_string(), s);
        app.focus = Focus::Embedded;
        app.embed_error = Some(("w1".to_string(), "BOOM-ERR".to_string()));

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("BOOM-ERR"),
            "error banner should render over the embedded pane:\n{text}"
        );
    }

    #[test]
    fn reap_resume_failure_affects_only_the_failed_tab() {
        // A resume failure must only ever touch the tab that failed: the gone id
        // is forgotten and a healthy sibling is never collateral. The in-place
        // heal itself (spawning a fresh session into the slot) is covered
        // end-to-end by the `stale_resume_auto_heals_to_a_fresh_session` e2e,
        // which can guarantee a real bin in a real cwd; here the fresh spawn's
        // success is environment-dependent, so we assert only what holds in both
        // the healed and the drop-fallback branch.
        let mut app = test_app();
        app.state.add_embedded_session("w1", "a");
        app.state.add_embedded_session("w1", "b");
        // "a" is a resume that exits non-zero at once (its session was purged);
        // "b" is a healthy resumed session that keeps running.
        let mut s = WorkspaceSessions {
            tabs: vec![
                SessionTab {
                    id: "a".to_string(),
                    pane: pane::Pane::spawn(
                        "sh",
                        &["-c", "exit 1"],
                        std::path::Path::new("/tmp"),
                        24,
                        80,
                    )
                    .unwrap(),
                    was_resume: true,
                    spawned: Instant::now(),
                    capture_since: None,
                    exit_seen: None,
                    kind: TabKind::Claude,
                },
                tab("b", &["-c", "sleep 30"]),
            ],
            active: 0,
            last_active: None,
        };
        s.tabs[1].was_resume = true;
        wait_exit(&mut s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());
        // "a" is always forgotten; "b" is always preserved (never collateral).
        let persisted = app.state.embedded_session_ids("w1");
        assert!(persisted.contains(&"b".to_string()), "healthy id kept: {persisted:?}");
        assert!(!persisted.contains(&"a".to_string()), "gone id forgotten: {persisted:?}");

        let s = &app.embedded["w1"];
        let tab_ids = ids(s);
        assert!(tab_ids.contains(&"b"), "healthy tab kept: {tab_ids:?}");
        assert!(!tab_ids.contains(&"a"), "failed tab gone (healed or dropped): {tab_ids:?}");
        assert!(s.active < s.tabs.len(), "active stays in range");
    }

    #[tokio::test]
    async fn heal_resume_keeps_the_tab_position_in_persisted_order() {
        // The heal replaces the runtime tab in its slot; the persisted entry must
        // stay in the SAME slot too, or the row reopens out of order next time.
        let mut app = test_app();
        app.config.claude_bin = Some("sh".to_string()); // the fresh spawn must succeed
        for id in ["a", "b", "c"] {
            app.state.add_embedded_session("w1", id);
        }
        app.state.set_embedded_session_title("w1", "b", "build");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![
                    tab("a", &["-c", "sleep 30"]),
                    tab("b", &["-c", "sleep 30"]),
                    tab("c", &["-c", "sleep 30"]),
                ],
                active: 0,
                last_active: None,
            },
        );

        assert!(
            app.heal_resume(TabKind::Claude, "w1", "b", "/tmp", Instant::now()),
            "fresh spawn succeeded"
        );
        assert_eq!(
            queued_teardowns(&app),
            [vec!["w1".to_string()]],
            "the replaced tab dies off the loop"
        );

        let persisted = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(persisted.len(), 3, "still three entries: {persisted:?}");
        assert_eq!(persisted[0], "a");
        assert_eq!(persisted[2], "c");
        let new_id = &persisted[1];
        assert_ne!(new_id.as_str(), "b", "the gone id was replaced, in its own slot");
        assert_eq!(app.state.embedded_session_title("w1", "b"), None, "b's title is gone");
        assert_eq!(
            app.state.embedded_session_title("w1", new_id),
            Some("build"),
            "the replacement carries b's title"
        );
    }

    #[tokio::test]
    async fn heal_respawns_the_same_kind_not_claude() {
        let mut app = test_app();
        // Pin the bin: the heal's fresh spawn must never launch a real
        // `gemini` (present on dev machines, absent on CI).
        app.config.gemini_bin = Some("sh".to_string());
        app.state.add_embedded_session("w1", "gemini:g1");
        let mut g = tab("gemini:g1", &["-c", "sleep 30"]);
        g.kind = TabKind::Gemini;
        g.was_resume = true;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![g], active: 0, last_active: None },
        );

        assert!(
            app.heal_resume(TabKind::Gemini, "w1", "gemini:g1", "/tmp", Instant::now()),
            "fresh spawn succeeded"
        );

        let s = &app.embedded["w1"];
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].kind, TabKind::Gemini, "heal respawns the same kind, not claude");
        let persisted = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(persisted.len(), 1);
        assert!(
            persisted[0].starts_with("gemini:"),
            "the fresh id keeps the kind prefix: {persisted:?}"
        );
        assert_ne!(persisted[0], "gemini:g1", "the gone id was replaced");
        assert_eq!(s.tabs[0].id, persisted[0], "runtime tab carries the fresh id");
        let (_, msg) = app.embed_error.as_ref().expect("heal banner set");
        assert!(msg.contains("gemini"), "banner names the kind: {msg}");
        assert!(
            !msg.contains("~/.claude/projects"),
            "the claude-store parenthetical is claude-only: {msg}"
        );
    }

    #[test]
    fn reap_heals_a_failed_gemini_resume_as_gemini() {
        // Through reap_embedded, not heal_resume directly: pins that the reap
        // hands the exited tab's KIND to the heal (a hardcoded TabKind::Claude
        // there would respawn claude in the gemini slot and pass every other
        // test).
        let mut app = test_app();
        // Pin the bin: the heal's fresh spawn must never launch a real
        // `gemini` (present on dev machines, absent on CI).
        app.config.gemini_bin = Some("sh".to_string());
        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == "w1") {
            w.working_dir = "/tmp".into();
        }
        app.state.add_embedded_session("w1", "gemini:gm-1");
        let mut g = tab("gemini:gm-1", &["-c", "exit 1"]); // a resume that failed fast
        g.kind = TabKind::Gemini;
        g.was_resume = true;
        let mut s = WorkspaceSessions { tabs: vec![g], active: 0, last_active: None };
        wait_exit(&mut s.tabs[0].pane);
        app.embedded.insert("w1".to_string(), s);

        app.reap_embedded(Instant::now());

        let s = &app.embedded["w1"];
        assert_eq!(s.tabs.len(), 1, "healed in place, not dropped");
        assert_eq!(s.tabs[0].kind, TabKind::Gemini, "the reap passes the tab's kind to the heal");
        let persisted = app.state.embedded_session_ids("w1").to_vec();
        assert_eq!(persisted.len(), 1, "one fresh entry: {persisted:?}");
        assert!(
            persisted[0].starts_with("gemini:"),
            "the fresh entry keeps the kind prefix: {persisted:?}"
        );
        assert_ne!(persisted[0], "gemini:gm-1", "the gone id was replaced");
    }

    #[test]
    fn resume_miss_scan_ignores_non_claude_kinds() {
        // The resume-miss marker is claude's text: a gemini tab printing it
        // (plus its own id) must survive past the scan stride (the gate also
        // skips full-grid serialization of non-claude panes). A regression
        // would false-heal the healthy gemini tab below.
        let mut app = test_app();
        app.config.gemini_bin = Some("sh".to_string());
        // Spawned only if the kind gate regresses (resume_missed heals as
        // Claude); keeps that failing run off the real claude binary.
        app.config.claude_bin = Some("sh".to_string());
        let mut g = tab(
            "gemini:gm-1",
            &["-c", &format!("printf '{RESUME_MISS_MARKER} gemini:gm-1'; sleep 30")],
        );
        g.kind = TabKind::Gemini;
        g.was_resume = true;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![g], active: 0, last_active: None },
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while !app.embedded["w1"].tabs[0].pane.screen_contents().contains(RESUME_MISS_MARKER) {
            assert!(Instant::now() < deadline, "pane never showed the miss marker");
            std::thread::sleep(Duration::from_millis(20));
        }
        let t = Instant::now();
        app.last_resume_scan = t;
        // Past the stride: the scan runs, but only for claude tabs.
        app.reap_embedded(t + RESUME_MISS_SCAN_EVERY);
        assert!(
            ids(&app.embedded["w1"]).contains(&"gemini:gm-1"),
            "a gemini tab survives the claude-only miss scan"
        );
    }

    #[test]
    fn resume_miss_scan_is_paced_not_per_tick() {
        // The miss scan serializes the pane grid under the reader's parser
        // mutex, so it must run on the RESUME_MISS_SCAN_EVERY stride, not
        // every 50ms tick (exit reaping is untouched by the pacing).
        let mut app = test_app();
        let mut s = WorkspaceSessions {
            tabs: vec![tab("a", &["-c", &format!("printf '{RESUME_MISS_MARKER} a'; sleep 30")])],
            active: 0,
            last_active: None,
        };
        s.tabs[0].was_resume = true;
        app.embedded.insert("w1".to_string(), s);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !app.embedded["w1"].tabs[0].pane.screen_contents().contains(RESUME_MISS_MARKER) {
            assert!(Instant::now() < deadline, "pane never showed the miss marker");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Pin the stride start so the poll above can't eat the window.
        let t = Instant::now();
        app.last_resume_scan = t;
        app.reap_embedded(t);
        assert!(
            ids(&app.embedded["w1"]).contains(&"a"),
            "within the stride the screen is not scanned, the missed tab survives"
        );
        // At exactly the stride boundary the scan runs and the miss is
        // healed (fresh id) or dropped; either way "a" is gone.
        app.reap_embedded(t + RESUME_MISS_SCAN_EVERY);
        let gone = app.embedded.get("w1").map(|s| !ids(s).contains(&"a")).unwrap_or(true);
        assert!(gone, "past the stride the scan heals/drops the missed resume");
        assert_eq!(
            queued_teardowns(&app),
            [vec!["w1".to_string()]],
            "the live missed tab dies off the loop"
        );
    }

    #[tokio::test]
    async fn ctrl_a_r_renames_active_tab_and_empty_clears() {
        let mut app = test_app();
        // Select the workspace row and give it one live embedded session tab.
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.state.add_embedded_session("w1", "sess-1");
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions {
                tabs: vec![tab("sess-1", &["-c", "sleep 30"])],
                active: 0,
                last_active: None,
            },
        );
        app.focus = Focus::Embedded;

        // Ctrl+A r opens the rename modal; typing goes to it (not claude) because
        // the embedded block yields once a modal is active.
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        press(&mut app, KeyCode::Char('r')).await;
        assert!(app.modal.is_active(), "rename modal opened");
        for c in "auth".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;
        assert!(!app.modal.is_active(), "modal closed on submit");
        assert_eq!(app.state.embedded_session_title("w1", "sess-1"), Some("auth"));
        // The typed name went to the modal, not the pane behind it.
        let pane_text = app.embedded["w1"].tabs[0].pane.screen_contents();
        assert!(!pane_text.contains("auth"), "rename input must not leak to claude");

        // The title renders in the tab strip.
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        assert!(
            buffer_text(&terminal).contains("auth"),
            "tab strip shows the title"
        );

        // Reopening prefills the current name; clearing it resets to the number.
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        press(&mut app, KeyCode::Char('r')).await;
        match &app.modal {
            modal::ModalState::RenameSession { input, .. } => assert_eq!(input, "auth"),
            _ => panic!("expected the rename modal prefilled with the current title"),
        }
        for _ in 0..4 {
            press(&mut app, KeyCode::Backspace).await;
        }
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.state.embedded_session_title("w1", "sess-1"), None);
    }

    #[tokio::test]
    async fn shell_tabs_can_be_renamed_and_title_persists() {
        // Shell tabs have stable persisted ids now, so the old "can't be
        // renamed" guard is gone and the rename pipeline is kind-agnostic.
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.state.add_embedded_session("w1", "shell:s1");
        let mut sh = tab("shell:s1", &["-c", "sleep 30"]);
        sh.kind = TabKind::Shell;
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![sh], active: 0, last_active: None },
        );
        app.focus = Focus::Embedded;

        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        press(&mut app, KeyCode::Char('r')).await;
        assert!(app.modal.is_active(), "the rename modal opens for a shell tab");
        assert!(app.embed_error.is_none(), "no 'Shell tabs can't be renamed.' error");
        for c in "build".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;
        assert_eq!(app.state.embedded_session_title("w1", "shell:s1"), Some("build"));
    }

    #[tokio::test]
    async fn renders_help_overlay_after_question_mark() {
        let mut app = test_app();
        press(&mut app, KeyCode::Char('?')).await;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("Help"), "help overlay should render:\n{text}");
        assert!(
            text.contains("Move down"),
            "help should list bindings from the keymap:\n{text}"
        );
        // The embedded section sits below the fold at 30 rows — render taller
        // to bring it into the popup.
        let mut tall = Terminal::new(TestBackend::new(100, 80)).unwrap();
        tall.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&tall);
        assert!(
            text.contains("Alt+Enter"),
            "help should document the newline chord for embedded sessions:\n{text}"
        );
        assert!(
            text.contains("Ctrl+]"),
            "help should document the prefix-less way back to the tree:\n{text}"
        );
    }

    #[tokio::test]
    async fn help_overlay_follows_a_pane_rebind() {
        // The post-prefix rows come from the keymap, not a fixed table: a
        // rebind shows up and the default it replaced is gone. 100 rows so the
        // whole embedded section fits the popup.
        let mut app = test_app();
        press(&mut app, KeyCode::Char('?')).await;
        let mut tall = Terminal::new(TestBackend::new(100, 100)).unwrap();
        tall.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&tall);
        assert!(text.contains("Ctrl+A then c"), "help lists the default new-claude key:\n{text}");
        let mut cfg = std::collections::HashMap::new();
        cfg.insert("new-claude".to_string(), vec!["ctrl+n".to_string()]);
        let (km, warns) = keymap::KeyMap::build(&cfg);
        assert!(warns.is_empty(), "{warns:?}");
        app.keymap = km;
        tall.draw(|frame| render::ui(frame, &mut app)).unwrap();
        let text = buffer_text(&tall);
        assert!(text.contains("Ctrl+A then Ctrl+n"), "help follows a pane rebind:\n{text}");
        assert!(!text.contains("Ctrl+A then c"), "the replaced default is gone:\n{text}");
    }

    #[tokio::test]
    async fn adding_a_workspace_from_the_pane_keeps_the_shown_workspace() {
        let mut app = test_app();
        let _repo = add_real_repo(&mut app, "feat");
        // A workspace to be "in", under a name sort where a new "aardvark"
        // lands above it.
        app.modal = add_workspace_modal_for("real", "zeta");
        press(&mut app, KeyCode::Enter).await;
        let zeta_id =
            app.workspaces.iter().find(|w| w.name == "zeta").expect("fixture workspace").id.clone();
        app.state.workspace_sort = kommand0_core::SortMode::NameAsc;
        app.expanded.insert("real".to_string());
        app.rebuild_tree();
        app.select_workspace_row(&zeta_id);
        app.focus = Focus::Embedded;

        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)).await.unwrap();
        press(&mut app, KeyCode::Char('w')).await;
        for c in "aardvark".chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;

        assert!(!app.modal.is_active(), "the modal closed on submit");
        assert!(app.workspaces.iter().any(|w| w.name == "aardvark"), "the workspace was created");
        let row_of = |app: &App, name: &str| {
            app.tree_items
                .iter()
                .position(|n| matches!(n, TreeNode::Workspace { ws, .. } if ws.name == name))
                .unwrap()
        };
        assert!(row_of(&app, "aardvark") < row_of(&app, "zeta"), "the new row lands above the shown one");
        assert_eq!(app.focus, Focus::Embedded, "the pane stays focused");
        assert_eq!(
            app.selected_workspace().map(|w| w.name.as_str()),
            Some("zeta"),
            "the pane still shows the workspace the user was in"
        );
    }

    #[tokio::test]
    async fn adding_a_repo_from_the_pane_keeps_the_shown_workspace() {
        let mut app = test_app();
        app.state.repo_sort = kommand0_core::SortMode::NameAsc;
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        app.focus = Focus::Embedded;
        // A directory whose name sorts above the fixture repos ("alpha", "beta").
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("0-first");
        std::fs::create_dir(&path).unwrap();
        let path = path.to_string_lossy().to_string();

        handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)).await.unwrap();
        press(&mut app, KeyCode::Char('a')).await;
        for c in path.chars() {
            press(&mut app, KeyCode::Char(c)).await;
        }
        press(&mut app, KeyCode::Enter).await;

        assert!(!app.modal.is_active(), "the modal closed on submit");
        assert!(app.state.repos.iter().any(|r| r.name == "0-first"), "the repo was added");
        assert_eq!(tree_repos(&app)[0], "0-first", "the new repo lands above the shown one");
        assert_eq!(app.focus, Focus::Embedded, "the pane stays focused");
        assert_eq!(app.selected_workspace().map(|w| w.id.as_str()), Some("w1"), "the pane still shows w1");
    }

    #[tokio::test]
    async fn prefix_then_a_ctrl_modified_key_is_swallowed() {
        // Ctrl+1 probes the digit arm's `!ctrl` guard (with two tabs, a jump to
        // tab 1 would flip `active`). A legacy terminal reports Ctrl+] as
        // Char('5') with CTRL: like Ctrl+] itself it must fall through to the
        // keymap and resolve to nothing. Ctrl+Q no longer quits: a modified key
        // is its own chord. All are swallowed, prefix consumed.
        let mut app = test_app();
        app.expanded.insert("r1".to_string());
        app.rebuild_tree();
        app.select_workspace_row("w1");
        let first = tab("a", &["-c", "sleep 30"]);
        let second = tab("b", &["-c", "sleep 30"]);
        app.embedded.insert(
            "w1".to_string(),
            WorkspaceSessions { tabs: vec![first, second], active: 1, last_active: None },
        );
        app.focus = Focus::Embedded;
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for c in ['1', '5', ']', 'q'] {
            handle_key(&mut app, ctrl('a')).await.unwrap();
            let out = handle_key(&mut app, ctrl(c)).await.unwrap();
            assert_eq!(out, KeyOutcome::Continue, "Ctrl+{c} after the prefix neither quits nor leaves");
            assert_eq!(app.embedded["w1"].active, 1, "Ctrl+{c} after the prefix must not switch tabs");
            assert_eq!(app.focus, Focus::Embedded, "Ctrl+{c} after the prefix is swallowed");
            assert!(!app.prefix_armed, "the prefix is consumed");
        }
    }

    #[tokio::test]
    async fn quit_from_either_pane_marks_running_sessions_stopped() {
        for from_pane in [false, true] {
            let mut app = test_app();
            app.state.sessions.push(kommand0_core::Session {
                id: "s1".into(),
                workspace_id: "w1".into(),
                claude_session_id: None,
                pid: None,
                status: SessionStatus::Running,
                created_at: 0,
                ended_at: None,
                log_file: "/tmp/s1.log".into(),
            });
            if from_pane {
                app.focus = Focus::Embedded;
                app.prefix_armed = true;
            }
            assert_eq!(press(&mut app, KeyCode::Char('q')).await, KeyOutcome::Quit, "from_pane={from_pane}");
            assert_eq!(app.state.sessions[0].status, SessionStatus::Stopped, "from_pane={from_pane}");
        }
    }
}
