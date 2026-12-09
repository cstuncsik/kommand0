use std::io::{IsTerminal, Write};
use std::os::unix::process::CommandExt; // for Command::process_group

use clap::{Parser, Subcommand, ValueEnum};
use kommand0_core::workspace::format_timestamp;
use kommand0_core::{
    AppState, Cleaned, Config, RepoCleanupItem, Scan, SessionStatus, SortMode, Workspace,
    branch_status, cleanup_merged_workspace, delete_branches, plan_repo_cleanup,
    scan_merged_branches,
};

/// Clap mirror of [`SortMode`]: keeps clap out of the core crate while giving
/// `--help` the possible values. Both derive the same kebab-case names.
#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum SortArg {
    /// The saved hand-arranged order (what `move` edits)
    Manual,
    NameAsc,
    NameDesc,
    AddedAsc,
    AddedDesc,
}

impl From<SortArg> for SortMode {
    fn from(a: SortArg) -> Self {
        match a {
            SortArg::Manual => SortMode::Manual,
            SortArg::NameAsc => SortMode::NameAsc,
            SortArg::NameDesc => SortMode::NameDesc,
            SortArg::AddedAsc => SortMode::AddedAsc,
            SortArg::AddedDesc => SortMode::AddedDesc,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum Direction {
    Up,
    Down,
}

impl Direction {
    fn word(self) -> &'static str {
        match self {
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }

    /// What "can't go further this way" is called, for the no-op message.
    fn edge(self) -> &'static str {
        match self {
            Direction::Up => "first",
            Direction::Down => "last",
        }
    }
}

/// The adjacent index in `direction`, or `None` at either end. Unlike the TUI
/// there is no filter here, so the neighbour is simply the next entry.
fn neighbour(index: usize, direction: Direction, len: usize) -> Option<usize> {
    let next = match direction {
        Direction::Up => index.checked_sub(1)?,
        Direction::Down => index + 1,
    };
    (next < len).then_some(next)
}

#[derive(Parser)]
#[command(name = "kmd", version, about = "Keyboard-first local orchestrator for parallel coding sessions")]
struct Cli {
    /// Run against an isolated profile (own state, config, log, sessions, worktrees)
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage tracked repos
    Repo {
        #[command(subcommand)]
        action: RepoAction,
    },
    /// Manage workspaces
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Manage sessions
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Manage profiles
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
}

#[derive(Subcommand)]
enum ProfileAction {
    /// List profiles
    List,
    /// Rename a profile directory, rewriting workspace/session paths,
    /// repairing git worktree links, and migrating Claude Code session stores
    Rename {
        /// Current profile name
        old: String,
        /// New profile name
        new: String,
    },
    /// Delete a profile: remove its git worktrees, then its directory
    Delete {
        /// Profile name
        name: String,
        /// Skip confirmation; also delete when state.json is corrupt
        /// (worktree cleanup is skipped then)
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum RepoAction {
    /// Add a repo by path
    Add {
        /// Path to the repository directory
        path: String,
    },
    /// List all tracked repos
    List,
    /// Delete a tracked repo and all its workspaces/sessions
    Delete {
        /// Repo reference (name, path, or ID)
        name: String,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Move a repo one place up or down in the saved order
    Move {
        /// Repo reference (name, path, or ID)
        name: String,
        /// Which way to move it
        direction: Direction,
    },
    /// Show or set how repos are ordered (a sort is a view over the saved order)
    Sort {
        /// The mode to switch to; omit to print the current one
        mode: Option<SortArg>,
    },
    /// Delete local branches merged into the default branch (merged kommand0 worktrees too)
    Cleanup {
        /// Repo reference (name, path, or ID)
        name: String,
        /// Print the plan and exit (still fetches the default branch)
        #[arg(long, conflicts_with = "force")]
        dry_run: bool,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum WorkspaceAction {
    /// Create a new workspace
    Create {
        /// Workspace name, or an issue reference (`123`, `#123`, an issue URL),
        /// which is resolved like `--issue`. Auto-generated from the repo or
        /// branch if omitted; pass `--branch`, `--fork` or `--no-worktree` to
        /// force a workspace literally named `123`
        name: Option<String>,
        /// Repo reference (name, path, or ID)
        #[arg(long)]
        repo: String,
        /// Check out an EXISTING branch (local, or a remote `origin/…` ref)
        /// instead of forking a new one
        #[arg(long)]
        branch: Option<String>,
        /// Skip git worktree creation (use repo root as working directory)
        #[arg(long)]
        no_worktree: bool,
        /// Force forking a new branch even if a branch `<name>` exists (the fork
        /// gets a `-2`/`-3` suffix then; skips the existing-branch checkout prompt)
        #[arg(long, conflicts_with_all = ["branch", "no_worktree"])]
        fork: bool,
        /// Create the workspace on the branch GitHub links to an issue (a
        /// number, `#123`, or an issue URL), via `gh issue develop`
        #[arg(long, conflicts_with_all = ["name", "branch", "no_worktree", "fork"])]
        issue: Option<String>,
    },
    /// List workspaces
    List {
        /// Show archived workspaces too
        #[arg(long)]
        all: bool,
        /// Filter by repo reference
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show workspace details
    Show {
        /// Workspace name or ID
        name: String,
    },
    /// Delete a workspace
    Delete {
        /// Workspace name or ID
        name: String,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Archive a workspace (set inactive)
    Archive {
        /// Workspace name or ID
        name: String,
    },
    /// Activate a workspace (set active)
    Activate {
        /// Workspace name or ID
        name: String,
    },
    /// Show git branch/diff status (one workspace, or all)
    Status {
        /// Workspace name or ID (omit for all)
        name: Option<String>,
    },
    /// Remove a merged workspace's worktree and delete its branch
    Cleanup {
        /// Workspace name or ID
        name: String,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Move a workspace one place up or down within its own repo
    Move {
        /// Workspace name or ID
        name: String,
        /// Which way to move it
        direction: Direction,
    },
    /// Show or set how workspaces are ordered within each repo
    Sort {
        /// The mode to switch to; omit to print the current one
        mode: Option<SortArg>,
    },
}

#[derive(Subcommand)]
enum SessionAction {
    /// Start a Claude session in a workspace
    Start {
        /// Workspace name or ID
        workspace: String,
    },
    /// Stop a running session
    Stop {
        /// Workspace name or ID
        workspace: String,
    },
    /// List sessions (optionally for one workspace)
    List {
        /// Only sessions for this workspace (name or ID)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Clear session metadata and log file
    Clear {
        /// Workspace name or ID
        workspace: String,
    },
}

/// Print one `workspace status` table row (looks up live git status).
fn print_status_row(ws: &Workspace) {
    let (branch, ahead, behind, dirty) = match &ws.worktree_path {
        Some(_) => match branch_status(&ws.working_dir) {
            Some(s) => (
                s.branch
                    .clone()
                    .or_else(|| ws.branch_name.clone())
                    .unwrap_or_else(|| "(detached)".into()),
                s.ahead.to_string(),
                s.behind.to_string(),
                if s.dirty { "yes" } else { "no" }.to_string(),
            ),
            None => (
                ws.branch_name.clone().unwrap_or_else(|| "?".into()),
                "-".into(),
                "-".into(),
                "-".into(),
            ),
        },
        None => (
            "(shared checkout)".into(),
            "-".into(),
            "-".into(),
            "-".into(),
        ),
    };
    println!("{:<20} {:<26} {ahead:>6} {behind:>6}  {dirty}", ws.name, branch);
}

/// Interpret the reply to the existing-branch checkout prompt. Case-insensitive
/// and whitespace-trimmed; `n`/`no` fork, everything else (empty Enter, `y`/`yes`,
/// or an unrecognised reply) defaults to checkout — it's non-destructive, so the
/// safe default is yes (deliberately unlike cleanup's destructive `[y/N]`).
fn wants_checkout(answer: &str) -> bool {
    !matches!(answer.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

/// A workspace-cleanup refusal is its reason, then core's notes on lines of
/// their own: the notes go out as warnings, the reason comes back.
fn warn_notes(refusal: &str) -> &str {
    let mut lines = refusal.lines();
    let reason = lines.next().unwrap_or_default();
    for note in lines {
        eprintln!("warning: {note}");
    }
    reason
}

/// Shared gate for the destructive `[y/N]` prompts: refuses (exit 1) when
/// stdin is not a tty, else prints `prompt()` and returns whether the user
/// confirmed with y/Y (anything else cancels). The prompt is lazy so a
/// caller can defer work (the profile-delete preview) until after the tty
/// check, exactly as the inline blocks did. The existing-branch checkout
/// offer stays separate on purpose: it defaults to YES (non-destructive),
/// the opposite polarity.
fn confirm_or_exit(
    action: &str,
    prompt: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        eprintln!("error: refusing to {action} without --force in non-interactive mode");
        std::process::exit(1);
    }
    print!("{} [y/N] ", prompt()?);
    std::io::stdout().flush()?;
    let mut input = String::new();
    stdin.read_line(&mut input)?;
    Ok(matches!(input.trim(), "y" | "Y"))
}

fn main() -> anyhow::Result<()> {
    // Surface core's diagnostics (e.g. a failed worktree removal on delete/
    // cleanup) on stderr — fine for a CLI (no alt-screen to corrupt).
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .try_init();

    let cli = Cli::parse();

    // Resolve + record the profile (--profile, else an inherited
    // KOMMAND0_PROFILE; an invalid name / env conflict aborts) before any
    // state, config, or log access resolves a directory.
    let profile = AppState::init_profile(cli.profile.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
    // Held for the command's duration so a concurrent `profile delete` can't
    // pull this profile's directory out from under us (None under
    // KOMMAND0_STATE_DIR). Taken BEFORE the migration so no delete/rename
    // window opens between the two; creating locks/ cannot trip the
    // migration's idempotence guard, which checks profiles/ only. Profile
    // subcommands are exempt: they never load ambient profile state (list
    // is a readdir; rename/delete take their own exclusive locks on their
    // TARGETS), and kmd's own shared lock on `default` would otherwise
    // self-conflict with `profile rename default x` or make a plain
    // `profile delete <other>` hold an unrelated lock. Exhaustive on
    // purpose: a future subcommand must decide its lock behavior here, at
    // compile time.
    let _profile_lock = match &cli.command {
        Commands::Profile {
            action:
                ProfileAction::List | ProfileAction::Rename { .. } | ProfileAction::Delete { .. },
        } => None,
        Commands::Repo { .. } | Commands::Workspace { .. } | Commands::Session { .. } => {
            kommand0_core::lock::acquire_shared(&profile)?
        }
    };
    AppState::migrate_legacy_profiles()?;

    match cli.command {
        Commands::Repo { action } => match action {
            RepoAction::Add { path } => {
                let mut state = AppState::load()?;
                let entry = state.add_repo(&path)?;
                println!("Added repo: {} ({})", entry.name, entry.path);
            }
            RepoAction::List => {
                let state = AppState::load()?;
                if state.repos.is_empty() {
                    println!("No repos tracked. Use `kmd repo add <path>` to add one.");
                } else {
                    // Same view the TUI tree shows, so `move up` means up here too.
                    let mut repos = state.repos.clone();
                    kommand0_core::sort_repos(&mut repos, state.repo_sort);
                    for repo in &repos {
                        println!("{}  {}  {}", repo.id, repo.name, repo.path);
                    }
                }
            }
            RepoAction::Delete { name, force } => {
                let mut state = AppState::load()?;
                let repo = state.resolve_repo(&name)?.clone();
                let ws_count = state.workspaces.iter().filter(|w| w.repo_id == repo.id).count();

                if !force
                    && !confirm_or_exit("delete", || {
                        Ok(if ws_count > 0 {
                            format!(
                                "Delete repo '{}' and its {} workspace(s)?",
                                repo.name, ws_count
                            )
                        } else {
                            format!("Delete repo '{}'?", repo.name)
                        })
                    })?
                {
                    println!("Cancelled.");
                    return Ok(());
                }

                state.delete_repo(&name)?;
                println!("Deleted repo: {} ({} workspace(s) removed)", repo.name, ws_count);
            }
            RepoAction::Move { name, direction } => {
                let mut state = AppState::load()?;
                let repo = state.resolve_repo(&name)?.clone();
                // Freeze any active sort first, so "up" means up in the order
                // `repo list` just printed rather than in a stale saved one.
                state.materialize_repo_order();
                let from = state
                    .repos
                    .iter()
                    .position(|r| r.id == repo.id)
                    .expect("resolve_repo returned a tracked repo");
                let Some(target) = neighbour(from, direction, state.repos.len()) else {
                    println!("'{}' is already {}.", repo.name, direction.edge());
                    return Ok(());
                };
                let other = state.repos[target].id.clone();
                state.swap_repos(&repo.id, &other);
                state.save()?;
                println!("Moved repo '{}' {}.", repo.name, direction.word());
            }
            RepoAction::Cleanup { name, dry_run, force } => {
                let protected = Config::protected_branches_now().map_err(anyhow::Error::msg)?;
                let mut state = AppState::load()?;
                let baseline = state.clone();
                let repo = state.resolve_repo(&name)?.clone();
                let Scan { verdicts, notes, base } =
                    scan_merged_branches(&repo.path, &protected).map_err(anyhow::Error::msg)?;
                let plan = plan_repo_cleanup(verdicts, &repo.id, &state.workspaces);

                fn ws_of<'a>(state: &'a AppState, id: &str) -> Option<&'a Workspace> {
                    state.workspaces.iter().find(|w| w.id == id)
                }
                for note in &notes {
                    eprintln!("warning: {note}");
                }
                println!("{:<30} ACTION", "BRANCH");
                for item in &plan {
                    let action = match item {
                        RepoCleanupItem::Delete { .. } => "delete".to_string(),
                        RepoCleanupItem::Workspace { ws_id, .. } => format!(
                            "clean up workspace '{}'",
                            ws_of(&state, ws_id).map(|w| w.name.as_str()).unwrap_or("(unknown)")
                        ),
                        RepoCleanupItem::Skip { reason, .. } => format!("skip: {reason}"),
                    };
                    println!("{:<30} {action}", item.branch());
                }
                let actionable =
                    plan.iter().filter(|i| !matches!(i, RepoCleanupItem::Skip { .. })).count();
                if actionable == 0 {
                    println!("Nothing to clean up.");
                    return Ok(());
                }
                if dry_run {
                    return Ok(());
                }
                if !force
                    && !confirm_or_exit("clean up", || {
                        Ok(format!("Clean up {actionable} branch(es) in '{}'?", repo.name))
                    })?
                {
                    println!("Cancelled.");
                    return Ok(());
                }

                let mut failed = 0;
                let deletes = RepoCleanupItem::deletes(&plan);
                match delete_branches(&repo.path, &deletes, &protected, &base) {
                    Ok(results) => {
                        for (branch, result) in results {
                            match result {
                                Ok(()) => println!("Deleted branch: {branch}"),
                                Err(e) => {
                                    failed += 1;
                                    println!("Could not delete branch {branch}: {e}");
                                }
                            }
                        }
                    }
                    Err(e) => {
                        failed += deletes.len();
                        println!("Could not delete branches: {e}");
                    }
                }
                for item in &plan {
                    let RepoCleanupItem::Workspace { ws_id, branch, .. } = item else {
                        continue;
                    };
                    let Some((ws_name, worktree)) = ws_of(&state, ws_id)
                        .and_then(|w| Some((w.name.clone(), w.worktree_path.clone()?)))
                    else {
                        failed += 1;
                        println!("Could not clean up workspace {ws_id}: workspace not found");
                        continue;
                    };
                    match cleanup_merged_workspace(&repo.path, &worktree, branch, &protected) {
                        Ok(Cleaned::Removed) => {
                            // Exact id, never the name: see WorkspaceAction::Cleanup. Merge-saved
                            // against the loaded snapshot: a save by another process during the
                            // fetch (up to 20 s) survives instead of being overwritten.
                            state.remove_workspace(ws_id);
                            state.merge_save(&baseline)?;
                            println!("Cleaned up workspace: {ws_name}");
                        }
                        Ok(Cleaned::Followed { branch: on }) => {
                            state.set_workspace_branch(ws_id, &on);
                            state.merge_save(&baseline)?;
                            println!(
                                "Cleaned up workspace: {ws_name} (branch {branch} is gone; now tracks {on}, worktree kept)"
                            );
                        }
                        Err(e) => {
                            failed += 1;
                            println!("Could not clean up workspace {ws_name}: {}", warn_notes(&e));
                        }
                    }
                }
                if failed > 0 {
                    anyhow::bail!("{failed} item(s) failed");
                }
            }
            RepoAction::Sort { mode } => {
                let mut state = AppState::load()?;
                match mode {
                    Some(mode) => {
                        state.repo_sort = mode.into();
                        state.save()?;
                        println!("Repos now sorted by {}.", state.repo_sort.label());
                    }
                    None => println!("Repos are sorted by {}.", state.repo_sort.label()),
                }
            }
        },
        Commands::Workspace { action } => match action {
            WorkspaceAction::Create { name, repo, branch, no_worktree, fork, issue } => {
                let mut state = AppState::load()?;
                // `--issue`, or a positional that looks like an issue reference.
                // Anything that already says what branch to use suppresses the
                // detection (and the remote write with it): `--branch` names one
                // explicitly, `--fork` means "fork a fresh branch", `--no-worktree`
                // means "no branch at all". In all three the positional is a NAME.
                // An implicitly detected ref has an escape hatch worth naming
                // when it fails, but only for the bare-number shape: `--fork`
                // with a URL positional dies on `validate_new_workspace_name`
                // instead (a workspace name can't contain `/`), so the advice
                // would be wrong. Restricting it also keeps the ref out of the
                // message, which a URL must stay out of: it can carry
                // credentials, and a percent-encoded `user%3Atoken%40` passes
                // the parser's literal-`@` check.
                let hint_ref = issue
                    .is_none()
                    .then_some(name.as_deref())
                    .flatten()
                    .filter(|n| n.trim_start_matches('#').bytes().all(|b| b.is_ascii_digit()))
                    .map(str::to_string);
                let from_issue = issue.or_else(|| {
                    name.clone().filter(|n| {
                        !fork && !no_worktree && branch.is_none() && kommand0_core::is_issue_ref(n)
                    })
                });
                let (name, branch) = match &from_issue {
                    Some(r) => {
                        let repo_path = state.resolve_repo(&repo)?.path.clone();
                        // stderr: this performs a REMOTE WRITE and can take ~60s
                        // worst case (three bounded calls: --list, create, fetch).
                        // The ref is NOT interpolated: a URL can carry
                        // `user:token@`.
                        eprintln!("Resolving issue...");
                        let b = kommand0_core::issue_branch(&repo_path, r)
                            .map_err(|e| match &hint_ref {
                                // The user typed a name, not `--issue`. Say how
                                // to get the old, purely local behaviour back.
                                Some(n) => anyhow::anyhow!(
                                    "{e}\n({n} was read as an issue reference; \
                                     pass --fork for a workspace literally named {n})"
                                ),
                                None => anyhow::Error::msg(e),
                            })?;
                        if b.reused {
                            eprintln!("Using existing linked branch {}", b.branch);
                        } else {
                            eprintln!("Created linked branch {} on origin", b.branch);
                        }
                        // None: the workspace is named after the branch.
                        (None, Some(b.branch))
                    }
                    None => (name, branch),
                };
                let ws = match (branch, no_worktree) {
                    (Some(_), true) => {
                        anyhow::bail!("--branch and --no-worktree can't be combined")
                    }
                    (Some(b), false) => {
                        // A branch only origin has yet (never fetched) is fetched
                        // first; a local hit stays offline. The name is checked
                        // before, so a taken one doesn't wait out a fetch.
                        let repo_path = state.resolve_repo(&repo)?.path.clone();
                        state.resolve_new_workspace(name.as_deref(), &repo, Some(&b))?;
                        if kommand0_core::needs_fetch(&repo_path, &b) {
                            let shown = kommand0_core::origin_branch_name(&b).unwrap_or(&b);
                            eprintln!("Fetching {shown} from origin...");
                            kommand0_core::ensure_branch_fetched(&repo_path, &b)
                                .map_err(anyhow::Error::msg)?;
                        }
                        state.create_workspace_from_branch(name.as_deref(), &repo, &b)?
                    }
                    (None, true) => state.create_workspace_with_options(
                        name.as_deref(),
                        &repo,
                        AppState::state_dir().as_path(),
                        false,
                    )?,
                    (None, false) => {
                        // Gate exactly like the TUI (tui/main.rs): only a valid,
                        // unused name whose bare branch already exists opens the
                        // offer — otherwise fall through to create, which surfaces
                        // core's canonical error (so the note never lies about a
                        // fork that then fails). `--fork` and the no-name case skip
                        // detection entirely.
                        let offer = match (&name, fork) {
                            (Some(n), false) => {
                                let r = state.resolve_repo(&repo)?;
                                state.validate_new_workspace_name(n, &r.id).is_ok()
                                    && kommand0_core::worktree::branch_exists_bare(&r.path, n)
                            }
                            _ => false,
                        };
                        let ws = if !offer {
                            state.create_workspace(name.as_deref(), &repo)?
                        } else {
                            let n = name.as_deref().expect("offer implies Some(name)");
                            if std::io::stdin().is_terminal() {
                                print!("Branch '{n}' already exists. Check it out? [Y/n] ");
                                std::io::stdout().flush()?;
                                let mut input = String::new();
                                std::io::stdin().read_line(&mut input)?;
                                if wants_checkout(&input) {
                                    state.create_workspace_from_branch(Some(n), &repo, n)?
                                } else {
                                    state.create_workspace(Some(n), &repo)?
                                }
                            } else {
                                state.create_workspace(Some(n), &repo)?
                            }
                        };
                        // Report the branch actually created whenever it isn't the
                        // requested name — `unique_branch_name` suffixes on collision
                        // (`{name}-2`), which `--fork` and the non-interactive
                        // fallthrough would otherwise do silently. Scoped to this
                        // fresh-branch arm: an adopted `--branch` workspace differs
                        // legitimately, and a worktree fallback has no branch.
                        if let Some(b) = &ws.branch_name
                            && *b != ws.name
                        {
                            eprintln!(
                                "note: branch '{}' exists; forked {b} (use --branch {} to check it out)",
                                ws.name, ws.name
                            );
                        }
                        ws
                    }
                };
                let repo_name = state
                    .repos
                    .iter()
                    .find(|r| r.id == ws.repo_id)
                    .map(|r| r.name.as_str())
                    .unwrap_or("(unknown)");
                println!("Created workspace: {} (repo: {})", ws.name, repo_name);
            }
            WorkspaceAction::List { all, repo } => {
                let state = AppState::load()?;
                let mut workspaces: Vec<Workspace> =
                    state.list_workspaces(all, repo.as_deref())?.into_iter().cloned().collect();
                kommand0_core::sort_workspaces(&mut workspaces, state.workspace_sort);
                if workspaces.is_empty() {
                    println!("No workspaces found.");
                } else {
                    println!(
                        "{:<12} {:<20} {:<20} {:<10}",
                        "ID", "NAME", "REPO", "STATUS"
                    );
                    for ws in &workspaces {
                        let repo_name = state
                            .repos
                            .iter()
                            .find(|r| r.id == ws.repo_id)
                            .map(|r| r.name.as_str())
                            .unwrap_or("(unknown)");
                        let status = if ws.active { "active" } else { "archived" };
                        println!(
                            "{:<12} {:<20} {:<20} {:<10}",
                            ws.id, ws.name, repo_name, status
                        );
                    }
                }
            }
            WorkspaceAction::Move { name, direction } => {
                let mut state = AppState::load()?;
                let ws = state.show_workspace(&name)?.clone();
                state.materialize_workspace_order();
                // Workspaces of different repos interleave in the flat vector,
                // so the neighbour is the next *sibling*, not the next entry.
                let siblings: Vec<String> = state
                    .workspaces
                    .iter()
                    .filter(|w| w.repo_id == ws.repo_id)
                    .map(|w| w.id.clone())
                    .collect();
                let rank = siblings
                    .iter()
                    .position(|id| *id == ws.id)
                    .expect("the workspace is its own sibling");
                let Some(target) = neighbour(rank, direction, siblings.len()) else {
                    println!("'{}' is already its repo's {}.", ws.name, direction.edge());
                    return Ok(());
                };
                state.swap_workspaces(&ws.id, &siblings[target]);
                state.save()?;
                println!("Moved workspace '{}' {}.", ws.name, direction.word());
            }
            WorkspaceAction::Sort { mode } => {
                let mut state = AppState::load()?;
                match mode {
                    Some(mode) => {
                        state.workspace_sort = mode.into();
                        state.save()?;
                        println!("Workspaces now sorted by {}.", state.workspace_sort.label());
                    }
                    None => println!("Workspaces are sorted by {}.", state.workspace_sort.label()),
                }
            }
            WorkspaceAction::Show { name } => {
                let state = AppState::load()?;
                let ws = state.show_workspace(&name)?;
                let repo = state.repos.iter().find(|r| r.id == ws.repo_id);
                let (repo_name, repo_path) = match repo {
                    Some(r) => (r.name.as_str(), r.path.as_str()),
                    None => ("(unknown)", "(unknown)"),
                };
                let status = if ws.active { "active" } else { "archived" };
                println!("Name:    {}", ws.name);
                println!("ID:      {}", ws.id);
                println!("Repo:    {repo_name} ({repo_path})");
                println!("Dir:     {}", ws.working_dir);
                println!("Status:  {status}");
                println!("Created: {}", format_timestamp(ws.created_at));
            }
            WorkspaceAction::Delete { name, force } => {
                if !force
                    && !confirm_or_exit("delete", || Ok(format!("Delete workspace '{name}'?")))?
                {
                    println!("Cancelled.");
                    return Ok(());
                }
                let mut state = AppState::load()?;
                let ws = state.delete_workspace(&name)?;
                let repo_name = state
                    .repos
                    .iter()
                    .find(|r| r.id == ws.repo_id)
                    .map(|r| r.name.as_str())
                    .unwrap_or("(unknown)");
                println!("Deleted workspace: {} (repo: {})", ws.name, repo_name);
            }
            WorkspaceAction::Archive { name } => {
                let mut state = AppState::load()?;
                state.archive_workspace(&name)?;
                println!("Archived workspace: {name}");
            }
            WorkspaceAction::Activate { name } => {
                let mut state = AppState::load()?;
                state.activate_workspace(&name)?;
                println!("Activated workspace: {name}");
            }
            WorkspaceAction::Status { name } => {
                let state = AppState::load()?;
                let targets: Vec<&Workspace> = match &name {
                    Some(n) => vec![state.show_workspace(n)?],
                    None => state.workspaces.iter().collect(),
                };
                if targets.is_empty() {
                    println!("No workspaces found.");
                } else {
                    println!("{:<20} {:<26} {:>6} {:>6}  DIRTY", "NAME", "BRANCH", "AHEAD", "BEHIND");
                    for ws in targets {
                        print_status_row(ws);
                    }
                }
            }
            WorkspaceAction::Cleanup { name, force } => {
                let protected = Config::protected_branches_now().map_err(anyhow::Error::msg)?;
                let mut state = AppState::load()?;
                let baseline = state.clone();
                let ws = state.show_workspace(&name)?.clone();
                let (Some(worktree), Some(branch)) =
                    (ws.worktree_path.clone(), ws.branch_name.clone())
                else {
                    anyhow::bail!("workspace '{name}' has no worktree/branch to clean up");
                };
                let repo = state
                    .repos
                    .iter()
                    .find(|r| r.id == ws.repo_id)
                    .map(|r| r.path.clone())
                    .ok_or_else(|| anyhow::anyhow!("repo not found for workspace '{name}'"))?;

                if !force
                    && !confirm_or_exit("clean up", || {
                        Ok(format!(
                            "Clean up '{name}' (remove worktree, delete branch {branch})?"
                        ))
                    })?
                {
                    println!("Cancelled.");
                    return Ok(());
                }

                match cleanup_merged_workspace(&repo, &worktree, &branch, &protected) {
                    Ok(Cleaned::Removed) => {
                        // The worktree + branch are gone; drop the workspace
                        // entry by exact id (never re-resolve the user's string
                        // after the destructive git work, and never fall back
                        // to a name match on the id).
                        state.remove_workspace(&ws.id);
                        state.merge_save(&baseline)?;
                        println!("Cleaned up workspace: {name}");
                    }
                    Ok(Cleaned::Followed { branch: on }) => {
                        state.set_workspace_branch(&ws.id, &on);
                        state.merge_save(&baseline)?;
                        println!(
                            "Cleaned up workspace: {name} (branch {branch} is gone; now tracks {on}, worktree kept)"
                        );
                    }
                    Err(e) => anyhow::bail!("{}", warn_notes(&e)),
                }
            }
        },
        Commands::Session { action } => match action {
            SessionAction::Start { workspace } => {
                let mut state = AppState::load()?;
                let ws = state.show_workspace(&workspace)?.clone();

                // Check no running session
                if let Some(s) = state.find_session_by_workspace(&ws.id)
                    && s.status == SessionStatus::Running {
                        anyhow::bail!("Workspace '{}' already has a running session ({})", workspace, s.id);
                    }

                // Create session record
                let session = state.create_session(&ws.id)?;
                let session_id = session.id.clone();

                // Spawn claude process (non-async, fire-and-forget for CLI).
                // Honor KOMMAND0_CLAUDE_BIN (tests / ad-hoc override), else `claude`.
                let claude_bin = std::env::var("KOMMAND0_CLAUDE_BIN")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "claude".to_string());
                let child = std::process::Command::new(&claude_bin)
                    .args([
                        "-p",
                        "--verbose",
                        "--input-format", "stream-json",
                        "--output-format", "stream-json",
                    ])
                    .current_dir(&ws.working_dir)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .env_remove("CLAUDECODE")
                    // Put the child in its OWN process group so `session stop`'s
                    // `kill(-pgid)` reaches it (and its descendants) instead of
                    // kmd's own group. Without this the child is never reliably
                    // killed — the group `child_pid` simply doesn't exist.
                    .process_group(0)
                    .spawn();

                match child {
                    Ok(child) => {
                        let pid = child.id();
                        // Update session with PID
                        if let Some(s) = state.find_session_mut(&session_id) {
                            s.pid = Some(pid);
                        }
                        state.save()?;
                        println!("Started session for workspace: {workspace}");
                        println!("Session ID: {session_id}");
                        println!("PID: {pid}");
                    }
                    Err(e) => {
                        let _ = state.update_session_status(&session_id, SessionStatus::Failed);
                        anyhow::bail!("Failed to start claude process: {e}");
                    }
                }
            }
            SessionAction::Stop { workspace } => {
                let mut state = AppState::load()?;
                let ws = state.show_workspace(&workspace)?.clone();

                let session = state.find_session_by_workspace(&ws.id)
                    .filter(|s| s.status == SessionStatus::Running)
                    .ok_or_else(|| anyhow::anyhow!("No running session for workspace: {workspace}"))?;

                let session_id = session.id.clone();
                let pid = session.pid;

                if let Some(pid) = pid {
                    use nix::sys::signal::{Signal, kill};
                    use nix::unistd::Pid;

                    // Send SIGTERM to process group
                    let pgid = pid as i32;
                    let _ = kill(Pid::from_raw(-pgid), Signal::SIGTERM);

                    // Wait briefly, then SIGKILL if needed
                    std::thread::sleep(std::time::Duration::from_secs(1));

                    // Check if still running via kill(pid, 0)
                    if kill(Pid::from_raw(pgid), None).is_ok() {
                        let _ = kill(Pid::from_raw(-pgid), Signal::SIGKILL);
                    }
                }

                state.update_session_status(&session_id, SessionStatus::Stopped)?;
                println!("Stopped session for workspace: {workspace}");
            }
            SessionAction::List { workspace } => {
                let state = AppState::load()?;
                let ws_filter = match &workspace {
                    Some(n) => Some(state.show_workspace(n)?.id.clone()),
                    None => None,
                };
                let sessions: Vec<&_> = state
                    .list_sessions()
                    .iter()
                    .filter(|s| ws_filter.as_ref().is_none_or(|id| &s.workspace_id == id))
                    .collect();
                if sessions.is_empty() {
                    println!("No sessions.");
                } else {
                    println!(
                        "{:<38} {:<20} {:<10} {:<8} {:<20}",
                        "SESSION_ID", "WORKSPACE", "STATUS", "PID", "CREATED"
                    );
                    for session in sessions {
                        let ws_name = state.workspaces.iter()
                            .find(|w| w.id == session.workspace_id)
                            .map(|w| w.name.as_str())
                            .unwrap_or("(unknown)");
                        let status = match session.status {
                            SessionStatus::Running => "running",
                            SessionStatus::Stopped => "stopped",
                            SessionStatus::Failed => "failed",
                            SessionStatus::Exited => "exited",
                        };
                        let pid_str = session.pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "-".to_string());
                        println!(
                            "{:<38} {:<20} {:<10} {:<8} {:<20}",
                            session.id, ws_name, status, pid_str, format_timestamp(session.created_at)
                        );
                    }
                }
            }
            SessionAction::Clear { workspace } => {
                let mut state = AppState::load()?;
                let ws = state.show_workspace(&workspace)?.clone();

                // Remove ALL sessions for this workspace and delete their log files
                let mut cleared = 0;
                state.sessions.retain(|s| {
                    if s.workspace_id == ws.id {
                        let log_path = std::path::Path::new(&s.log_file);
                        if log_path.exists() {
                            let _ = std::fs::remove_file(log_path);
                        }
                        cleared += 1;
                        false // remove
                    } else {
                        true // keep
                    }
                });

                if cleared > 0 {
                    state.save()?;
                    println!("Cleared {cleared} session(s) for workspace: {workspace}");
                } else {
                    println!("No session found for workspace: {workspace}");
                }
            }
        },
        Commands::Profile { action } => match action {
            ProfileAction::List => {
                // Bare sorted names, nothing when empty: scriptable (delete
                // by name needs the raw list).
                for name in AppState::list_profiles()? {
                    println!("{name}");
                }
            }
            ProfileAction::Delete { name, force } => {
                if !force
                    && !confirm_or_exit("delete", || {
                        // Counts read from the TARGET profile dir; surfaces
                        // not-found/corrupt BEFORE the prompt (the corrupt
                        // error carries the --force hint).
                        let s = AppState::profile_delete_preview(&name)?;
                        Ok(format!(
                            "Delete profile '{name}' ({} workspace(s), {} worktree(s), {} session(s))?",
                            s.workspaces, s.worktrees_removed, s.sessions
                        ))
                    })?
                {
                    println!("Cancelled.");
                    return Ok(());
                }
                let (s, warnings) = AppState::delete_profile(&name, force)?;
                for w in &warnings {
                    eprintln!("warning: {w}");
                }
                println!(
                    "Deleted profile: {name} ({} workspace(s), {} worktree(s) removed, {} session(s))",
                    s.workspaces, s.worktrees_removed, s.sessions
                );
            }
            ProfileAction::Rename { old, new } => {
                let (rewritten, migrated, warnings) = AppState::rename_profile(&old, &new)?;
                for w in &warnings {
                    eprintln!("warning: {w}");
                }
                let claude_note = if migrated > 0 {
                    format!(", {migrated} Claude project dir(s) migrated")
                } else {
                    String::new()
                };
                println!(
                    "Renamed profile: {old} → {new} ({rewritten} worktree/session path(s) rewritten{claude_note})"
                );
            }
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wants_checkout_defaults_to_yes() {
        // Empty (bare Enter) and any affirmative → check out.
        for yes in ["", "y", "yes", "Y", "maybe"] {
            assert!(wants_checkout(yes), "{yes:?} should check out");
        }
        // Only an explicit no forks (case- and whitespace-insensitive).
        for no in ["n", "no", "N", "No", "n\n", " n "] {
            assert!(!wants_checkout(no), "{no:?} should fork");
        }
    }

    #[test]
    fn fork_conflicts_with_branch_and_no_worktree() {
        // `conflicts_with_all` rejects these declaratively — no hand-rolled bail.
        assert!(
            Cli::try_parse_from([
                "kmd", "workspace", "create", "x", "--repo", "r", "--fork", "--branch", "b",
            ])
            .is_err(),
            "--fork + --branch must be rejected"
        );
        assert!(
            Cli::try_parse_from([
                "kmd", "workspace", "create", "x", "--repo", "r", "--fork", "--no-worktree",
            ])
            .is_err(),
            "--fork + --no-worktree must be rejected"
        );
    }

    #[test]
    fn dry_run_conflicts_with_force() {
        assert!(Cli::try_parse_from(["kmd", "repo", "cleanup", "r", "--dry-run"]).is_ok());
        assert!(
            Cli::try_parse_from(["kmd", "repo", "cleanup", "r", "--dry-run", "--force"]).is_err(),
            "--dry-run + --force must be rejected"
        );
    }

    #[test]
    fn issue_conflicts_with_anything_that_already_names_a_branch() {
        // Asserted by error KIND: an out-of-process check would pass on a
        // MISSING declaration by invoking the developer's real gh.
        for extra in [vec!["x"], vec!["--branch", "b"], vec!["--fork"], vec!["--no-worktree"]] {
            let mut args = vec!["kmd", "workspace", "create", "--repo", "r", "--issue", "1"];
            args.extend(extra.iter().copied());
            let err = Cli::try_parse_from(&args)
                .err()
                .unwrap_or_else(|| panic!("--issue + {extra:?} must be rejected"));
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{extra:?}: {err}");
        }
    }
}
